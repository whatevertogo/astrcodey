//! Turn、step、输入、工具调用与审批的执行状态投影。

use std::collections::{BTreeMap, HashSet};

use astrcode_core::{
    event::{DurableEventPayload, Phase, StepEndReason, StoredEvent},
    types::{ToolCallId, TurnId},
    user_input::UserInput,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingToolApprovalView {
    pub effective_arguments: serde_json::Value,
    pub prompt: String,
    pub rule_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInput {
    pub accepted_seq: u64,
    pub input: UserInput,
    /// 接受时归属的 turn(steering inject);排队输入为 `None`,由后续 turn FIFO 启动。
    pub turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionExecutionState {
    pub phase: Phase,
    pub unsettled_turn_id: Option<TurnId>,
    pub pending_inputs: Vec<PendingInput>,
    pub pending_tool_calls: HashSet<ToolCallId>,
    pub pending_tool_approvals: BTreeMap<ToolCallId, PendingToolApprovalView>,
    pub active_step: Option<ActiveStepView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStepView {
    pub step_index: u32,
    pub attempt: u32,
    pub end_reason: Option<StepEndReason>,
}

/// 推进 `phase` / `unsettled_turn_id` / `pending_tool_calls` 状态机，返回本事件是否触发了
/// turn 收口（`TurnEnded` 命中或 `SessionForked`），供完整读模型同步清理审批与活跃 step。
pub(crate) fn apply_phase_transition(
    event: &StoredEvent,
    phase: &mut Phase,
    unsettled_turn_id: &mut Option<TurnId>,
    pending_tool_calls: &mut HashSet<ToolCallId>,
) -> bool {
    match &event.payload {
        DurableEventPayload::TurnStarted => {
            *phase = Phase::Thinking;
            *unsettled_turn_id = event.turn_id.clone();
            false
        },
        DurableEventPayload::UserMessage { .. } | DurableEventPayload::AssistantMessage { .. } => {
            *phase = Phase::Thinking;
            false
        },
        DurableEventPayload::ToolCallRequested { call_id, .. } => {
            pending_tool_calls.insert(call_id.clone());
            *phase = Phase::CallingTool;
            false
        },
        DurableEventPayload::ToolApprovalRequested { .. } => {
            *phase = Phase::CallingTool;
            false
        },
        DurableEventPayload::ToolCallSettled { call_id, .. } => {
            pending_tool_calls.remove(call_id);
            *phase = if pending_tool_calls.is_empty() {
                Phase::Thinking
            } else {
                Phase::CallingTool
            };
            false
        },
        DurableEventPayload::TurnEnded { .. }
            if event.turn_id.is_none()
                || unsettled_turn_id.is_none()
                || event.turn_id.as_ref() == unsettled_turn_id.as_ref() =>
        {
            *phase = Phase::Idle;
            *unsettled_turn_id = None;
            pending_tool_calls.clear();
            true
        },
        DurableEventPayload::SessionForked { .. } => {
            *phase = Phase::Idle;
            *unsettled_turn_id = None;
            pending_tool_calls.clear();
            true
        },
        DurableEventPayload::ErrorOccurred { .. } => {
            *phase = Phase::Error;
            false
        },
        _ => false,
    }
}

pub(crate) fn apply_event(event: &StoredEvent, execution: &mut SessionExecutionState) {
    if !execution.pending_inputs.is_empty()
        && let Some(accepted_seq) = settled_input_seq(&event.payload)
    {
        execution
            .pending_inputs
            .retain(|input| input.accepted_seq != accepted_seq);
    }
    if apply_phase_transition(
        event,
        &mut execution.phase,
        &mut execution.unsettled_turn_id,
        &mut execution.pending_tool_calls,
    ) {
        execution.pending_tool_approvals.clear();
        execution.active_step = None;
    }
    match &event.payload {
        DurableEventPayload::StepStarted {
            step_index,
            attempt,
        } => {
            execution.active_step = Some(ActiveStepView {
                step_index: *step_index,
                attempt: *attempt,
                end_reason: None,
            });
        },
        DurableEventPayload::StepEnded {
            step_index,
            attempt,
            reason,
        } => {
            if let Some(step) = execution.active_step.as_mut()
                && step.step_index == *step_index
                && step.attempt == *attempt
            {
                step.end_reason = Some(reason.clone());
            }
        },
        DurableEventPayload::UserInputAccepted { input } => {
            execution.pending_inputs.push(PendingInput {
                accepted_seq: event.seq,
                input: input.clone(),
                turn_id: event.turn_id.clone(),
            });
        },
        DurableEventPayload::ToolApprovalRequested {
            call_id,
            arguments,
            prompt,
            rule_key,
            ..
        } => {
            execution.pending_tool_approvals.insert(
                call_id.clone(),
                PendingToolApprovalView {
                    effective_arguments: arguments.clone(),
                    prompt: prompt.clone(),
                    rule_key: rule_key.clone(),
                },
            );
        },
        DurableEventPayload::ToolApprovalResolved { call_id, .. }
        | DurableEventPayload::ToolCallSettled { call_id, .. } => {
            execution.pending_tool_approvals.remove(call_id);
        },
        _ => {},
    }
}

pub(crate) fn settled_input_seq(payload: &DurableEventPayload) -> Option<u64> {
    match payload {
        DurableEventPayload::UserMessage { accepted_seq, .. } => *accepted_seq,
        DurableEventPayload::UserInputDiscarded { accepted_seq, .. } => Some(*accepted_seq),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{DurableEvent, DurableEventPayload, StoredEvent},
        types::{SessionId, new_message_id},
        user_input::UserInput,
    };

    use super::{SessionExecutionState, apply_event};

    #[test]
    fn matching_user_message_consumes_accepted_input() {
        let session_id = SessionId::new("session-pending");
        let turn_id = astrcode_core::types::new_turn_id();
        let input = UserInput::text_only("queued");
        let mut execution = SessionExecutionState::default();

        apply_event(
            &StoredEvent::new(
                1,
                DurableEvent::new(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    DurableEventPayload::UserInputAccepted {
                        input: input.clone(),
                    },
                ),
            ),
            &mut execution,
        );
        assert_eq!(execution.pending_inputs.len(), 1);
        assert_eq!(
            execution.pending_inputs[0].turn_id.as_ref(),
            Some(&turn_id),
            "pending input must keep the accepting turn attribution from the envelope"
        );

        apply_event(
            &StoredEvent::new(
                2,
                DurableEvent::session(
                    session_id,
                    DurableEventPayload::UserMessage {
                        message_id: new_message_id(),
                        text: input.text,
                        attachments: input.attachments,
                        accepted_seq: Some(1),
                    },
                ),
            ),
            &mut execution,
        );

        assert!(execution.pending_inputs.is_empty());
    }
}
