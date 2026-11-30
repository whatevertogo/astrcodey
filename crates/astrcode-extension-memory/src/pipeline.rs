//! Memory pipeline — SessionStart / post-`memory_save` batch extraction from changed rollouts.

use std::path::Path;

use astrcode_extension_sdk::{
    extension::ExtensionError,
    host::{ModelClient, SessionInspectClient},
    llm::{LlmContent, LlmMessage, LlmRole},
    types::project_key_from_path,
    wire::session_inspect::{
        SessionInspectContent, SessionInspectListItem, SessionInspectReadModel,
    },
};
use jiff::{Timestamp, ZonedDateTime};
use serde::Deserialize;

use crate::{
    config::MemoryConfig,
    prompts,
    scope::ScopedMemoryStores,
    store::{MemoryEntry, MemoryStore, Phase1Output, ProcessedSession},
};

#[derive(Clone)]
struct Candidate {
    summary: SessionInspectListItem,
    updated_at: Timestamp,
}

#[derive(Debug, Deserialize)]
struct BatchPhase1Output {
    #[serde(default)]
    sessions: Vec<SessionExtraction>,
}

#[derive(Debug, Deserialize)]
struct SessionExtraction {
    session_id: String,
    #[serde(default)]
    memories: Vec<MemoryEntry>,
}

pub async fn run(
    scoped: &ScopedMemoryStores,
    session_inspect: SessionInspectClient,
    small_model: &ModelClient,
    current_session_id: &str,
    current_working_dir: &str,
    config: &MemoryConfig,
) -> Result<(), ExtensionError> {
    let store = scoped.project.as_ref();
    let current_project_key = project_key_from_path(Path::new(current_working_dir));

    if let Ok(n) = store.cleanup_old_contexts(config.max_context_age_days)
        && n > 0
    {
        tracing::debug!(deleted = n, "cleaned up old context files");
    }

    let candidates = find_changed_candidates(
        session_inspect.clone(),
        store,
        current_session_id,
        &current_project_key,
        config.max_changed_sessions,
    )
    .await?;
    if candidates.is_empty() {
        return Ok(());
    }

    let existing_memory = tokio::task::spawn_blocking({
        let user = scoped.user.clone();
        let project = scoped.project.clone();
        move || format_existing_memories(&user, &project, 6000)
    })
    .await
    .map_err(|e| ExtensionError::Internal(e.to_string()))?
    .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let extractions = extract_batch(
        session_inspect,
        small_model,
        &candidates,
        &existing_memory,
        config.min_conversation_chars,
    )
    .await?;

    if !extractions.is_empty() {
        write_contexts(store, &extractions)?;
        ingest_pipeline_extractions(scoped, &extractions)?;

        if config.max_contexts > 0 {
            let _ = scoped.user.memory_index().trim_to_max(config.max_contexts);
            let _ = store.memory_index().trim_to_max(config.max_contexts);
        }
    }

    // Mark every candidate processed (including short conversations skipped by
    // `extract_batch` and sessions that returned empty memories) to avoid re-running LLM.
    mark_processed(store, &candidates)?;
    Ok(())
}

/// MEMORY.md 不存在视为空;其他 IO 错误(权限、损坏等)必须传播,不能静默当成空记忆。
fn read_memory_or_empty(store: &MemoryStore) -> std::io::Result<String> {
    match store.read_memory() {
        Ok(content) => Ok(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn format_existing_memories(
    user: &MemoryStore,
    project: &MemoryStore,
    max_chars: usize,
) -> std::io::Result<String> {
    let user_md = read_memory_or_empty(user)?;
    let project_md = read_memory_or_empty(project)?;
    let combined = format!("### User memory\n{user_md}\n\n### Project memory\n{project_md}");
    if combined.chars().count() <= max_chars {
        return Ok(combined);
    }
    Ok(format!(
        "{}…",
        crate::store::char_prefix(&combined, max_chars)
    ))
}

async fn find_changed_candidates(
    session_inspect: SessionInspectClient,
    store: &MemoryStore,
    current_session_id: &str,
    current_project_key: &str,
    max_candidates: usize,
) -> Result<Vec<Candidate>, ExtensionError> {
    let summaries = session_inspect
        .list()
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .sessions;
    let processed = store
        .list_processed()
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let mut candidates: Vec<Candidate> = summaries
        .into_iter()
        .filter_map(|s| {
            if s.session_id == current_session_id {
                return None;
            }
            if project_key_from_path(Path::new(&s.working_dir)) != current_project_key {
                return None;
            }
            if s.parent_session_id.is_some() {
                return None;
            }
            if s.source_extension.is_some() {
                return None;
            }
            if processed.get(s.session_id.as_str()) == Some(&s.updated_at) {
                return None;
            }
            let updated = s.updated_at.parse::<Timestamp>().ok()?;
            Some(Candidate {
                summary: s,
                updated_at: updated,
            })
        })
        .collect();

    candidates.sort_by_key(|c| std::cmp::Reverse(c.updated_at));
    candidates.truncate(max_candidates);
    Ok(candidates)
}

async fn extract_batch(
    session_inspect: SessionInspectClient,
    small_model: &ModelClient,
    candidates: &[Candidate],
    existing_memories: &str,
    min_conversation_chars: usize,
) -> Result<Vec<(Candidate, Phase1Output)>, ExtensionError> {
    let mut blocks = Vec::new();
    let mut eligible = Vec::new();

    for candidate in candidates {
        let session_id = &candidate.summary.session_id;
        let read_model = session_inspect
            .read_model(session_id)
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?
            .read_model;

        let conversation = extract_conversation(&read_model);
        if conversation.chars().count() < min_conversation_chars {
            continue;
        }

        blocks.push(format!(
            "### session_id: {}\n{conversation}",
            session_id.as_str()
        ));
        eligible.push(candidate.clone());
    }

    if blocks.is_empty() {
        return Ok(Vec::new());
    }

    let current_date = ZonedDateTime::now().strftime("%Y-%m-%d").to_string();
    let user_prompt =
        prompts::batch_user_prompt(&blocks.join("\n\n"), &current_date, existing_memories);
    let messages = vec![
        LlmMessage {
            role: LlmRole::System,
            content: vec![LlmContent::Text {
                text: prompts::EXTRACT_SYSTEM.to_string(),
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

    let text = small_model
        .small_chat_collected(messages)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .content;

    let batch = parse_batch_output(&text)?;
    Ok(map_batch_to_candidates(&eligible, batch))
}

fn parse_batch_output(text: &str) -> Result<BatchPhase1Output, ExtensionError> {
    let text = text.trim();
    let json_str = text
        .strip_prefix("```json")
        .and_then(|s| s.strip_suffix("```"))
        .map(|s| s.trim())
        .unwrap_or(text);
    serde_json::from_str(json_str)
        .map_err(|e| ExtensionError::Internal(format!("parse batch extraction: {e}")))
}

fn map_batch_to_candidates(
    candidates: &[Candidate],
    batch: BatchPhase1Output,
) -> Vec<(Candidate, Phase1Output)> {
    let mut by_id: std::collections::BTreeMap<String, Vec<MemoryEntry>> =
        std::collections::BTreeMap::new();
    for session in batch.sessions {
        by_id.insert(session.session_id, session.memories);
    }

    let mut results = Vec::new();
    for candidate in candidates {
        let sid = candidate.summary.session_id.as_str();
        let memories = by_id.remove(sid).unwrap_or_default();
        results.push((candidate.clone(), Phase1Output { memories }));
    }
    results
}

fn extract_conversation(read_model: &SessionInspectReadModel) -> String {
    const MAX_BYTES: usize = 2000;
    const MAX_TURNS: usize = 15;

    let turns: Vec<String> = read_model
        .messages
        .iter()
        .filter_map(|msg| {
            let role = match msg.message.role.as_str() {
                "user" => "User",
                "assistant" => "Assistant",
                _ => return None,
            };
            let text = msg
                .message
                .content
                .iter()
                .filter_map(|content| match content {
                    SessionInspectContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                None
            } else {
                Some(format!("{role}: {text}"))
            }
        })
        .take(MAX_TURNS)
        .collect();

    if turns.is_empty() {
        return String::new();
    }

    let total_bytes: usize = turns.iter().map(|t| t.len()).sum();
    if total_bytes <= MAX_BYTES {
        return turns.join("\n\n");
    }

    let budget = MAX_BYTES / 2;
    let mut head = Vec::new();
    let mut head_bytes = 0;
    let mut tail = Vec::new();
    let mut tail_bytes = 0;

    for turn in &turns {
        if head_bytes + turn.len() <= budget {
            head.push(turn.as_str());
            head_bytes += turn.len();
        } else {
            break;
        }
    }

    for turn in turns.iter().rev() {
        if tail_bytes + turn.len() <= budget {
            tail.push(turn.as_str());
            tail_bytes += turn.len();
        } else {
            break;
        }
    }
    tail.reverse();

    let truncated_count = turns.len() - head.len() - tail.len();
    let marker = format!("… {truncated_count} turns truncated …");
    let mut result = head;
    result.push(marker.as_str());
    result.extend(tail);
    result.join("\n\n")
}

fn mark_processed(store: &MemoryStore, candidates: &[Candidate]) -> Result<(), ExtensionError> {
    let processed: Vec<ProcessedSession> = candidates
        .iter()
        .map(|c| ProcessedSession {
            session_id: c.summary.session_id.clone(),
            updated_at: c.summary.updated_at.clone(),
        })
        .collect();
    store
        .commit_pipeline_result(&processed, &[])
        .map_err(|e| ExtensionError::Internal(e.to_string()))
}

fn write_contexts(
    store: &MemoryStore,
    extractions: &[(Candidate, Phase1Output)],
) -> Result<(), ExtensionError> {
    let context_files: Vec<(String, String)> = extractions
        .iter()
        .filter(|(_, output)| {
            output
                .memories
                .iter()
                .any(|m| m.category != crate::scope::USER_CATEGORY)
        })
        .map(|(candidate, output)| {
            let memories: String = output
                .memories
                .iter()
                .filter(|m| m.category != crate::scope::USER_CATEGORY)
                .map(|m| format!("- [{}] {}", m.category, m.content))
                .collect::<Vec<_>>()
                .join("\n");
            let filename = format!("{}.md", candidate.summary.session_id);
            let content = format!(
                "# Session {}\n\n## Extracted Memories\n{}",
                candidate.summary.session_id, memories
            );
            (filename, content)
        })
        .collect();

    if context_files.is_empty() {
        return Ok(());
    }

    store
        .commit_pipeline_result(&[], &context_files)
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    Ok(())
}

fn ingest_pipeline_extractions(
    scoped: &ScopedMemoryStores,
    extractions: &[(Candidate, Phase1Output)],
) -> Result<(), ExtensionError> {
    for (candidate, output) in extractions {
        if output.memories.is_empty() {
            continue;
        }
        let session_id = candidate.summary.session_id.as_str();
        scoped
            .ingest_extracted_entries(
                &output.memories,
                crate::index::MemorySource::Pipeline,
                Some(session_id),
            )
            .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_extension_sdk::{
        extension::ExtensionCapability,
        host::{
            HostError, HostOperation,
            internal::{HostInvoker, HostScope, extension_host},
        },
        wire::{session::SessionPhaseDto, session_inspect::SessionInspectListOutput},
    };
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::store::MemoryStorePool;

    struct InspectListHost(Vec<SessionInspectListItem>);

    #[async_trait::async_trait]
    impl HostInvoker for InspectListHost {
        async fn invoke(
            &self,
            operation: HostOperation,
            _input: Value,
        ) -> Result<Value, HostError> {
            assert_eq!(operation, HostOperation::SessionInspectList);
            Ok(serde_json::to_value(SessionInspectListOutput {
                sessions: self.0.clone(),
            })
            .unwrap())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn session_item(id: &str, working_dir: &str, updated_at: &str) -> SessionInspectListItem {
        SessionInspectListItem {
            session_id: id.into(),
            working_dir: working_dir.into(),
            model_id: "test-model".into(),
            parent_session_id: None,
            source_extension: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: updated_at.into(),
            phase: SessionPhaseDto::Idle,
            latest_cursor: "1".into(),
            first_user_message: None,
        }
    }

    #[tokio::test]
    async fn find_changed_candidates_isolates_sessions_by_project_key() {
        let temp = TempDir::new().unwrap();
        let pool = MemoryStorePool::new();
        pool.set_root(temp.path().join("memory")).unwrap();
        let project_a = temp.path().join("project-a");
        let project_b = temp.path().join("project-b");
        std::fs::create_dir_all(&project_a).unwrap();
        std::fs::create_dir_all(&project_b).unwrap();
        let project_a_str = project_a.to_string_lossy().into_owned();
        let project_b_str = project_b.to_string_lossy().into_owned();

        let scoped_a = pool.get_scoped(&project_a_str).unwrap();
        let host = extension_host(
            Arc::new(InspectListHost(vec![
                session_item("current-a", &project_a_str, "2026-01-03T00:00:00Z"),
                session_item("other-project-b", &project_b_str, "2026-01-04T00:00:00Z"),
                session_item("older-a", &project_a_str, "2026-01-01T00:00:00Z"),
                session_item("newer-a", &project_a_str, "2026-01-02T00:00:00Z"),
            ])),
            HostScope::new(
                [ExtensionCapability::SessionInspect],
                [HostOperation::SessionInspectList],
                true,
                true,
            ),
        );

        let project_key = project_key_from_path(&project_a);
        let candidates = find_changed_candidates(
            host.session_inspect().unwrap(),
            scoped_a.project.as_ref(),
            "current-a",
            &project_key,
            10,
        )
        .await
        .unwrap();

        let ids: Vec<&str> = candidates
            .iter()
            .map(|c| c.summary.session_id.as_str())
            .collect();
        assert_eq!(ids, vec!["newer-a", "older-a"]);
    }
}
