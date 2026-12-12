//! Session read model -> conversation state DTO projection and latest timeline decoration.

use std::collections::BTreeMap;

use astrcode_core::types::ToolCallId;
use astrcode_protocol::http::{
    ConversationBlockDto, ConversationCursorDto, ConversationStateResponseDto, ToolApprovalDto,
    ToolCallStatusDto,
};
use astrcode_runtime::StreamingSnapshot;
use astrcode_session_projection::{PendingToolApprovalView, SessionReadModel};

use super::{blocks::streaming_assistant_block, fallback_session_title, live::control_from_state};
use crate::protocol_mapping::agent_session_link_to_dto;

pub(in crate::http) fn conversation_state_to_dto(
    session: &SessionReadModel,
    streaming: Option<&StreamingSnapshot>,
    default_workspace_dir: Option<&str>,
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
            .unwrap_or_else(|| {
                fallback_session_title(&session.identity.working_dir, default_workspace_dir)
            }),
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

pub(in crate::http) fn decorate_latest_timeline_items(
    blocks: &mut [ConversationBlockDto],
    is_idle: bool,
    pending_tool_approvals: &BTreeMap<ToolCallId, PendingToolApprovalView>,
) {
    if is_idle {
        finalize_orphaned_tool_blocks(blocks);
    }
    apply_pending_tool_approvals(blocks, pending_tool_approvals);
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
            DurableEvent, DurableEventPayload, PersistedSystemPrompt, SessionStarted, StoredEvent,
            SystemPromptSource,
        },
        tool::SessionToolSelection,
        types::SessionId,
    };
    use astrcode_protocol::http::ToolCallStatusDto;
    use astrcode_session_projection::replay;

    use super::*;
    use crate::http::projection::blocks::tool_call_block;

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

    #[test]
    fn closed_turn_projects_unanswered_tool_call_as_interrupted() {
        let mut blocks = vec![tool_call_block(
            "tool-interrupted".into(),
            "read",
            Some(serde_json::json!({ "path": "README.md" })),
            ToolCallStatusDto::Pending,
        )];

        decorate_latest_timeline_items(&mut blocks, true, &BTreeMap::new());

        assert!(matches!(
            blocks.as_slice(),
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

        let dto = conversation_state_to_dto(&session, Some(&streaming), None);

        assert!(dto.transient_blocks.is_empty());
    }

    #[test]
    fn decorate_latest_timeline_items_applies_pending_tool_approval() {
        let mut blocks = vec![tool_call_block(
            "tool-approval".into(),
            "shell",
            Some(serde_json::json!({ "command": "git push" })),
            ToolCallStatusDto::Pending,
        )];
        let mut approvals = BTreeMap::new();
        approvals.insert(
            "tool-approval".into(),
            PendingToolApprovalView {
                effective_arguments: serde_json::json!({"command": "git push --dry-run"}),
                prompt: "Allow tool `shell` to run a process?\ncargo test".into(),
                rule_key: Some("shell:write".into()),
            },
        );

        decorate_latest_timeline_items(&mut blocks, false, &approvals);

        match &blocks[0] {
            ConversationBlockDto::ToolCall {
                approval: Some(approval),
                ..
            } => {
                assert_eq!(approval.call_id, "tool-approval");
                assert_eq!(
                    approval.effective_arguments,
                    serde_json::json!({"command": "git push --dry-run"})
                );
                assert_eq!(
                    approval.prompt,
                    "Allow tool `shell` to run a process?\ncargo test"
                );
                assert_eq!(approval.rule_key.as_deref(), Some("shell:write"));
            },
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn conversation_state_exposes_cursor_and_active_turn_id() {
        let mut session = session_read_model("session-running");
        session.stats.last_seq = 9;
        session.execution.phase = astrcode_core::event::Phase::Thinking;
        session.execution.unsettled_turn_id = Some("turn-running".into());

        let state = conversation_state_to_dto(&session, None, None);
        assert_eq!(state.cursor.value, "9");
        assert_eq!(
            state.control.active_turn_id.as_deref(),
            Some("turn-running")
        );

        session.execution.phase = astrcode_core::event::Phase::Idle;
        session.execution.unsettled_turn_id = None;
        let idle_state = conversation_state_to_dto(&session, None, None);
        assert!(idle_state.control.active_turn_id.is_none());
    }
}
