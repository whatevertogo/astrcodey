//! `session_inspect` 宿主适配：存储领域模型只在此处映射为稳定 wire DTO。

use std::{future::Future, sync::Arc};

use astrcode_core::{compaction::CompactStrategy, time::format_rfc3339, types::SessionId};
use astrcode_extension_sdk::{
    host::{
        HostOperation,
        internal::{llm_message_to_wire, llm_messages_to_wire},
    },
    session::tool_selection_to_dto,
    wire::{
        ErrorPayload, WireErrorCode,
        host::HostLlmMessage,
        session_inspect::{
            SessionInspectAgentSession, SessionInspectAgentStatusDto, SessionInspectCompaction,
            SessionInspectListItem, SessionInspectListOutput, SessionInspectPendingApproval,
            SessionInspectProviderMessagesOutput, SessionInspectReadModel,
            SessionInspectReadModelOutput, SessionInspectSequencedMessage, SessionInspectSnapshot,
            SessionInspectSnapshotOutput,
        },
    },
};
use astrcode_session_projection::{
    AgentSessionLinkView, AgentSessionStatus, SequencedLlmMessage, SessionReadModel, SessionSummary,
};
use astrcode_storage::{SessionReader, StorageError};

use super::{
    HOST_INVOKE_TIMEOUT,
    session::{message_origin_dto, phase_output},
    wire_payload,
};

pub(super) async fn list(
    operation: HostOperation,
    reader: Arc<dyn SessionReader>,
) -> Result<SessionInspectListOutput, ErrorPayload> {
    let summaries =
        storage_call(operation.wire_name(), reader.list_all_session_summaries()).await?;
    Ok(SessionInspectListOutput {
        sessions: summaries.into_iter().map(list_item).collect(),
    })
}

pub(super) async fn snapshot(
    operation: HostOperation,
    reader: Arc<dyn SessionReader>,
    session_id: SessionId,
) -> Result<SessionInspectSnapshotOutput, ErrorPayload> {
    let model = storage_call(
        operation.wire_name(),
        reader.session_read_model(&session_id),
    )
    .await?;
    Ok(SessionInspectSnapshotOutput {
        snapshot: SessionInspectSnapshot {
            session_id: model.identity.session_id.to_string(),
            cursor: model.cursor(),
            working_dir: model.identity.working_dir.clone(),
            model_id: model.identity.model_id.clone(),
            phase: phase_output(model.execution.phase),
            parent_session_id: model
                .identity
                .parent
                .as_ref()
                .map(|parent| parent.session_id.to_string()),
            source_extension: model.identity.source_extension.clone(),
            message_count: model.model_context.messages.len(),
            pending_tool_call_ids: sorted_pending_tool_call_ids(&model),
            agent_session_count: model.agent_sessions.len(),
        },
    })
}

pub(super) async fn read_model(
    operation: HostOperation,
    reader: Arc<dyn SessionReader>,
    session_id: SessionId,
) -> Result<SessionInspectReadModelOutput, ErrorPayload> {
    let model = storage_call(
        operation.wire_name(),
        reader.session_read_model(&session_id),
    )
    .await?;
    Ok(SessionInspectReadModelOutput {
        read_model: read_model_dto(&model),
    })
}

pub(super) async fn provider_messages(
    operation: HostOperation,
    reader: Arc<dyn SessionReader>,
    session_id: SessionId,
) -> Result<SessionInspectProviderMessagesOutput, ErrorPayload> {
    let model = storage_call(
        operation.wire_name(),
        reader.session_read_model(&session_id),
    )
    .await?;
    Ok(SessionInspectProviderMessagesOutput {
        messages: provider_visible_wire_messages(&model),
    })
}

pub(super) fn provider_visible_wire_messages(model: &SessionReadModel) -> Vec<HostLlmMessage> {
    let messages = astrcode_core::llm::provider_visible_messages(
        model
            .model_context
            .messages
            .iter()
            .map(|message| (*message.message).clone())
            .collect(),
    );
    llm_messages_to_wire(messages)
}

fn sorted_pending_tool_call_ids(model: &SessionReadModel) -> Vec<String> {
    let mut pending_tool_call_ids = model
        .execution
        .pending_tool_calls
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    pending_tool_call_ids.sort();
    pending_tool_call_ids
}

async fn storage_call<T, F>(operation: &str, future: F) -> Result<T, ErrorPayload>
where
    F: Future<Output = Result<T, StorageError>>,
{
    tokio::time::timeout(HOST_INVOKE_TIMEOUT, future)
        .await
        .map_err(|_| ErrorPayload::new(WireErrorCode::Timeout, format!("{operation} timed out")))?
        .map_err(wire_payload)
}

fn list_item(summary: SessionSummary) -> SessionInspectListItem {
    SessionInspectListItem {
        session_id: summary.session_id.to_string(),
        working_dir: summary.working_dir,
        model_id: summary.model_id,
        parent_session_id: summary.parent_session_id.map(|id| id.to_string()),
        source_extension: summary.source_extension,
        created_at: summary.created_at,
        updated_at: summary.updated_at,
        phase: phase_output(summary.phase),
        latest_cursor: summary.latest_cursor,
        first_user_message: summary.first_user_message,
    }
}

pub(super) fn read_model_dto(model: &SessionReadModel) -> SessionInspectReadModel {
    let identity = &model.identity;
    let stats = &model.stats;
    let prompt = &model.system_prompt;
    let model_context = &model.model_context;
    let execution = &model.execution;
    SessionInspectReadModel {
        session_id: identity.session_id.to_string(),
        messages: model_context
            .messages
            .iter()
            .map(sequenced_message_dto)
            .collect(),
        working_dir: identity.working_dir.clone(),
        model_id: identity.model_id.clone(),
        phase: phase_output(execution.phase),
        system_prompt: Some(prompt.combined_text()),
        extra_system_prompt: prompt.extra.clone(),
        system_prompt_fingerprint: Some(prompt.fingerprint.clone()),
        pending_tool_call_ids: sorted_pending_tool_call_ids(model),
        pending_tool_approvals: execution
            .pending_tool_approvals
            .iter()
            .map(|(id, approval)| {
                (
                    id.to_string(),
                    SessionInspectPendingApproval {
                        prompt: approval.prompt.clone(),
                        rule_key: approval.rule_key.clone(),
                    },
                )
            })
            .collect(),
        created_at: format_rfc3339(stats.created_at),
        updated_at: format_rfc3339(stats.updated_at),
        parent_session_id: identity
            .parent
            .as_ref()
            .map(|parent| parent.session_id.to_string()),
        tool_selection: Some(tool_selection_to_dto(identity.tool_selection.clone())),
        source_extension: identity.source_extension.clone(),
        agent_sessions: model.agent_sessions.iter().map(agent_session_dto).collect(),
        compactions: model_context
            .compactions
            .iter()
            .map(|boundary| {
                let (strategy, keep_recent_turns) = compact_strategy(boundary.strategy);
                SessionInspectCompaction {
                    trigger: boundary.trigger.clone(),
                    pre_tokens: boundary.pre_tokens,
                    post_tokens: boundary.post_tokens,
                    summary: boundary.summary.clone(),
                    transcript_path: boundary.transcript_path.clone(),
                    seq: boundary.seq,
                    source_seq: boundary.source_seq,
                    strategy: strategy.into(),
                    keep_recent_turns,
                }
            })
            .collect(),
        latest_seq: Some(stats.last_seq),
    }
}

fn sequenced_message_dto(message: &SequencedLlmMessage) -> SessionInspectSequencedMessage {
    SessionInspectSequencedMessage {
        message_id: message.message_id.as_ref().map(|id| id.as_str().to_owned()),
        message: llm_message_to_wire((*message.message).clone()),
        updated_seq: message.updated_seq,
        origin: message.origin.map(message_origin_dto),
    }
}

fn agent_session_dto(agent: &AgentSessionLinkView) -> SessionInspectAgentSession {
    SessionInspectAgentSession {
        child_session_id: agent.child_session_id.to_string(),
        tool_call_id: agent.tool_call_id.as_ref().map(ToString::to_string),
        agent_name: agent.agent_name.clone(),
        task: agent.task.clone(),
        status: match agent.status {
            AgentSessionStatus::Running => SessionInspectAgentStatusDto::Running,
            AgentSessionStatus::Completed => SessionInspectAgentStatusDto::Completed,
            AgentSessionStatus::Failed => SessionInspectAgentStatusDto::Failed,
        },
        summary: agent.summary.clone(),
        error: agent.error.clone(),
    }
}

fn compact_strategy(strategy: CompactStrategy) -> (&'static str, Option<usize>) {
    match strategy {
        CompactStrategy::Auto => ("auto", None),
        CompactStrategy::Manual { keep_recent_turns } => ("manual", keep_recent_turns),
        CompactStrategy::ReactivePromptTooLong => ("reactive_prompt_too_long", None),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, PersistedSystemPrompt, Phase, SessionStarted,
            StoredEvent, SystemPromptSource,
        },
        llm::{LlmMessage, TranscriptMessageOrigin},
        tool::SessionToolSelection,
    };
    use astrcode_session_projection::replay;

    use super::*;

    #[test]
    fn read_model_mapping_uses_stable_wire_names() {
        let session_id = SessionId::new("session-1");
        let mut model = replay(
            session_id.clone(),
            &[StoredEvent::new(
                0,
                DurableEvent::session(
                    session_id,
                    DurableEventPayload::SessionStarted(SessionStarted {
                        working_dir: "/workspace".into(),
                        model_id: "model".into(),
                        model_override: None,
                        parent: None,
                        tool_selection: SessionToolSelection::default(),
                        source_extension: None,
                        initial_system_prompt: PersistedSystemPrompt {
                            prompt: astrcode_core::event::RenderedSystemPrompt::dynamic_only(
                                "system",
                            ),
                            extra_system_prompt: None,
                            source: SystemPromptSource::Native,
                        },
                    }),
                ),
            )],
        )
        .unwrap();
        model.execution.phase = Phase::CallingTool;
        model.model_context.messages.push(SequencedLlmMessage {
            message_id: None,
            message: Arc::new(LlmMessage::tool("probe", "call-1", "failed", true)),
            updated_seq: 2,
            origin: Some(TranscriptMessageOrigin::ToolCallFailed),
        });

        let value = serde_json::to_value(SessionInspectReadModelOutput {
            read_model: read_model_dto(&model),
        })
        .expect("serialize mapped model");

        assert_eq!(value["read_model"]["session_id"], "session-1");
        assert_eq!(value["read_model"]["phase"], "calling_tool");
        assert_eq!(
            value["read_model"]["messages"][0]["message"]["content"][0]["type"],
            "tool_result"
        );
        assert_eq!(
            value["read_model"]["messages"][0]["origin"],
            "tool_call_failed"
        );
    }

    #[test]
    fn agent_session_mapping_uses_closed_statuses_without_placeholder_fields() {
        let cases = [
            (
                AgentSessionStatus::Running,
                SessionInspectAgentStatusDto::Running,
                "running",
            ),
            (
                AgentSessionStatus::Completed,
                SessionInspectAgentStatusDto::Completed,
                "completed",
            ),
            (
                AgentSessionStatus::Failed,
                SessionInspectAgentStatusDto::Failed,
                "failed",
            ),
        ];

        for (status, expected_status, expected_wire) in cases {
            let dto = agent_session_dto(&AgentSessionLinkView {
                child_session_id: SessionId::new(format!("child-{expected_wire}")),
                tool_call_id: None,
                agent_name: "reviewer".into(),
                task: "review".into(),
                status,
                summary: None,
                error: None,
            });
            assert_eq!(dto.status, expected_status);

            let value = serde_json::to_value(dto).expect("serialize agent session");
            assert_eq!(value["status"], expected_wire);
            assert!(value.get("phase").is_none());
            assert!(value.get("currentTool").is_none());
        }
    }
}
