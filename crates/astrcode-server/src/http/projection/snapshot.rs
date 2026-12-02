//! Session read model -> conversation snapshot DTO projection.

use std::collections::BTreeMap;

use astrcode_core::types::ToolCallId;
use astrcode_protocol::http::{
    ConversationBlockDto, ConversationCursorDto, ConversationSnapshotResponseDto,
    ConversationStateResponseDto, ToolApprovalDto, ToolCallStatusDto,
};
use astrcode_runtime::StreamingSnapshot;
use astrcode_session_projection::{PendingToolApprovalView, SessionReadModel};

use super::{
    blocks::{
        compact_summary_block, latest_compaction, streaming_assistant_block, transcript_blocks,
    },
    live::control_from_state,
    session_title_from_working_dir,
};
use crate::protocol_mapping::agent_session_link_to_dto;

pub(in crate::http) fn conversation_to_dto(
    session: &SessionReadModel,
    streaming: Option<&StreamingSnapshot>,
) -> ConversationSnapshotResponseDto {
    let title = session
        .first_user_message()
        .map(str::to_owned)
        .unwrap_or_else(|| session_title_from_working_dir(&session.identity.working_dir));

    // 与 provider_messages 一致：最新 compact 摘要紧挨保留消息之前（被压掉的历史不在 UI 展示）
    let mut blocks: Vec<ConversationBlockDto> = Vec::new();
    let latest_compaction = latest_compaction(&session.model_context.compactions);
    if let Some(compaction) = latest_compaction {
        blocks.push(compact_summary_block(compaction));
    }
    blocks.extend(transcript_blocks(
        &session.model_context.messages,
        &session.presentation.artifacts,
        latest_compaction.map(|compaction| compaction.source_seq),
    ));
    if session.execution.unsettled_turn_id.is_none() {
        finalize_orphaned_tool_blocks(&mut blocks);
    }
    apply_pending_tool_approvals(&mut blocks, &session.execution.pending_tool_approvals);

    // 如果有正在流式传输的 assistant 消息，追加一个 streaming block。
    // durable 投影不含 streaming 消息（`AssistantTextDelta` 是 live 事件），
    // 需要从 runtime 的 live 投影补充，让重连客户端看到已流出的文本。
    if session.execution.unsettled_turn_id.is_some()
        && let Some(msg) = streaming
    {
        blocks.push(streaming_assistant_block(
            msg.message_id.clone(),
            msg.text.clone(),
            msg.reasoning_content.clone(),
        ));
    }

    ConversationSnapshotResponseDto {
        session_id: session.identity.session_id.to_string(),
        session_title: title,
        cursor: ConversationCursorDto {
            value: session.cursor(),
        },
        control: control_from_state(
            session.execution.phase,
            !session.model_context.messages.is_empty(),
            session
                .execution
                .unsettled_turn_id
                .as_ref()
                .map(ToString::to_string),
        ),
        blocks,
        agent_sessions: session
            .agent_sessions
            .iter()
            .map(agent_session_link_to_dto)
            .collect(),
    }
}

pub(in crate::http) fn conversation_state_to_dto(
    session: &SessionReadModel,
    streaming: Option<&StreamingSnapshot>,
) -> ConversationStateResponseDto {
    let transient_blocks = if session.execution.unsettled_turn_id.is_some() {
        streaming
            .map(|message| {
                vec![streaming_assistant_block(
                    message.message_id.clone(),
                    message.text.clone(),
                    message.reasoning_content.clone(),
                )]
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    ConversationStateResponseDto {
        session_id: session.identity.session_id.to_string(),
        session_title: session
            .first_user_message()
            .map(str::to_owned)
            .unwrap_or_else(|| session_title_from_working_dir(&session.identity.working_dir)),
        cursor: ConversationCursorDto {
            value: session.cursor(),
        },
        control: control_from_state(
            session.execution.phase,
            !session.model_context.messages.is_empty(),
            session
                .execution
                .unsettled_turn_id
                .as_ref()
                .map(ToString::to_string),
        ),
        transient_blocks,
        agent_sessions: session
            .agent_sessions
            .iter()
            .map(agent_session_link_to_dto)
            .collect(),
    }
}

pub(in crate::http) fn decorate_timeline_items(
    blocks: &mut [ConversationBlockDto],
    session: &SessionReadModel,
    is_latest_page: bool,
) {
    if !is_latest_page {
        return;
    }
    if session.execution.unsettled_turn_id.is_none() {
        finalize_orphaned_tool_blocks(blocks);
    }
    apply_pending_tool_approvals(blocks, &session.execution.pending_tool_approvals);
}

fn finalize_orphaned_tool_blocks(blocks: &mut [ConversationBlockDto]) {
    for block in blocks {
        let ConversationBlockDto::ToolCall { text, status, .. } = block else {
            continue;
        };
        if *status != ToolCallStatusDto::Pending {
            continue;
        }
        *status = ToolCallStatusDto::Interrupted;
        if text.is_empty() {
            *text = "tool execution interrupted before completion".into();
        }
    }
}

fn apply_pending_tool_approvals(
    blocks: &mut [ConversationBlockDto],
    approvals: &BTreeMap<ToolCallId, PendingToolApprovalView>,
) {
    for block in blocks {
        let ConversationBlockDto::ToolCall {
            id,
            approval: block_approval,
            ..
        } = block
        else {
            continue;
        };
        let Some(approval) = approvals.get(id.as_str()) else {
            continue;
        };
        *block_approval = Some(Box::new(ToolApprovalDto {
            call_id: id.clone(),
            effective_arguments: approval.effective_arguments.clone(),
            prompt: approval.prompt.clone(),
            rule_key: approval.rule_key.clone(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, Event, PersistedSystemPrompt, SessionStarted,
            StoredEvent, SystemPromptSource,
        },
        llm::{LlmContent, LlmMessage, LlmRole},
        tool::SessionToolSelection,
        types::{SessionId, new_message_id},
    };
    use astrcode_protocol::http::{ConversationDeltaDto, ToolCallStatusDto};
    use astrcode_session_projection::replay;

    use super::*;
    use crate::http::projection::live::event_to_deltas;

    fn session_started_event(session_id: SessionId) -> StoredEvent {
        StoredEvent::new(
            0,
            DurableEvent::session(
                session_id,
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: "D:/work/project".into(),
                    model_id: "model".into(),
                    model_override: None,
                    parent: None,
                    tool_selection: SessionToolSelection::default(),
                    source_extension: None,
                    initial_system_prompt: PersistedSystemPrompt {
                        text: "system".into(),
                        fingerprint: "fingerprint".into(),
                        extra_system_prompt: None,
                        source: SystemPromptSource::Native,
                    },
                }),
            ),
        )
    }

    fn session_read_model(session_id: &str) -> SessionReadModel {
        let session_id: SessionId = session_id.into();
        let started = session_started_event(session_id.clone());
        replay(session_id, &[started]).unwrap()
    }

    fn session_with_tool_call(
        session_id: &str,
        call_id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> SessionReadModel {
        let mut session = session_read_model(session_id);
        session.execution.unsettled_turn_id = Some("turn-1".into());
        session
            .model_context
            .messages
            .push(astrcode_session_projection::SequencedLlmMessage {
                message: std::sync::Arc::new(LlmMessage {
                    role: LlmRole::Assistant,
                    content: vec![LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: call_id.into(),
                        name: name.into(),
                        arguments,
                        raw_arguments: None,
                    }],
                    name: None,
                    reasoning_content: None,
                }),
                updated_seq: 1,
                origin: None,
            });
        session
    }

    #[test]
    fn closed_turn_projects_unanswered_tool_call_as_interrupted() {
        let mut session = session_with_tool_call(
            "session-interrupted",
            "tool-interrupted",
            "read",
            serde_json::json!({ "path": "README.md" }),
        );
        session.execution.unsettled_turn_id = None;

        let dto = conversation_to_dto(&session, None);

        assert!(matches!(
            dto.blocks.as_slice(),
            [ConversationBlockDto::ToolCall { status, text, .. }]
                if *status == ToolCallStatusDto::Interrupted
                    && text == "tool execution interrupted before completion"
        ));
    }

    #[test]
    fn closed_turn_ignores_stale_runtime_streaming_snapshot() {
        let session = session_read_model("session-closed");
        let streaming = StreamingSnapshot {
            message_id: "assistant-stale".into(),
            text: "partial answer".into(),
            reasoning_content: None,
        };

        let dto = conversation_to_dto(&session, Some(&streaming));

        assert!(dto.blocks.is_empty());
    }

    #[test]
    fn conversation_snapshot_exposes_full_cursor_and_message_fork_point() {
        let mut session = session_read_model("session-1");
        session.stats.last_seq = 9;
        session
            .model_context
            .messages
            .push(astrcode_session_projection::SequencedLlmMessage {
                message: std::sync::Arc::new(LlmMessage::assistant("hello")),
                updated_seq: 4,
                origin: None,
            });

        let dto = conversation_to_dto(&session, None);

        assert_eq!(dto.cursor.value, "9");
        assert_eq!(dto.blocks.len(), 1);
        assert!(matches!(
            &dto.blocks[0],
            ConversationBlockDto::Assistant {
                storage_seq: Some(4),
                ..
            }
        ));
    }

    #[test]
    fn conversation_snapshot_renders_tool_call_as_structured_block() {
        let mut session = session_with_tool_call(
            "session-1",
            "tool-1",
            "read",
            serde_json::json!({ "path": "Cargo.toml" }),
        );
        session
            .model_context
            .messages
            .push(astrcode_session_projection::SequencedLlmMessage {
                message: std::sync::Arc::new(LlmMessage::tool(
                    "read",
                    "tool-1",
                    "file contents",
                    false,
                )),
                updated_seq: 2,
                origin: None,
            });

        let dto = conversation_to_dto(&session, None);

        assert_eq!(dto.blocks.len(), 1);
        match &dto.blocks[0] {
            ConversationBlockDto::ToolCall {
                id,
                name,
                arguments,
                text,
                status,
                ..
            } => {
                assert_eq!(id, "tool-1");
                assert_eq!(name, "read");
                assert_eq!(arguments, "Cargo.toml");
                assert_eq!(text, "file contents");
                assert!(matches!(status, ToolCallStatusDto::Complete));
            },
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn conversation_snapshot_applies_explicit_pending_tool_approval() {
        let mut session = session_with_tool_call(
            "session-approval",
            "tool-approval",
            "shell",
            serde_json::json!({ "command": "git push" }),
        );
        session.execution.pending_tool_approvals.insert(
            "tool-approval".into(),
            astrcode_session_projection::PendingToolApprovalView {
                effective_arguments: serde_json::json!({"command": "git push --dry-run"}),
                prompt: "Run shell command?".into(),
                rule_key: Some("shell:write".into()),
            },
        );
        let dto = conversation_to_dto(&session, None);

        match &dto.blocks[0] {
            ConversationBlockDto::ToolCall {
                approval: Some(approval),
                ..
            } => {
                assert_eq!(approval.call_id, "tool-approval");
                assert_eq!(
                    approval.effective_arguments,
                    serde_json::json!({"command": "git push --dry-run"})
                );
                assert_eq!(approval.prompt, "Run shell command?");
                assert_eq!(approval.rule_key.as_deref(), Some("shell:write"));
            },
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn conversation_snapshot_shows_only_latest_compact_before_retained_messages() {
        use astrcode_core::compaction::CompactStrategy;
        use astrcode_session_projection::CompactionView;

        use crate::http::projection::blocks::COMPACT_SUMMARY_BLOCK_ID;

        let mut session = session_read_model("session-multi-compact");
        session.stats.last_seq = 20;
        session
            .model_context
            .messages
            .push(astrcode_session_projection::SequencedLlmMessage {
                message: std::sync::Arc::new(LlmMessage::user("latest user")),
                updated_seq: 1,
                origin: None,
            });
        session.model_context.compactions.push(CompactionView {
            trigger: "auto_threshold".into(),
            pre_tokens: 800,
            post_tokens: 100,
            summary: "First compaction".into(),
            transcript_path: None,
            seq: 5,
            source_seq: 4,
            strategy: CompactStrategy::Auto,
        });
        session.model_context.compactions.push(CompactionView {
            trigger: "auto_threshold".into(),
            pre_tokens: 600,
            post_tokens: 80,
            summary: "Second compaction".into(),
            transcript_path: None,
            seq: 12,
            source_seq: 11,
            strategy: CompactStrategy::Auto,
        });

        let dto = conversation_to_dto(&session, None);

        assert_eq!(dto.blocks.len(), 2);
        match &dto.blocks[0] {
            ConversationBlockDto::CompactSummary { id, summary, .. } => {
                assert_eq!(id, COMPACT_SUMMARY_BLOCK_ID);
                assert_eq!(summary, "Second compaction");
            },
            other => panic!("expected CompactSummary, got {other:?}"),
        }
        assert!(matches!(&dto.blocks[1], ConversationBlockDto::User { .. }));
    }

    #[test]
    fn recap_keeps_the_same_shape_in_live_delta_and_reconnected_snapshot() {
        let session_id = SessionId::new("session-recap");
        let recap = StoredEvent::new(
            2,
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::RecapGenerated {
                    text: "Decisions and next steps".into(),
                    source: "manual".into(),
                },
            ),
        );
        let events = vec![
            session_started_event(session_id.clone()),
            StoredEvent::new(
                1,
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::UserMessage {
                        message_id: new_message_id(),
                        text: "Summarize this session".into(),
                        attachments: Vec::new(),
                        accepted_seq: None,
                    },
                ),
            ),
            recap.clone(),
            StoredEvent::new(
                3,
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::ErrorOccurred {
                        code: 500,
                        message: "A later display artifact".into(),
                        recoverable: true,
                    },
                ),
            ),
        ];

        let live_deltas = event_to_deltas(&Event::from(&recap), true);
        let [
            ConversationDeltaDto::AppendBlock {
                block:
                    ConversationBlockDto::Recap {
                        id: live_id,
                        text: live_text,
                        source: live_source,
                    },
            },
        ] = live_deltas.as_slice()
        else {
            panic!("unexpected recap live deltas: {live_deltas:?}");
        };

        let session = replay(session_id, &events).unwrap();
        let snapshot = conversation_to_dto(&session, None);

        assert_eq!(snapshot.cursor.value, "3");
        assert!(matches!(
            snapshot.blocks.as_slice(),
            [
                ConversationBlockDto::User { text, .. },
                ConversationBlockDto::Recap { id, text: recap_text, source },
                ConversationBlockDto::Error { message, .. },
            ] if text == "Summarize this session"
                && id == live_id
                && recap_text == live_text
                && source == live_source
                && message == "A later display artifact"
        ));
    }

    #[test]
    fn conversation_snapshot_and_state_expose_active_turn_id_while_running() {
        let mut session = session_read_model("session-running");
        session.execution.phase = astrcode_core::event::Phase::Thinking;
        session.execution.unsettled_turn_id = Some("turn-running".into());

        let snapshot = conversation_to_dto(&session, None);
        let state = conversation_state_to_dto(&session, None);

        assert_eq!(
            snapshot.control.active_turn_id.as_deref(),
            Some("turn-running")
        );
        assert_eq!(
            state.control.active_turn_id.as_deref(),
            Some("turn-running")
        );

        session.execution.phase = astrcode_core::event::Phase::Idle;
        session.execution.unsettled_turn_id = None;
        let idle_snapshot = conversation_to_dto(&session, None);
        let idle_state = conversation_state_to_dto(&session, None);
        assert!(idle_snapshot.control.active_turn_id.is_none());
        assert!(idle_state.control.active_turn_id.is_none());
    }
}
