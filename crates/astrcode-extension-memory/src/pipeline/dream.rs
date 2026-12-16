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
        MemoryRecord, PendingPromotion, PromotionTarget, RecordKind, RecordStatus, RecordUsage,
        Scope, ScopeKind, new_record_id, now_rfc3339,
    },
    pipeline::extract::{
        extract_json_object, host_system_message, host_user_message, is_sensitive_workspace_path,
        profile_budget_for_scope,
    },
    policy::{DREAM_RENDERER_VERSION, build_dream_prompt, is_never_auto_evicted},
    store::{
        StoreManager,
        reader::{
            get_profile, list_active_records_with_usage, list_crowded_cluster_record_ids,
            list_expired_valid_until_record_ids, list_records, list_scope_stats,
            list_stale_ephemeral_record_ids, list_stale_inferred_project_record_ids,
        },
        writer::{ApplyBatchRequest, BatchWriteOp, NewRecordInput, WriteCommand},
    },
};

const MAX_CODE_REF_FILE_BYTES: usize = 256 * 1024;
const MAX_CODE_REF_CACHE_ENTRIES: usize = 2048;
const DREAM_RECENT_BUCKET_LIMIT: usize = 60;
const DREAM_CROWDED_CLUSTER_LIMIT: usize = 40;
const DREAM_AGING_TAIL_LIMIT: usize = 30;

#[derive(Debug, Clone, Default)]
pub(crate) struct DreamReport {
    pub scopes_processed: usize,
    pub expired_archived: usize,
    pub unused_project_archived: usize,
    pub ephemeral_archived: usize,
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
        ephemeral = report.ephemeral_archived,
        llm_archived = report.llm_archived,
        llm_superseded = report.llm_superseded,
        profiles_rebuilt = report.profiles_rebuilt,
        promotions = report.promotions_created,
        "dream consolidation completed"
    );
    Ok(report)
}

/// Selects a bounded three-bucket sample for LLM dream consolidation across the ENTIRE scope
/// without the legacy `LIMIT 300` recency blind spot:
/// 1. Recent incremental bucket (newest 60 records);
/// 2. Crowded `topic` cluster bucket (`>= 3` records of any age);
/// 3. Aging `inferred` tail bucket (oldest unused non-protected records).
pub(crate) fn select_dream_sample(
    all_with_usage: &[(MemoryRecord, Option<RecordUsage>)],
    crowded_ids: &[String],
) -> Vec<MemoryRecord> {
    let mut by_id: HashMap<&str, &MemoryRecord> = HashMap::with_capacity(all_with_usage.len());
    for (rec, _) in all_with_usage {
        by_id.insert(rec.id.as_str(), rec);
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut sampled: Vec<MemoryRecord> = Vec::new();

    // Bucket 1: Recent incremental (already ordered by `updated_at DESC, id DESC`).
    for (rec, _) in all_with_usage.iter().take(DREAM_RECENT_BUCKET_LIMIT) {
        if seen.insert(rec.id.clone()) {
            sampled.push(rec.clone());
        }
    }

    // Bucket 2: Crowded topic clusters across the full scope history.
    for id in crowded_ids.iter().take(DREAM_CROWDED_CLUSTER_LIMIT) {
        if let Some(&rec) = by_id.get(id.as_str())
            && seen.insert(rec.id.clone())
        {
            sampled.push(rec.clone());
        }
    }

    // Bucket 3: Oldest unused non-protected `inferred` records (stalest `COALESCE(last_used_at, updated_at)`).
    let mut tail: Vec<(&MemoryRecord, &str)> = all_with_usage
        .iter()
        .filter(|(rec, _)| !is_never_auto_evicted(rec))
        .map(|(rec, usage)| {
            let anchor = usage
                .as_ref()
                .map(|u| u.last_used_at.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(rec.updated_at.as_str());
            (rec, anchor)
        })
        .collect();
    tail.sort_by(|(ra, ta), (rb, tb)| ta.cmp(tb).then_with(|| ra.id.cmp(&rb.id)));
    for (rec, _) in tail.into_iter().take(DREAM_AGING_TAIL_LIMIT) {
        if seen.insert(rec.id.clone()) {
            sampled.push(rec.clone());
        }
    }

    sampled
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

    let now_ts = jiff::Timestamp::now();
    let now = now_rfc3339();
    let budget = profile_budget_for_scope(config, scope);

    // 1. Archive ALL active records past explicit `valid_until` (no row cap).
    let scope_exp = scope.clone();
    let now_exp = now.clone();
    let expired_ids = store
        .read(&handle, move |conn| {
            list_expired_valid_until_record_ids(conn, &scope_exp, &now_exp)
        })
        .await
        .map_err(|e| e.to_string())?;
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

    // 2. Project usage-based expiration: soft-archive non-sensitive `project` `inferred` records
    //    unused for `project_stale_days` (default 28d; undoable).
    if scope.kind == ScopeKind::Project
        && config.project_stale_days > 0
        && let Ok(cutoff) =
            now_ts.checked_sub(jiff::Span::new().hours(i64::from(config.project_stale_days) * 24))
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

    // 3. Deterministic ephemeral staleness: soft-archive non-sensitive `inferred` `event` records
    //    or `person`/`group` `inferred` records unused for `ephemeral_stale_days` (default 30d;
    //    permanently exempts `manual`, `sensitive`, and `explicit` core records; undoable).
    if config.ephemeral_stale_days > 0
        && let Ok(cutoff) =
            now_ts.checked_sub(jiff::Span::new().hours(i64::from(config.ephemeral_stale_days) * 24))
    {
        let cutoff_str = format_rfc3339(cutoff);
        let scope_eph = scope.clone();
        let ephemeral_ids = store
            .read(&handle, move |conn| {
                list_stale_ephemeral_record_ids(conn, &scope_eph, &cutoff_str)
            })
            .await
            .map_err(|e| e.to_string())?;
        if !ephemeral_ids.is_empty() {
            let archived = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::Archive {
                    scope: scope.clone(),
                    ids: ephemeral_ids,
                    match_pattern: None,
                    actor: "dream".into(),
                    reason: Some(format!(
                        "ephemeral_unused_{}d_archived",
                        config.ephemeral_stale_days
                    )),
                    profile_budget: budget,
                    reply,
                })
                .await
                .map_err(|e| e.to_string())?;
            report.ephemeral_archived += archived.len();
        }
    }

    // 4. Three-bucket sample (Recent 60 ∪ Crowded Topic Clusters 40 ∪ Aging Tail 30).
    let scope_for_read = scope.clone();
    let (all_remaining, crowded_ids, existing_profile) = store
        .read(&handle, move |conn| {
            let all = list_active_records_with_usage(conn, &scope_for_read)?;
            let crowded = list_crowded_cluster_record_ids(
                conn,
                &scope_for_read,
                3,
                DREAM_CROWDED_CLUSTER_LIMIT,
            )?;
            let prof = get_profile(conn, &scope_for_read)?;
            Ok((all, crowded, prof))
        })
        .await
        .map_err(|e| e.to_string())?;

    if all_remaining.is_empty() {
        return Ok(());
    }

    let remaining = select_dream_sample(&all_remaining, &crowded_ids);

    if let Some(host) = host
        && let Ok(models) = host.models()
        && models.available().unwrap_or(false)
    {
        let manual_section = existing_profile
            .as_ref()
            .map(|p| p.manual.as_str())
            .unwrap_or("");
        let prompt = build_dream_prompt(scope, manual_section, &remaining, budget, &now);
        let mut req = HostLlmChatRequest::new(vec![
            host_system_message(prompt.static_instructions),
            host_user_message(prompt.dynamic_input),
        ]);
        if !config.uses_session_extraction_model() {
            req = req.with_model_id(config.extraction_model.clone());
        }
        let output = match models.chat_collected_request(req).await {
            Ok(out) if !out.has_tool_calls => Some(out),
            Ok(_) => {
                tracing::warn!(scope = %scope.display_label(), "dream LLM attempted tool call; skipping");
                None
            },
            Err(error) => {
                tracing::warn!(scope = %scope.display_label(), %error, "dream LLM call failed");
                None
            },
        };

        if let Some(output) = output
            && let Some(json_slice) = extract_json_object(&output.content)
            && let Ok(parsed) = serde_json::from_str::<RawDreamOutput>(json_slice)
        {
            let valid_ids: HashMap<&str, &MemoryRecord> =
                remaining.iter().map(|r| (r.id.as_str(), r)).collect();

            // Apply validated archive IDs (never archive `manual`, `sensitive`, or `explicit` core records).
            let safe_archive_ids: Vec<String> = parsed
                .archive_ids
                .into_iter()
                .filter(|id| {
                    valid_ids
                        .get(id.as_str())
                        .is_some_and(|rec| !is_never_auto_evicted(rec))
                })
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
                if is_never_auto_evicted(existing) {
                    continue;
                }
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
                    old_ids: vec![existing.id.clone()],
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
                        audit_reason: None,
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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::RecordOrigin;

    #[tokio::test]
    async fn deterministic_staleness_archives_ephemeral_and_expired_while_protecting_core_records()
    {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();
        let cfg = MemoryConfig::default();

        // Insert 5 records in owner scope:
        // 0: inferred event (35d unused -> archived by ephemeral_stale_days=30)
        // 1: inferred fact with past valid_until -> archived by valid_until_expired
        // 2: manual fact (365d unused -> PROTECTED)
        // 3: sensitive inferred event (365d unused -> PROTECTED)
        // 4: explicit preference (365d unused -> PROTECTED)
        let added = store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Event,
                            topic: Some("meeting".into()),
                            content: "临时参加了一次产品例会".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: Some("2026-01-01T00:00:00Z".into()),
                            valid_from: "2026-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: Some("temp_notice".into()),
                            content: "本周临时改用测试网关".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2025-01-01T00:00:00Z".into(),
                            valid_until: Some("2025-02-01T00:00:00Z".into()),
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: None,
                            content: "用户手写核心原则：严禁自动 force push".into(),
                            origin: RecordOrigin::Manual,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2025-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Event,
                            topic: None,
                            content: "对海鲜严重过敏急诊记录".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: true,
                            occurred_at: Some("2025-01-01T00:00:00Z".into()),
                            valid_from: "2025-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Preference,
                            topic: Some("lang".into()),
                            content: "回复永远使用简洁中文".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2025-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                    ],
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        let event_id = added.added_ids[0].clone();
        let expired_id = added.added_ids[1].clone();
        let manual_id = added.added_ids[2].clone();
        let sens_id = added.added_ids[3].clone();
        let explicit_id = added.added_ids[4].clone();

        let now_ts = jiff::Timestamp::now();
        let ts_35d = format_rfc3339(
            now_ts
                .checked_sub(jiff::Span::new().hours(35 * 24))
                .unwrap(),
        );
        let ts_365d = format_rfc3339(
            now_ts
                .checked_sub(jiff::Span::new().hours(365 * 24))
                .unwrap(),
        );
        {
            let conn = rusqlite::Connection::open(store.global().db_path()).unwrap();
            conn.execute(
                "UPDATE records SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![ts_35d, event_id],
            )
            .unwrap();
            for protected_id in [&manual_id, &sens_id, &explicit_id] {
                conn.execute(
                    "UPDATE records SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![ts_365d, protected_id],
                )
                .unwrap();
            }
        }

        let report = run_dream(&store, None, &cfg, Some(&Scope::owner()))
            .await
            .unwrap();
        assert_eq!(report.expired_archived, 1);
        assert_eq!(report.ephemeral_archived, 1);

        let check_ids = [
            event_id.clone(),
            expired_id.clone(),
            manual_id.clone(),
            sens_id.clone(),
            explicit_id.clone(),
        ];
        let statuses = store
            .read_global(move |conn| {
                let mut out = Vec::new();
                for id in &check_ids {
                    out.push(crate::store::reader::get_record(conn, id)?.unwrap().status);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(
            statuses[0],
            RecordStatus::Archived,
            "35d unused inferred event must archive"
        );
        assert_eq!(
            statuses[1],
            RecordStatus::Archived,
            "past valid_until must archive"
        );
        assert_eq!(
            statuses[2],
            RecordStatus::Active,
            "manual must never auto-archive"
        );
        assert_eq!(
            statuses[3],
            RecordStatus::Active,
            "sensitive must never auto-archive"
        );
        assert_eq!(
            statuses[4],
            RecordStatus::Active,
            "explicit preference must never auto-archive even after 365 days"
        );

        store.shutdown().await;
    }

    #[tokio::test]
    async fn three_bucket_dream_finds_oldest_crowded_cluster_and_tail_past_400_records() {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();

        // 1. Insert 4 oldest records belonging to a crowded topic cluster ("legacy_cluster")
        //    plus 1 aging inferred fact.
        let mut old_ops = Vec::new();
        for i in 0..4 {
            old_ops.push(BatchWriteOp::Add(NewRecordInput {
                id: None,
                kind: RecordKind::Fact,
                topic: Some("legacy_cluster".into()),
                content: format!("LegacyEngine 老架构细节 #{i}"),
                origin: RecordOrigin::Inferred,
                status: RecordStatus::Active,
                sensitive: false,
                occurred_at: None,
                valid_from: "2026-01-01T00:00:00Z".into(),
                valid_until: None,
                evidence: Vec::new(),
                code_refs: Vec::new(),
                audit_reason: None,
            }));
        }
        old_ops.push(BatchWriteOp::Add(NewRecordInput {
            id: None,
            kind: RecordKind::Fact,
            topic: None,
            content: "早期推断记录尾部样本".into(),
            origin: RecordOrigin::Inferred,
            status: RecordStatus::Active,
            sensitive: false,
            occurred_at: None,
            valid_from: "2026-01-10T00:00:00Z".into(),
            valid_until: None,
            evidence: Vec::new(),
            code_refs: Vec::new(),
            audit_reason: None,
        }));
        let old_res = store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: old_ops,
                    actor: "extraction".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        let cluster_ids = old_res.added_ids[0..4].to_vec();
        let tail_id = old_res.added_ids[4].clone();

        // 2. Push 410 newer filler records so total = 415 (> legacy LIMIT 300 blind spot!).
        let filler_ops: Vec<BatchWriteOp> = (0..410)
            .map(|i| {
                BatchWriteOp::Add(NewRecordInput {
                    id: None,
                    kind: RecordKind::Fact,
                    topic: Some(format!("misc_{i}")),
                    content: format!("较新记录条目编号 {i}"),
                    origin: RecordOrigin::Explicit,
                    status: RecordStatus::Active,
                    sensitive: false,
                    occurred_at: None,
                    valid_from: "2026-12-10T00:00:00Z".into(),
                    valid_until: None,
                    evidence: Vec::new(),
                    code_refs: Vec::new(),
                    audit_reason: None,
                })
            })
            .collect();
        store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: filler_ops,
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();

        // Backdate the 5 oldest records by 35 days so they sit at the very bottom past row #400.
        let now_ts = jiff::Timestamp::now();
        let old_ts = format_rfc3339(
            now_ts
                .checked_sub(jiff::Span::new().hours(35 * 24))
                .unwrap(),
        );
        {
            let conn = rusqlite::Connection::open(store.global().db_path()).unwrap();
            for id in cluster_ids.iter().chain(std::iter::once(&tail_id)) {
                conn.execute(
                    "UPDATE records SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![old_ts, id],
                )
                .unwrap();
            }
        }

        // Verify three-bucket sampling reaches PAST the 300-row cutoff for BOTH oldest cluster & tail!
        let (all_with_usage, crowded_ids) = store
            .read_global(|conn| {
                let all = list_active_records_with_usage(conn, &Scope::owner())?;
                let c = list_crowded_cluster_record_ids(conn, &Scope::owner(), 3, 40)?;
                Ok((all, c))
            })
            .await
            .unwrap();
        assert_eq!(all_with_usage.len(), 415);
        let sample = select_dream_sample(&all_with_usage, &crowded_ids);
        let sample_ids: HashSet<&str> = sample.iter().map(|r| r.id.as_str()).collect();
        for cid in &cluster_ids {
            assert!(
                sample_ids.contains(cid.as_str()),
                "oldest crowded cluster record {cid} past row #400 must be sampled"
            );
        }
        assert!(
            sample_ids.contains(tail_id.as_str()),
            "oldest aging inferred record past row #400 must be in aging tail bucket"
        );

        store.shutdown().await;
    }
}
