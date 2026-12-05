//! Incremental cursor-based consolidation, helper-model routing, deep profile snapshots,
//! and Index-to-Raw transcript tracing.

use std::{path::Path, sync::Arc};

use astrcode_extension_sdk::{
    extension::ExtensionError,
    host::{HostLlmChatRequest, ModelClient, SessionInspectClient, llm_chat_request},
    llm::{LlmContent, LlmMessage, LlmRole},
    types::project_key_from_path,
    wire::session_inspect::{SessionInspectContent, SessionInspectReadModel},
};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};

use crate::{
    config::{MemoryConfig, ModelOverrideConfig},
    db::char_prefix,
    engine::{MemoryEngine, db_err},
    model::{
        MemoryDomain, MemoryKind, MemorySource, MemoryStatus, OWNER_NAMESPACE, RawRef, TripleInput,
        UpsertMemoryInput,
    },
    prompts,
    tokenizer::is_meta_memory_command,
};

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
    let db = engine.db()?;
    let (target_ns, overlays, binding) = match explicit_namespace {
        Some(ns) => (ns.to_owned(), Vec::new(), None),
        None => engine.resolve_session_scopes(Some(session_id), working_dir)?,
    };
    let subject_id = binding
        .as_ref()
        .map(|b| b.primary_subject.clone())
        .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());

    let last_seq = db.get_cursor(session_id, &target_ns).map_err(db_err)?;
    let suppressed = db.suppressed_ranges(session_id).map_err(db_err)?;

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
        &target_ns,
        &overlays,
        &subject_id,
        None,
        &chunk,
        Some(RawRef {
            session_id: session_id.to_owned(),
            seq_from,
            seq_to,
        }),
        config,
    )
    .await?;

    db.advance_cursor(session_id, &target_ns, seq_to)
        .map_err(db_err)?;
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
    let db = engine.db()?;
    let _ = db.run_decay_and_archive(config.max_context_age_days);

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
        let (ns, _, _) =
            engine.resolve_session_scopes(Some(&item.session_id), Some(&item.working_dir))?;
        let last_seq = db.get_cursor(&item.session_id, &ns).map_err(db_err)?;
        if latest_seq > 0 && latest_seq <= last_seq {
            continue;
        }

        let _ = consolidate_session(
            engine,
            session_inspect,
            model,
            &item.session_id,
            None,
            Some(&item.working_dir),
            config,
        )
        .await?;
        processed += 1;
    }
    Ok(processed)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn consolidate_chunk(
    engine: &Arc<MemoryEngine>,
    model: &ModelClient,
    primary_namespace: &str,
    overlay_namespaces: &[String],
    subject_id: &str,
    actor_id: Option<&str>,
    transcript_chunk: &str,
    raw_ref: Option<RawRef>,
    config: &MemoryConfig,
) -> Result<ConsolidationSummary, ExtensionError> {
    let db = engine.db()?;
    let existing = format_existing_context(&db, primary_namespace, overlay_namespaces, 3500)?;
    let current_date = ZonedDateTime::now().strftime("%Y-%m-%d").to_string();
    let user_prompt = prompts::consolidation_user_prompt(
        primary_namespace,
        &current_date,
        &existing,
        transcript_chunk,
    );

    let messages = vec![
        LlmMessage {
            role: LlmRole::System,
            content: vec![LlmContent::Text {
                text: prompts::EXTRACT_SYSTEM.to_owned(),
            }],
            name: None,
            reasoning_content: None,
        },
        LlmMessage {
            role: LlmRole::User,
            content: vec![LlmContent::Text { text: user_prompt }],
            name: None,
            reasoning_content: None,
        },
    ];

    let raw_output = run_helper_chat(model, messages, &config.consolidation_model, 1600).await?;
    let parsed = parse_consolidation_output(&raw_output)?;

    let mut summary = ConsolidationSummary::default();
    let project_ns = overlay_namespaces
        .iter()
        .find(|ns| ns.starts_with("project:"))
        .cloned();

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
                let (_, deleted) = db
                    .soft_delete_memories(primary_namespace, None, Some(pattern), false)
                    .map_err(db_err)?;
                summary.deleted += deleted.len();
                engine.index_cache().invalidate(primary_namespace);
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

        // Route project-scoped facts into the project namespace when running in a workspace.
        let target_ns = if primary_namespace == OWNER_NAMESPACE
            && matches!(domain, MemoryDomain::ProjectCtx | MemoryDomain::Decision)
            && let Some(ref pns) = project_ns
        {
            pns.clone()
        } else {
            primary_namespace.to_owned()
        };

        let outcome = engine.upsert_memory(UpsertMemoryInput {
            namespace: target_ns,
            kind,
            domain,
            subject_id: subject_id.to_owned(),
            actor_id: actor_id.map(str::to_owned),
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

    for memo in parsed.memos {
        if memo.title.trim().is_empty() {
            continue;
        }
        let _ = db.upsert_memo(
            primary_namespace,
            None,
            &memo.title,
            &memo.detail,
            memo.priority,
            memo.due_at.as_deref(),
            raw_ref.as_ref(),
        );
        summary.memos_added += 1;
    }

    Ok(summary)
}

/// Deeply rebuilds and versions a profile snapshot (retaining last 5 versions for rollback).
pub(crate) async fn rebuild_profile_snapshot(
    engine: &Arc<MemoryEngine>,
    model: Option<&ModelClient>,
    namespace: &str,
    reason: &str,
    config: &MemoryConfig,
) -> Result<crate::model::ProfileSnapshot, ExtensionError> {
    let db = engine.db()?;
    let compiled = engine
        .compile_profile_sync(namespace, &[], config.profile_budget_chars)
        .map_err(db_err)?;

    let rendered = if let Some(client) = model {
        let records = db.load_recallable_memories(namespace).map_err(db_err)?;
        if records.is_empty() {
            compiled.prompt_text.clone()
        } else {
            let list_text = records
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
                .join("\n");
            let messages = vec![
                LlmMessage {
                    role: LlmRole::System,
                    content: vec![LlmContent::Text {
                        text: prompts::PROFILE_REBUILD_SYSTEM.to_owned(),
                    }],
                    name: None,
                    reasoning_content: None,
                },
                LlmMessage {
                    role: LlmRole::User,
                    content: vec![LlmContent::Text {
                        text: prompts::profile_rebuild_user_prompt(namespace, &list_text),
                    }],
                    name: None,
                    reasoning_content: None,
                },
            ];
            match run_helper_chat(client, messages, config.effective_profile_model(), 1200).await {
                Ok(text) if !text.trim().is_empty() => text.trim().to_owned(),
                _ => compiled.prompt_text.clone(),
            }
        }
    } else {
        compiled.prompt_text.clone()
    };

    db.save_profile_snapshot(
        namespace,
        &compiled.fingerprint,
        &compiled.structured_json,
        &rendered,
        reason,
    )
    .map_err(db_err)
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
        let text = msg
            .message
            .content
            .iter()
            .filter_map(|c| match c {
                SessionInspectContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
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
    let mut turns = Vec::new();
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
        let text = msg
            .message
            .content
            .iter()
            .filter_map(|c| match c {
                SessionInspectContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = text.trim();
        if trimmed.is_empty() || is_meta_memory_command(trimmed) {
            continue;
        }
        seq_from = seq_from.min(msg.updated_seq);
        seq_to = seq_to.max(msg.updated_seq);
        turns.push(format!("{role}: {trimmed}"));
    }

    if turns.is_empty() {
        return None;
    }

    let joined = turns.join("\n\n");
    let final_chunk = if joined.chars().count() <= max_chars {
        joined
    } else {
        let half = max_chars / 2;
        let head = char_prefix(&joined, half);
        let tail_chars: Vec<char> = joined.chars().collect();
        let tail: String = tail_chars[tail_chars.len().saturating_sub(half)..]
            .iter()
            .collect();
        format!("{head}\n… truncated …\n{tail}")
    };

    Some((final_chunk, seq_from, seq_to))
}

fn format_existing_context(
    db: &crate::db::MemoryDb,
    primary_ns: &str,
    overlays: &[String],
    max_chars: usize,
) -> Result<String, ExtensionError> {
    let mut lines = Vec::new();
    let mut scopes = vec![primary_ns.to_owned()];
    for o in overlays {
        if !scopes.contains(o) {
            scopes.push(o.clone());
        }
    }
    for ns in scopes {
        let recs = db.load_recallable_memories(&ns).map_err(db_err)?;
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
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    serde_json::from_str(stripped)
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
