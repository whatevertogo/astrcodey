//! Idle consolidation (dream, §8.6), usage-based project expiration, cross-project / AGENTS.md
//! promotion suggestions, and M6 repository code-reference verification (§8.7).

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::SystemTime,
};

use astrcode_extension_sdk::{
    host::{ExtensionHost, HostLlmChatRequest},
    hostpaths::{canonicalize_workspace_path, read_bounded_file_prefix},
    time::format_rfc3339,
};
use parking_lot::Mutex;
use serde::Deserialize;

use crate::{
    config::MemoryConfig,
    model::{
        MemoryRecord, PendingPromotion, PromotionTarget, RecordKind, RecordStatus, Scope,
        ScopeKind, is_expired, new_record_id, now_rfc3339,
    },
    pipeline::extract::{
        extract_json_object, host_user_message, is_sensitive_workspace_path,
        profile_budget_for_scope,
    },
    policy::{DREAM_RENDERER_VERSION, build_dream_prompt},
    store::{
        StoreManager,
        reader::{
            get_profile, list_records, list_scope_stats, list_stale_inferred_project_record_ids,
        },
        writer::{ApplyBatchRequest, BatchWriteOp, NewRecordInput, WriteCommand},
    },
};

const MAX_CODE_REF_FILE_BYTES: usize = 256 * 1024;
const MAX_CODE_REF_CACHE_ENTRIES: usize = 2048;

#[derive(Debug, Clone, Default)]
pub(crate) struct DreamReport {
    pub scopes_processed: usize,
    pub expired_archived: usize,
    pub unused_project_archived: usize,
    pub llm_archived: usize,
    pub llm_superseded: usize,
    pub profiles_rebuilt: usize,
    pub promotions_created: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDreamOutput {
    #[serde(default)]
    archive_ids: Vec<String>,
    #[serde(default)]
    supersedes: Vec<RawDreamSupersede>,
    #[serde(default)]
    profile_markdown: Option<String>,
    #[serde(default)]
    agents_md_suggestions: Vec<RawPromotionSuggestion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDreamSupersede {
    old_id: String,
    content: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    topic: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPromotionSuggestion {
    #[serde(default)]
    topic: Option<String>,
    suggested_text: String,
    #[serde(default)]
    source_record_ids: Vec<String>,
}

/// Runs dream consolidation for a single scope (or all scopes when `target_scope` is `None`).
pub(crate) async fn run_dream(
    store: &StoreManager,
    host: Option<&ExtensionHost>,
    config: &MemoryConfig,
    target_scope: Option<&Scope>,
) -> Result<DreamReport, String> {
    let mut report = DreamReport::default();

    let scopes: Vec<Scope> = match target_scope {
        Some(s) => vec![s.clone()],
        None => collect_all_scopes(store).await?,
    };

    for scope in &scopes {
        consolidate_single_scope(store, host, config, scope, &mut report).await?;
        report.scopes_processed += 1;
    }

    if target_scope.is_none() {
        report.promotions_created += detect_cross_project_owner_promotions(store).await?;
    }

    tracing::info!(
        scopes = report.scopes_processed,
        expired = report.expired_archived,
        unused_project = report.unused_project_archived,
        llm_archived = report.llm_archived,
        llm_superseded = report.llm_superseded,
        profiles_rebuilt = report.profiles_rebuilt,
        promotions = report.promotions_created,
        "dream consolidation completed"
    );
    Ok(report)
}

async fn consolidate_single_scope(
    store: &StoreManager,
    host: Option<&ExtensionHost>,
    config: &MemoryConfig,
    scope: &Scope,
    report: &mut DreamReport,
) -> Result<(), String> {
    let Some(handle) = store
        .handle_for_scope(scope, false)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };

    let now = now_rfc3339();
    let budget = profile_budget_for_scope(config, scope);

    // 1. Archive records past `valid_until`.
    let scope_clone = scope.clone();
    let active = store
        .read(&handle, move |conn| {
            list_records(conn, Some(&scope_clone), Some(RecordStatus::Active), 500)
        })
        .await
        .map_err(|e| e.to_string())?;

    let expired_ids: Vec<String> = active
        .iter()
        .filter(|r| is_expired(r.valid_until.as_deref(), &now))
        .map(|r| r.id.clone())
        .collect();
    if !expired_ids.is_empty() {
        let archived = handle
            .writer()
            .send_and_wait(|reply| WriteCommand::Archive {
                scope: scope.clone(),
                ids: expired_ids,
                match_pattern: None,
                actor: "dream".into(),
                reason: Some("valid_until_expired".into()),
                profile_budget: budget,
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        report.expired_archived += archived.len();
    }

    // 2. M6 usage-based expiration: archive `project` inferred records unused for `project_stale_days` (default 28d).
    if scope.kind == ScopeKind::Project
        && config.project_stale_days > 0
        && let Ok(cutoff) = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().hours(i64::from(config.project_stale_days) * 24))
    {
        let cutoff_str = format_rfc3339(cutoff);
        let stale_ids = store
            .read(&handle, move |conn| {
                list_stale_inferred_project_record_ids(conn, &cutoff_str)
            })
            .await
            .map_err(|e| e.to_string())?;
        if !stale_ids.is_empty() {
            let archived = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::Archive {
                    scope: scope.clone(),
                    ids: stale_ids,
                    match_pattern: None,
                    actor: "dream".into(),
                    reason: Some(format!("unused_{}d_expired", config.project_stale_days)),
                    profile_budget: budget,
                    reply,
                })
                .await
                .map_err(|e| e.to_string())?;
            report.unused_project_archived += archived.len();
        }
    }

    // 3. Re-read remaining active records and current profile for LLM consolidation + profile synthesis.
    let scope_for_read = scope.clone();
    let (remaining, existing_profile) = store
        .read(&handle, move |conn| {
            let recs = list_records(conn, Some(&scope_for_read), Some(RecordStatus::Active), 300)?;
            let prof = get_profile(conn, &scope_for_read)?;
            Ok((recs, prof))
        })
        .await
        .map_err(|e| e.to_string())?;

    if remaining.is_empty() {
        return Ok(());
    }

    let Some(host) = host else {
        return Ok(());
    };
    let Ok(models) = host.models() else {
        return Ok(());
    };
    if !models.available().unwrap_or(false) {
        return Ok(());
    }

    let manual_section = existing_profile
        .as_ref()
        .map(|p| p.manual.as_str())
        .unwrap_or("");
    let prompt = build_dream_prompt(scope, manual_section, &remaining, budget, &now);
    let mut req = HostLlmChatRequest::new(vec![host_user_message(prompt)]);
    if !config.uses_session_extraction_model() {
        req = req.with_model_id(config.extraction_model.clone());
    }
    let output = match models.chat_collected_request(req).await {
        Ok(out) if !out.has_tool_calls => out,
        Ok(_) => {
            tracing::warn!(scope = %scope.display_label(), "dream LLM attempted tool call; skipping");
            return Ok(());
        },
        Err(error) => {
            tracing::warn!(scope = %scope.display_label(), %error, "dream LLM call failed");
            return Ok(());
        },
    };

    let Some(json_slice) = extract_json_object(&output.content) else {
        return Ok(());
    };
    let Ok(parsed) = serde_json::from_str::<RawDreamOutput>(json_slice) else {
        return Ok(());
    };

    let valid_ids: HashMap<&str, &MemoryRecord> =
        remaining.iter().map(|r| (r.id.as_str(), r)).collect();

    // Apply validated archive IDs.
    let safe_archive_ids: Vec<String> = parsed
        .archive_ids
        .into_iter()
        .filter(|id| valid_ids.contains_key(id.as_str()))
        .collect();
    if !safe_archive_ids.is_empty() {
        let archived = handle
            .writer()
            .send_and_wait(|reply| WriteCommand::Archive {
                scope: scope.clone(),
                ids: safe_archive_ids,
                match_pattern: None,
                actor: "dream".into(),
                reason: Some("dream_dedup_or_obsolete".into()),
                profile_budget: budget,
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        report.llm_archived += archived.len();
    }

    // Apply validated supersede operations.
    let mut sup_ops = Vec::new();
    for sup in parsed.supersedes {
        let Some(existing) = valid_ids.get(sup.old_id.as_str()) else {
            continue;
        };
        let content = sup.content.trim().to_owned();
        if content.is_empty() {
            continue;
        }
        let kind = sup
            .kind
            .as_deref()
            .and_then(RecordKind::parse)
            .unwrap_or(existing.kind);
        if kind == RecordKind::Event && existing.occurred_at.is_none() {
            continue;
        }
        sup_ops.push(BatchWriteOp::Supersede {
            old_id: existing.id.clone(),
            replacement: NewRecordInput {
                id: None,
                kind,
                topic: sup.topic.or_else(|| existing.topic.clone()),
                content,
                origin: existing.origin,
                status: RecordStatus::Active,
                sensitive: existing.sensitive,
                occurred_at: existing.occurred_at.clone(),
                valid_from: now.clone(),
                valid_until: existing.valid_until.clone(),
                evidence: existing.evidence.clone(),
                code_refs: existing.code_refs.clone(),
            },
        });
    }
    if !sup_ops.is_empty() {
        let outcome = handle
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: scope.clone(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: sup_ops,
                    actor: "dream".into(),
                    extractor_version: None,
                    reason: Some("dream_merge".into()),
                    cursor_advance: None,
                    profile_budget: budget,
                },
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        report.llm_superseded += outcome.superseded_pairs.len();
    }

    // Save synthesized LLM profile (`dream@1`), strictly preserving `manual` (§8.6).
    if let Some(markdown) = parsed
        .profile_markdown
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        handle
            .writer()
            .send_and_wait(|reply| WriteCommand::SaveGeneratedProfile {
                scope: scope.clone(),
                generated: markdown.to_owned(),
                renderer: DREAM_RENDERER_VERSION.to_owned(),
                actor: "dream".into(),
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        report.profiles_rebuilt += 1;
    }

    // Save optional `AGENTS.md` promotion suggestions for project scopes (§1.1, §8.6).
    if scope.kind == ScopeKind::Project {
        for sug in parsed.agents_md_suggestions {
            let text = sug.suggested_text.trim().to_owned();
            if text.is_empty() {
                continue;
            }
            let src_ids: Vec<String> = sug
                .source_record_ids
                .into_iter()
                .filter(|id| valid_ids.contains_key(id.as_str()))
                .collect();
            let promo = PendingPromotion {
                id: new_record_id(),
                target: PromotionTarget::AgentsMd,
                source_scope: scope.clone(),
                topic: sug.topic,
                suggested_text: text,
                source_record_ids: src_ids,
                status: "pending".to_owned(),
                created_at: now.clone(),
            };
            let _ = store
                .global()
                .writer()
                .send_and_wait(|reply| WriteCommand::UpsertPromotion {
                    promotion: promo,
                    reply,
                })
                .await;
            report.promotions_created += 1;
        }
    }

    Ok(())
}

/// Detects topics recurring across >= 2 distinct projects and creates a pending `owner` promotion
/// suggestion (never auto-promotes, §8.6).
async fn detect_cross_project_owner_promotions(store: &StoreManager) -> Result<usize, String> {
    let project_keys = store.list_project_keys().map_err(|e| e.to_string())?;
    if project_keys.len() < 2 {
        return Ok(0);
    }

    // topic_lower -> Vec<(project_key, record_id, content)>
    let mut by_topic: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    for key in &project_keys {
        let Some(handle) = store
            .open_project_if_exists(key)
            .await
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        let scope = Scope::project(key);
        let recs = store
            .read(&handle, move |conn| {
                list_records(conn, Some(&scope), Some(RecordStatus::Active), 300)
            })
            .await
            .map_err(|e| e.to_string())?;
        for rec in recs {
            let Some(topic) = rec
                .topic
                .as_deref()
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            by_topic
                .entry(topic)
                .or_default()
                .push((key.clone(), rec.id, rec.content));
        }
    }

    // Avoid duplicating already-pending promotions for the same topic.
    let existing_pending_topics: HashSet<String> = store
        .read_global(crate::store::reader::list_pending_promotions)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|p| p.target == PromotionTarget::Owner)
        .filter_map(|p| p.topic.map(|t| t.to_ascii_lowercase()))
        .collect();

    let now = now_rfc3339();
    let mut created = 0usize;
    for (topic, entries) in by_topic {
        let distinct_count = entries
            .iter()
            .map(|(k, _, _)| k.as_str())
            .collect::<HashSet<_>>()
            .len();
        if distinct_count < 2 || existing_pending_topics.contains(&topic) {
            continue;
        }
        let sample = entries
            .first()
            .map(|(_, _, c)| c.clone())
            .unwrap_or_default();
        let src_ids: Vec<String> = entries.into_iter().map(|(_, id, _)| id).collect();
        let promo = PendingPromotion {
            id: new_record_id(),
            target: PromotionTarget::Owner,
            source_scope: Scope::owner(),
            topic: Some(topic.clone()),
            suggested_text: format!("[跨 {distinct_count} 个项目重复出现 ({topic})] {sample}",),
            source_record_ids: src_ids,
            status: "pending".to_owned(),
            created_at: now.clone(),
        };
        if store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::UpsertPromotion {
                promotion: promo,
                reply,
            })
            .await
            .is_ok()
        {
            created += 1;
        }
    }
    Ok(created)
}

async fn collect_all_scopes(store: &StoreManager) -> Result<Vec<Scope>, String> {
    let mut scopes: Vec<Scope> = store
        .read_global(list_scope_stats)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| s.scope)
        .collect();
    for key in store.list_project_keys().map_err(|e| e.to_string())? {
        scopes.push(Scope::project(key));
    }
    scopes.sort();
    scopes.dedup();
    Ok(scopes)
}

type CodeRefCacheKey = (PathBuf, Option<SystemTime>, Option<String>);
type CodeRefCacheMap = HashMap<CodeRefCacheKey, bool>;

/// Asynchronous M6 code-reference verifier with `(canonical_path, mtime, symbol)` cache (§8.7).
#[derive(Default)]
pub(crate) struct CodeRefVerifier {
    cache: std::sync::Arc<Mutex<CodeRefCacheMap>>,
}

impl CodeRefVerifier {
    /// Checks all active records with `code_refs` in `project_key` against `working_dir` and marks
    /// any record whose referenced file or symbol disappeared as `status = 'stale'`.
    pub(crate) async fn verify_project_records(
        &self,
        store: &StoreManager,
        project_key: &str,
        working_dir: &Path,
        profile_budget: usize,
    ) -> usize {
        let Ok(Some(handle)) = store.open_project_if_exists(project_key).await else {
            return 0;
        };
        let scope = Scope::project(project_key);
        let Ok(active) = store
            .read(&handle, move |conn| {
                list_records(conn, Some(&scope), Some(RecordStatus::Active), 500)
            })
            .await
        else {
            return 0;
        };

        let with_refs: Vec<MemoryRecord> = active
            .into_iter()
            .filter(|r| !r.code_refs.is_empty())
            .collect();
        if with_refs.is_empty() {
            return 0;
        }

        let work_dir = working_dir.to_path_buf();
        let cache = std::sync::Arc::clone(&self.cache);
        let stale_ids = match tokio::task::spawn_blocking(move || {
            let mut stale = Vec::new();
            for rec in with_refs {
                let mut valid = true;
                for cref in &rec.code_refs {
                    if !verify_one_ref_cached(&cache, &work_dir, &cref.path, cref.symbol.as_deref())
                    {
                        valid = false;
                        break;
                    }
                }
                if !valid {
                    stale.push(rec.id);
                }
            }
            stale
        })
        .await
        {
            Ok(ids) => ids,
            Err(_) => return 0,
        };

        if stale_ids.is_empty() {
            return 0;
        }

        match handle
            .writer()
            .send_and_wait(|reply| WriteCommand::MarkStale {
                ids: stale_ids,
                actor: "code_ref_verifier".into(),
                reason: "referenced file or symbol no longer matches workspace".into(),
                profile_budget,
                reply,
            })
            .await
        {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(
                        project_key,
                        marked_stale = n,
                        "marked stale project records"
                    );
                }
                n
            },
            Err(error) => {
                tracing::warn!(project_key, %error, "failed to mark stale project records");
                0
            },
        }
    }
}

fn verify_one_ref_cached(
    cache: &Mutex<CodeRefCacheMap>,
    working_dir: &Path,
    rel_path: &str,
    symbol: Option<&str>,
) -> bool {
    if is_sensitive_workspace_path(rel_path) {
        return false;
    }
    let Ok(canonical) = canonicalize_workspace_path(working_dir, rel_path) else {
        return false;
    };
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mtime = meta.modified().ok();
    let sym_key = symbol.map(str::to_owned);
    let cache_key = (canonical.clone(), mtime, sym_key);

    if let Some(&cached) = cache.lock().get(&cache_key) {
        return cached;
    }

    let ok = match symbol.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(sym) => match read_bounded_file_prefix(&canonical, MAX_CODE_REF_FILE_BYTES) {
            Ok(prefix) => String::from_utf8_lossy(&prefix.bytes).contains(sym),
            Err(_) => false,
        },
    };

    let mut guard = cache.lock();
    if guard.len() >= MAX_CODE_REF_CACHE_ENTRIES {
        guard.clear();
    }
    guard.insert(cache_key, ok);
    ok
}
