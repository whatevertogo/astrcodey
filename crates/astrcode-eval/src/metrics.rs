//! 从 event log 提取行为指标。

use std::collections::BTreeMap;

use astrcode_core::event::{DurableEventPayload, StoredEvent, ToolCallOutcome, TurnEndReason};
use serde::{Deserialize, Serialize};

/// 从 session event log 自动提取的统计指标。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Metrics {
    /// 总 turn 数。
    pub total_turns: usize,
    /// 工具调用次数（按工具名分类）。
    pub tool_calls: BTreeMap<String, usize>,
    /// 错误发生次数。
    pub errors: usize,
    /// 是否触发了 context compaction。
    pub compactions: usize,
    /// 总耗时（ms，从首个 TurnStarted 到最后一个 TurnCompleted）。
    pub total_duration_ms: u64,
    /// 最终完成原因。
    pub finish_reason: String,
}

impl Metrics {
    /// 纯函数：从事件列表提取指标。
    pub fn from_events(events: &[StoredEvent]) -> Self {
        let mut metrics = Self::default();
        let mut first_turn_ts = None;
        let mut last_turn_ts = None;
        let mut calls = BTreeMap::new();

        for event in events {
            match &event.payload {
                DurableEventPayload::TurnStarted => {
                    metrics.total_turns += 1;
                    if first_turn_ts.is_none() {
                        first_turn_ts = Some(event.timestamp);
                    }
                },
                DurableEventPayload::TurnEnded { reason } => {
                    last_turn_ts = Some(event.timestamp);
                    metrics.finish_reason = match reason {
                        TurnEndReason::Completed { finish_reason } => finish_reason.to_string(),
                        TurnEndReason::Failed { .. } => "error".into(),
                        TurnEndReason::Cancelled { .. } => "aborted".into(),
                        TurnEndReason::Interrupted { .. } => "interrupted".into(),
                    };
                },
                DurableEventPayload::ToolCallRequested {
                    call_id, tool_name, ..
                } => {
                    calls.insert(call_id.clone(), tool_name.clone());
                },
                DurableEventPayload::ToolCallSettled {
                    call_id, outcome, ..
                } => {
                    if let Some(tool_name) = calls.remove(call_id) {
                        *metrics.tool_calls.entry(tool_name).or_default() += 1;
                    }
                    if matches!(
                        outcome,
                        ToolCallOutcome::Failed | ToolCallOutcome::Interrupted
                    ) {
                        metrics.errors += 1;
                    }
                },
                DurableEventPayload::ErrorOccurred { .. } => {
                    metrics.errors += 1;
                },
                DurableEventPayload::TranscriptRewritten { .. } => {
                    metrics.compactions += 1;
                },
                _ => {},
            }
        }

        if let (Some(first), Some(last)) = (first_turn_ts, last_turn_ts) {
            metrics.total_duration_ms = (last - first).as_millis().max(0) as u64;
        }

        metrics
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use astrcode_core::{
        compaction::CompactStrategy,
        event::{
            CompactionDetails, DurableEvent, DurableEventPayload, StoredEvent, ToolCallOutcome,
            TranscriptRewriteReason, TurnCompletionReason, TurnEndReason,
        },
        tool::ToolResult,
        types::SessionId,
    };

    use super::*;

    fn stored_event_at(seq: u64, timestamp: &str, payload: DurableEventPayload) -> StoredEvent {
        let event = StoredEvent::new(seq, DurableEvent::session(SessionId::from("s1"), payload));
        let mut value = serde_json::to_value(&event).unwrap();
        value["timestamp"] = serde_json::json!(timestamp);
        serde_json::from_value(value).unwrap()
    }

    fn ok_result() -> ToolResult {
        ToolResult {
            content: "ok".into(),
            is_error: false,
            error: None,
            metadata: BTreeMap::new(),
            duration_ms: None,
        }
    }

    #[test]
    fn from_events_extracts_turns_tools_errors_compactions_and_duration() {
        let events = vec![
            stored_event_at(1, "2026-01-01T00:00:00Z", DurableEventPayload::TurnStarted),
            stored_event_at(
                2,
                "2026-01-01T00:00:00.100Z",
                DurableEventPayload::ToolCallRequested {
                    call_id: "c1".into(),
                    provider_call_id: "p1".into(),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            stored_event_at(
                3,
                "2026-01-01T00:00:00.200Z",
                DurableEventPayload::ToolCallSettled {
                    call_id: "c1".into(),
                    outcome: ToolCallOutcome::Completed,
                    result: ok_result(),
                },
            ),
            stored_event_at(
                4,
                "2026-01-01T00:00:00.300Z",
                DurableEventPayload::ToolCallRequested {
                    call_id: "c2".into(),
                    provider_call_id: "p2".into(),
                    tool_name: "shell".into(),
                    arguments: "{}".into(),
                },
            ),
            stored_event_at(
                5,
                "2026-01-01T00:00:00.400Z",
                DurableEventPayload::ToolCallSettled {
                    call_id: "c2".into(),
                    outcome: ToolCallOutcome::Failed,
                    result: ok_result(),
                },
            ),
            stored_event_at(
                6,
                "2026-01-01T00:00:00.500Z",
                DurableEventPayload::ErrorOccurred {
                    code: 500,
                    message: "boom".into(),
                    recoverable: true,
                },
            ),
            stored_event_at(
                7,
                "2026-01-01T00:00:00.600Z",
                DurableEventPayload::TranscriptRewritten {
                    source_seq: 6,
                    source_fingerprint: "fp".into(),
                    messages: Vec::new(),
                    reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                        trigger: "auto_threshold".into(),
                        pre_tokens: 1000,
                        post_tokens: 200,
                        summary: "sum".into(),
                        transcript_path: None,
                        strategy: CompactStrategy::Auto,
                    }),
                },
            ),
            stored_event_at(
                8,
                "2026-01-01T00:00:01Z",
                DurableEventPayload::TurnEnded {
                    reason: TurnEndReason::Completed {
                        finish_reason: TurnCompletionReason::Stop,
                    },
                },
            ),
            stored_event_at(9, "2026-01-01T00:00:02Z", DurableEventPayload::TurnStarted),
            stored_event_at(
                10,
                "2026-01-01T00:00:02.500Z",
                DurableEventPayload::TurnEnded {
                    reason: TurnEndReason::Cancelled {
                        reason: "user".into(),
                    },
                },
            ),
        ];

        let metrics = Metrics::from_events(&events);
        assert_eq!(metrics.total_turns, 2);
        assert_eq!(metrics.tool_calls.get("read"), Some(&1));
        assert_eq!(metrics.tool_calls.get("shell"), Some(&1));
        assert_eq!(metrics.errors, 2);
        assert_eq!(metrics.compactions, 1);
        assert_eq!(metrics.total_duration_ms, 2500);
        assert_eq!(metrics.finish_reason, "aborted");
    }

    #[test]
    fn from_events_empty_returns_defaults() {
        let metrics = Metrics::from_events(&[]);
        assert_eq!(metrics.total_turns, 0);
        assert!(metrics.tool_calls.is_empty());
        assert_eq!(metrics.errors, 0);
        assert_eq!(metrics.compactions, 0);
        assert_eq!(metrics.total_duration_ms, 0);
        assert!(metrics.finish_reason.is_empty());
    }
}
