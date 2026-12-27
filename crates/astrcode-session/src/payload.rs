//! 事件载荷构造。

use astrcode_core::{
    event::{AgentSessionOutcome, DurableEventPayload, LiveEventPayload, TurnEndReason},
    types::SessionId,
};

/// JSON-RPC 内部错误码，用于 ErrorOccurred 载荷。
pub(crate) const JSON_RPC_INTERNAL_ERROR: i32 = -32603;

pub fn turn_ended_payload(reason: TurnEndReason) -> DurableEventPayload {
    DurableEventPayload::TurnEnded { reason }
}

pub fn agent_run_completed_payload(reason: &TurnEndReason) -> LiveEventPayload {
    LiveEventPayload::AgentRunEnded {
        reason: reason.clone(),
    }
}

/// 构造写入父 session 的 `AgentSessionSettled` 成功载荷。
///
/// `child_session_id` 与父 log 中 [`AgentSessionSpawned`] 一致，投影靠它定位 link；
///
/// [`AgentSessionSpawned`]: astrcode_core::event::DurableEventPayload::AgentSessionSpawned
pub fn agent_session_completed_payload(
    child_session_id: SessionId,
    summary: String,
) -> DurableEventPayload {
    DurableEventPayload::AgentSessionSettled {
        child_session_id,
        outcome: AgentSessionOutcome::Completed { summary },
    }
}

/// 构造写入父 session 的 `AgentSessionSettled` 失败载荷。
pub fn agent_session_failed_payload(
    child_session_id: SessionId,
    error: String,
) -> DurableEventPayload {
    DurableEventPayload::AgentSessionSettled {
        child_session_id,
        outcome: AgentSessionOutcome::Failed { error },
    }
}
