//! Incremental cursor-based consolidation, helper-model routing, deep profile snapshots,
//! and Index-to-Raw transcript tracing.

use std::{path::Path, sync::Arc};

use astrcode_extension_sdk::{
    extension::ExtensionError,
    host::{HostLlmChatRequest, ModelClient, SessionInspectClient, llm_chat_request},
    llm::LlmMessage,
    types::project_key_from_path,
    wire::session_inspect::{SessionInspectContent, SessionInspectReadModel},
};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};

use crate::{
    config::{MemoryConfig, ModelOverrideConfig},
    db::{UpsertMemoInput, char_prefix},
    engine::{MemoryEngine, db_err},
    model::{
        MemoryDomain, MemoryKind, MemorySource, MemoryStatus, OWNER_NAMESPACE, RawRef, TripleInput,
        UpsertMemoryInput,
    },
    prompts,
    tokenizer::is_meta_memory_command,
};

pub(crate) struct ConsolidateChunkInput<'a> {
    pub primary_namespace: &'a str,
    pub overlay_namespaces: &'a [String],
    pub subject_id: &'a str,
    pub actor_id: Option<&'a str>,
    pub transcript_chunk: &'a str,
    pub raw_ref: Option<RawRef>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtractedMemoryDto {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    memory_key: Option<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    importance: Option<u8>,
    #[serde(default)]
    inferred: bool,
    #[serde(default)]
    action: String,
    #[serde(default)]
    replaces: Option<String>,
    #[serde(default)]
    occurred_at: Option<String>,
    #[serde(default)]
    entities: Vec<String>,
    #[serde(default)]
    triples: Vec<TripleInput>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtractedMemoDto {
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default = "default_memo_priority")]
    priority: u8,
    #[serde(default)]
    due_at: Option<String>,
}

const fn default_memo_priority() -> u8 {
    5
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsolidationOutputDto {
    #[serde(default)]
    memories: Vec<ExtractedMemoryDto>,
    #[serde(default)]
    memos: Vec<ExtractedMemoDto>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConsolidationSummary {
    pub processed_to_seq: Option<u64>,
    pub added: usize,
    pub updated: usize,
    pub promoted: usize,
    pub deleted: usize,
    pub pending: usize,
    pub memos_added: usize,
}

/// Builds a `HostLlmChatRequest` applying the configured lightweight helper model override
/// (or reusing the session/global default when unconfigured).
fn build_helper_chat_request(
    messages: Vec<LlmMessage>,
    override_cfg: &ModelOverrideConfig,
    max_tokens: usize,
) -> HostLlmChatRequest {
    let mut req = llm_chat_request(messages).with_max_output_tokens(max_tokens);
    match (
        override_cfg
            .profile_name
            .as_deref()
            .filter(|s| !s.is_empty()),
        override_cfg.model_id.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(profile), Some(model_id)) => {
            req = req.with_model(profile, model_id);
        },
        (None, Some(model_id)) => {
            req = req.with_model_id(model_id);
        },
        (Some(profile), None) => {
            req.profile_name = Some(profile.to_owned());
        },
        (None, None) => {},
    }
    req
}

async fn run_helper_chat(
    model: &ModelClient,
    messages: Vec<LlmMessage>,
    override_cfg: &ModelOverrideConfig,
    max_tokens: usize,
) -> Result<String, ExtensionError> {
    let req = build_helper_chat_request(messages.clone(), override_cfg, max_tokens);
    match model.chat_collected_request(req).await {
        Ok(out) => Ok(out.content),
        Err(error) if override_cfg.is_configured() && override_cfg.fallback_to_session_model => {
            tracing::warn!(
                %error,
                profile = ?override_cfg.profile_name,
                model_id = ?override_cfg.model_id,
                "memory: helper model override failed, falling back to session default model"
            );
            let fallback_req = llm_chat_request(messages).with_max_output_tokens(max_tokens);
            model
                .chat_collected_request(fallback_req)
                .await
                .map(|o| o.content)
                .map_err(|e| ExtensionError::Internal(e.to_string()))
        },
        Err(error) => Err(ExtensionError::Internal(error.to_string())),
    }
}

/// Incrementally consolidates a single session (active OR historical, main UI OR channel)
/// starting strictly after `consolidation_cursors.last_consolidated_seq`.
pub(crate) async fn consolidate_session(
    engine: &Arc<MemoryEngine>,
    session_inspect: &SessionInspectClient,
    model: &ModelClient,
    session_id: &str,
    explicit_namespace: Option<&str>,
    working_dir: Option<&str>,
    config: &MemoryConfig,
) -> Result<ConsolidationSummary, ExtensionError> {
    let sid_owned = session_id.to_owned();
    let explicit_ns = explicit_namespace.map(str::to_owned);
    let wd_owned = working_dir.map(str::to_owned);
    let (target_ns, overlays, subject_id, last_seq, suppressed) = engine
        .run_blocking(move |eng| {
            let db = eng.db()?;
            let (target_ns, overlays, binding) = match explicit_ns {
                Some(ns) => (ns, Vec::new(), None),
                None => eng.resolve_session_scopes(Some(&sid_owned), wd_owned.as_deref())?,
            };
            let subject_id = binding
                .as_ref()
                .map(|b| b.primary_subject.clone())
                .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
            let last_seq = db.get_cursor(&sid_owned, &target_ns).map_err(db_err)?;
            let suppressed = db.suppressed_ranges(&sid_owned).map_err(db_err)?;
            Ok((target_ns, overlays, subject_id, last_seq, suppressed))
        })
        .await?;

    let read_model = session_inspect
        .read_model(session_id)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .read_model;

    let Some((chunk, seq_from, seq_to)) =
        extract_incremental_chunk(&read_model, last_seq, &suppressed, 4500)
    else {
        return Ok(ConsolidationSummary::default());
    };

    if chunk.chars().count() < config.min_conversation_chars {
        return Ok(ConsolidationSummary::default());
    }

    let summary = consolidate_chunk(
        engine,
        model,
        ConsolidateChunkInput {
            primary_namespace: &target_ns,
            overlay_namespaces: &overlays,
            subject_id: &subject_id,
            actor_id: None,
            transcript_chunk: &chunk,
            raw_ref: Some(RawRef {
                session_id: session_id.to_owned(),
                seq_from,
                seq_to,
            }),
        },
        config,
    )
    .await?;

    let sid_adv = session_id.to_owned();
    let ns_adv = target_ns.clone();
    engine
        .with_db(move |db| db.advance_cursor(&sid_adv, &ns_adv, seq_to))
        .await?;
    Ok(ConsolidationSummary {
        processed_to_seq: Some(seq_to),
        ..summary
    })
}

/// Sweeps eligible sessions (including channel sessions when `include_channel_sessions` is true)
/// and consolidates any session that has advanced past its watermark cursor.
pub(crate) async fn sweep_changed_sessions(
    engine: &Arc<MemoryEngine>,
    session_inspect: &SessionInspectClient,
    model: &ModelClient,
    current_working_dir: &str,
    config: &MemoryConfig,
) -> Result<usize, ExtensionError> {
    let max_age_days = config.max_context_age_days;
    if let Err(error) = engine
        .run_blocking(move |eng| {
            let affected = eng
                .db()?
                .run_decay_and_archive(max_age_days)
                .map_err(db_err)?;
            for ns in &affected {
                eng.index_cache().invalidate(ns);
            }
            Ok(())
        })
        .await
    {
        tracing::warn!(%error, "memory decay/archive sweep failed");
    }

    let list = session_inspect
        .list()
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .sessions;

    let current_project_key = project_key_from_path(Path::new(current_working_dir));
    let mut processed = 0usize;

    for item in list {
        if processed >= config.max_changed_sessions {
            break;
        }
        // Always exclude internal child-agent sub-sessions.
        if item.parent_session_id.is_some() {
            continue;
        }
        // Respect channel inclusion setting while skipping unknown synthetic extension sessions.
        if let Some(ref src_ext) = item.source_extension {
            if !config.include_channel_sessions || src_ext != crate::config::CHANNELS_EXTENSION_ID {
                continue;
            }
        } else if !current_working_dir.is_empty()
            && project_key_from_path(Path::new(&item.working_dir)) != current_project_key
        {
            continue;
        }

        let latest_seq = item.latest_cursor.parse::<u64>().unwrap_or(0);
        let sid_check = item.session_id.clone();
        let wd_check = item.working_dir.clone();
        let last_seq = match engine
            .run_blocking(move |eng| {
                let db = eng.db()?;
                let (ns, _, _) = eng.resolve_session_scopes(Some(&sid_check), Some(&wd_check))?;
                db.get_cursor(&sid_check, &ns).map_err(db_err)
            })
            .await
        {
            Ok(seq) => seq,
            Err(error) => {
                tracing::warn!(
                    %error,
                    session_id = %item.session_id,
                    "memory consolidation sweep failed to inspect cursor"
                );
                continue;
            },
        };
        if latest_seq > 0 && latest_seq <= last_seq {
            continue;
        }

        match consolidate_session(
            engine,
            session_inspect,
            model,
            &item.session_id,
            None,
            Some(&item.working_dir),
            config,
        )
        .await
        {
            Ok(summary) if summary.processed_to_seq.is_some() => {
                processed += 1;
            },
            Ok(_) => {},
            Err(error) => {
                tracing::warn!(
                    %error,
                    session_id = %item.session_id,
                    "memory consolidation sweep failed for session"
                );
            },
        }
    }
    Ok(processed)
}

pub(crate) async fn consolidate_chunk(
    engine: &Arc<MemoryEngine>,
    model: &ModelClient,
    input: ConsolidateChunkInput<'_>,
    config: &MemoryConfig,
) -> Result<ConsolidationSummary, ExtensionError> {
    let primary_ns_owned = input.primary_namespace.to_owned();
    let overlays_owned = input.overlay_namespaces.to_vec();
    let existing = engine
        .with_db(move |db| format_existing_context(db, &primary_ns_owned, &overlays_owned, 3500))
        .await?;
    let current_date = ZonedDateTime::now().strftime("%Y-%m-%d").to_string();
    let user_prompt = prompts::consolidation_user_prompt(
        input.primary_namespace,
        &current_date,
        &existing,
        input.transcript_chunk,
    );

    let messages = vec![
        LlmMessage::system(prompts::EXTRACT_SYSTEM),
        LlmMessage::user(user_prompt),
    ];

    let raw_output = run_helper_chat(model, messages, &config.consolidation_model, 1600).await?;
    let parsed = parse_consolidation_output(&raw_output)?;

    let primary_ns = input.primary_namespace.to_owned();
    let project_ns = input
        .overlay_namespaces
        .iter()
        .find(|ns| ns.starts_with("project:"))
        .cloned();
    let subject_id = input.subject_id.to_owned();
    let actor_id = input.actor_id.map(str::to_owned);
    let raw_ref = input.raw_ref;

    engine
        .run_blocking(move |eng| {
            let db = eng.db()?;
            let mut summary = ConsolidationSummary::default();

            for entry in parsed.memories {
                let content = entry.content.trim();
                let action = entry.action.trim().to_ascii_lowercase();
                if action == "delete" {
                    let pattern = entry
                        .replaces
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(content);
                    if !pattern.trim().is_empty() {
                        let (_, deleted) =
                            eng.delete_memories(&primary_ns, None, Some(pattern), false)?;
                        summary.deleted += deleted.len();
                    }
                    continue;
                }
                if content.is_empty() || is_meta_memory_command(content) {
                    continue;
                }

                let domain = entry
                    .domain
                    .as_deref()
                    .or(entry.category.as_deref())
                    .map(MemoryDomain::parse_or_legacy)
                    .unwrap_or(MemoryDomain::General);
                let kind = entry
                    .kind
                    .as_deref()
                    .and_then(MemoryKind::parse)
                    .unwrap_or_else(|| {
                        if entry.occurred_at.is_some() {
                            MemoryKind::Episodic
                        } else {
                            MemoryKind::Semantic
                        }
                    });

                // Route project-scoped facts into the project namespace when running in a
                // workspace.
                let target_ns = if primary_ns == OWNER_NAMESPACE
                    && matches!(domain, MemoryDomain::ProjectCtx | MemoryDomain::Decision)
                    && let Some(ref pns) = project_ns
                {
                    pns.clone()
                } else {
                    primary_ns.clone()
                };

                let outcome = eng.upsert_memory(UpsertMemoryInput {
                    namespace: target_ns,
                    kind,
                    domain,
                    subject_id: subject_id.clone(),
                    actor_id: actor_id.clone(),
                    memory_key: entry.memory_key,
                    content: content.to_owned(),
                    importance: entry.importance.unwrap_or(6),
                    confidence: if entry.inferred { 0.7 } else { 0.9 },
                    source: MemorySource::Consolidated,
                    soft_inferred: entry.inferred,
                    occurred_at: entry.occurred_at,
                    raw_ref: raw_ref.clone(),
                    replaces: entry.replaces,
                    entities: entry.entities,
                    triples: entry.triples,
                })?;

                match outcome.action.as_str() {
                    "added" => {
                        if outcome.status == MemoryStatus::Pending {
                            summary.pending += 1;
                        } else {
                            summary.added += 1;
                        }
                    },
                    "updated" => summary.updated += 1,
                    "promoted" => summary.promoted += 1,
                    _ => {},
                }
            }

            let mut memos_changed = false;
            for memo in parsed.memos {
                if memo.title.trim().is_empty() {
                    continue;
                }
                match db.upsert_memo(UpsertMemoInput {
                    namespace: &primary_ns,
                    id: None,
                    title: &memo.title,
                    detail: &memo.detail,
                    priority: memo.priority,
                    due_at: memo.due_at.as_deref(),
                    raw_ref: raw_ref.as_ref(),
                }) {
                    Ok(_) => {
                        summary.memos_added += 1;
                        memos_changed = true;
                    },
                    Err(error) => {
                        tracing::warn!(%error, namespace = %primary_ns, "memory consolidation failed to save memo");
                    },
                }
            }
            if memos_changed {
                eng.maybe_refresh_markdown_view(&db, &primary_ns);
            }

            Ok(summary)
        })
        .await
}

/// Deeply rebuilds and versions a profile snapshot (retaining last 5 versions for rollback).
pub(crate) async fn rebuild_profile_snapshot(
    engine: &Arc<MemoryEngine>,
    model: Option<&ModelClient>,
    namespace: &str,
    reason: &str,
    config: &MemoryConfig,
) -> Result<crate::model::ProfileSnapshot, ExtensionError> {
    let ns_owned = namespace.to_owned();
    let budget = config.profile_budget_chars;
    let need_records = model.is_some();
    let (compiled, list_text) = engine
        .run_blocking(move |eng| {
            let db = eng.db()?;
            // Always compile from live memories so rebuilding supersedes any pinned rollback.
            let compiled = eng
                .compile_live_profile_sync(&ns_owned, &[], budget)
                .map_err(db_err)?;
            let list_text = if need_records {
                let records = db.load_recallable_memories(&ns_owned).map_err(db_err)?;
                if records.is_empty() {
                    None
                } else {
                    Some(
                        records
                            .iter()
                            .take(80)
                            .map(|r| {
                                format!(
                                    "- [{}|{}|imp={}] {}",
                                    r.kind.as_str(),
                                    r.domain.as_str(),
                                    r.importance,
                                    r.content
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                }
            } else {
                None
            };
            Ok((compiled, list_text))
        })
        .await?;

    let rendered = if let (Some(client), Some(records_text)) = (model, list_text) {
        let messages = vec![
            LlmMessage::system(prompts::PROFILE_REBUILD_SYSTEM),
            LlmMessage::user(prompts::profile_rebuild_user_prompt(
                namespace,
                &records_text,
            )),
        ];
        match run_helper_chat(client, messages, config.effective_profile_model(), 1200).await {
            Ok(text) if !text.trim().is_empty() => text.trim().to_owned(),
            _ => compiled.prompt_text.clone(),
        }
    } else {
        compiled.prompt_text.clone()
    };

    let ns_save = namespace.to_owned();
    let reason_save = reason.to_owned();
    engine
        .with_db(move |db| {
            db.save_profile_snapshot(
                &ns_save,
                &compiled.fingerprint,
                &compiled.structured_json,
                &rendered,
                &reason_save,
            )
        })
        .await
}

/// Index-to-Raw transcript trace using stored `(session_id, seq_from, seq_to)`.
pub(crate) async fn trace_raw_messages(
    session_inspect: &SessionInspectClient,
    raw_ref: &RawRef,
    context_window: usize,
) -> Result<Vec<serde_json::Value>, ExtensionError> {
    let read_model = session_inspect
        .read_model(&raw_ref.session_id)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .read_model;

    let min_seq = raw_ref.seq_from.saturating_sub(context_window as u64);
    let max_seq = raw_ref.seq_to.saturating_add(context_window as u64);

    let mut out = Vec::new();
    for msg in &read_model.messages {
        if msg.updated_seq < min_seq || msg.updated_seq > max_seq {
            continue;
        }
        let text = join_text_blocks(&msg.message.content);
        if text.is_empty() {
            continue;
        }
        out.push(serde_json::json!({
            "seq": msg.updated_seq,
            "role": msg.message.role,
            "text": text,
        }));
    }
    Ok(out)
}

fn extract_incremental_chunk(
    read_model: &SessionInspectReadModel,
    after_seq: u64,
    suppressed_ranges: &[(u64, u64)],
    max_chars: usize,
) -> Option<(String, u64, u64)> {
    let mut turns: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    let mut seq_from = u64::MAX;
    let mut seq_to = after_seq;

    for msg in &read_model.messages {
        if msg.updated_seq <= after_seq {
            continue;
        }
        if msg.origin.is_some() {
            continue;
        }
        if suppressed_ranges
            .iter()
            .any(|&(s, e)| msg.updated_seq >= s && msg.updated_seq <= e)
        {
            continue;
        }
        let role = match msg.message.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            _ => continue,
        };
        let text = join_text_blocks(&msg.message.content);
        let trimmed = text.trim();
        if trimmed.is_empty() || is_meta_memory_command(trimmed) {
            continue;
        }
        let formatted = format!("{role}: {trimmed}");
        let formatted_chars = formatted.chars().count();
        let sep_chars = if turns.is_empty() { 0 } else { 2 };
        if !turns.is_empty() && used_chars + sep_chars + formatted_chars > max_chars {
            // Stop before exceeding budget so `seq_to` never advances past unconsolidated turns.
            break;
        }
        let entry = if formatted_chars > max_chars {
            format!("{}…", char_prefix(&formatted, max_chars.saturating_sub(1)))
        } else {
            formatted
        };
        used_chars += sep_chars + entry.chars().count();
        seq_from = seq_from.min(msg.updated_seq);
        seq_to = seq_to.max(msg.updated_seq);
        turns.push(entry);
    }

    if turns.is_empty() {
        return None;
    }

    Some((turns.join("\n\n"), seq_from, seq_to))
}

fn join_text_blocks(content: &[SessionInspectContent]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            SessionInspectContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_existing_context(
    db: &crate::db::MemoryDb,
    primary_ns: &str,
    overlays: &[String],
    max_chars: usize,
) -> crate::db::DbResult<String> {
    let mut lines = Vec::new();
    let mut scopes = vec![primary_ns.to_owned()];
    for o in overlays {
        if !scopes.contains(o) {
            scopes.push(o.clone());
        }
    }
    for ns in scopes {
        let recs = db.load_recallable_memories(&ns)?;
        for r in recs.into_iter().take(40) {
            let key = r
                .memory_key
                .as_deref()
                .map(|k| format!(" key={k}"))
                .unwrap_or_default();
            lines.push(format!("- [{ns}|{}{key}] {}", r.domain.as_str(), r.content));
        }
    }
    let joined = lines.join("\n");
    if joined.chars().count() <= max_chars {
        Ok(joined)
    } else {
        Ok(format!("{}…", char_prefix(&joined, max_chars)))
    }
}

fn parse_consolidation_output(raw: &str) -> Result<ConsolidationOutputDto, ExtensionError> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<ConsolidationOutputDto>(trimmed) {
        return Ok(parsed);
    }
    if let Some(fence_start) = trimmed.find("```") {
        let after_open = &trimmed[fence_start + 3..];
        let body_start = after_open.find('\n').map_or(0, |i| i + 1);
        let body = &after_open[body_start..];
        if let Some(fence_end) = body.find("```")
            && let Ok(parsed) =
                serde_json::from_str::<ConsolidationOutputDto>(body[..fence_end].trim())
        {
            return Ok(parsed);
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && start < end
        && let Ok(parsed) = serde_json::from_str::<ConsolidationOutputDto>(&trimmed[start..=end])
    {
        return Ok(parsed);
    }
    serde_json::from_str(trimmed)
        .map_err(|e| ExtensionError::Internal(format!("parse consolidation JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_model_override_configures_request_or_defaults_cleanly() {
        let default_req = build_helper_chat_request(
            vec![LlmMessage::user("hi")],
            &ModelOverrideConfig::default(),
            800,
        );
        assert!(default_req.profile_name.is_none());
        assert!(default_req.model_id.is_none());

        let custom = ModelOverrideConfig {
            profile_name: Some("fast".into()),
            model_id: Some("gemini-flash".into()),
            fallback_to_session_model: true,
        };
        let override_req = build_helper_chat_request(vec![LlmMessage::user("hi")], &custom, 800);
        assert_eq!(override_req.profile_name.as_deref(), Some("fast"));
        assert_eq!(override_req.model_id.as_deref(), Some("gemini-flash"));
    }

    #[test]
    fn parse_consolidation_handles_markdown_code_fence() {
        let raw = "```json\n{\"memories\":[{\"kind\":\"semantic\",\"domain\":\"health\",\"\
                   memoryKey\":\"health.allergy\",\"content\":\"花生过敏\",\"importance\":10,\"\
                   inferred\":false,\"action\":\"add\"}],\"memos\":[]}\n```";
        let parsed = parse_consolidation_output(raw).unwrap();
        assert_eq!(parsed.memories.len(), 1);
        assert_eq!(
            parsed.memories[0].memory_key.as_deref(),
            Some("health.allergy")
        );
    }
}
