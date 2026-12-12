//! Shared zero-allocation walker for projecting stored transcript messages into UI/protocol views.

use astrcode_core::{
    compaction::{is_compact_summary_message, is_synthetic_context_message},
    llm::{LlmContent, LlmMessage, LlmRole, TranscriptMessage, TranscriptMessageOrigin},
};

use crate::SequencedLlmMessage;

/// Options controlling how synthetic and compact-summary messages are handled during traversal.
#[derive(Debug, Clone, Copy, Default)]
pub struct TranscriptWalkOptions {
    /// Skip `TurnAborted` and synthetic context messages (including compact summaries).
    pub skip_synthetic: bool,
    /// Emit compact summary messages as [`TranscriptItem::CompactSummary`] instead of their role.
    pub distinguish_compact_summary: bool,
}

/// Borrowed item emitted in transcript order while walking stored messages.
pub enum TranscriptItem<'a> {
    CompactSummary {
        index: usize,
        message: &'a LlmMessage,
    },
    System {
        index: usize,
        message: &'a LlmMessage,
    },
    User {
        index: usize,
        message: &'a LlmMessage,
    },
    AssistantMessage {
        index: usize,
        message: &'a LlmMessage,
        origin: Option<TranscriptMessageOrigin>,
    },
    ToolCall {
        index: usize,
        call_id: &'a str,
        name: &'a str,
        arguments: &'a serde_json::Value,
    },
    ToolResult {
        index: usize,
        message: &'a LlmMessage,
        origin: Option<TranscriptMessageOrigin>,
        tool_call_id: &'a str,
        content: &'a str,
        is_error: bool,
    },
    /// Tool-role message carrying no `LlmContent::ToolResult` part (fallback display).
    UnstructuredTool {
        index: usize,
        message: &'a LlmMessage,
        origin: Option<TranscriptMessageOrigin>,
    },
}

/// Walks sequenced read-model messages in order without allocating intermediate vectors.
pub fn walk_sequenced_messages<'a>(
    messages: &'a [SequencedLlmMessage],
    options: TranscriptWalkOptions,
    visit: impl FnMut(TranscriptItem<'a>),
) {
    walk_transcript_entries(
        messages
            .iter()
            .map(|entry| (entry.message.as_ref(), entry.origin)),
        options,
        visit,
    );
}

/// Walks persisted transcript messages (e.g. `SessionForked`) in order without extra allocations.
pub fn walk_persisted_messages<'a>(
    messages: &'a [TranscriptMessage],
    options: TranscriptWalkOptions,
    visit: impl FnMut(TranscriptItem<'a>),
) {
    walk_transcript_entries(
        messages.iter().map(|entry| (&entry.message, entry.origin)),
        options,
        visit,
    );
}

fn walk_transcript_entries<'a>(
    entries: impl Iterator<Item = (&'a LlmMessage, Option<TranscriptMessageOrigin>)>,
    options: TranscriptWalkOptions,
    mut visit: impl FnMut(TranscriptItem<'a>),
) {
    for (index, (message, origin)) in entries.enumerate() {
        if options.skip_synthetic
            && (origin == Some(TranscriptMessageOrigin::TurnAborted)
                || is_synthetic_context_message(message))
        {
            continue;
        }
        if options.distinguish_compact_summary && is_compact_summary_message(message) {
            visit(TranscriptItem::CompactSummary { index, message });
            continue;
        }

        match message.role {
            LlmRole::System => visit(TranscriptItem::System { index, message }),
            LlmRole::User => visit(TranscriptItem::User { index, message }),
            LlmRole::Assistant => {
                visit(TranscriptItem::AssistantMessage {
                    index,
                    message,
                    origin,
                });
                for content in &message.content {
                    if let LlmContent::ToolCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } = content
                    {
                        visit(TranscriptItem::ToolCall {
                            index,
                            call_id,
                            name,
                            arguments,
                        });
                    }
                }
            },
            LlmRole::Tool => {
                let mut emitted_result = false;
                for content in &message.content {
                    if let LlmContent::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                    } = content
                    {
                        visit(TranscriptItem::ToolResult {
                            index,
                            message,
                            origin,
                            tool_call_id,
                            content,
                            is_error: *is_error,
                        });
                        emitted_result = true;
                    }
                }
                if !emitted_result {
                    visit(TranscriptItem::UnstructuredTool {
                        index,
                        message,
                        origin,
                    });
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_core::{compaction::COMPACT_SUMMARY_MARKER, llm::turn_aborted_context_message};

    use super::*;

    fn sequenced(
        message: LlmMessage,
        origin: Option<TranscriptMessageOrigin>,
    ) -> SequencedLlmMessage {
        SequencedLlmMessage {
            message: Arc::new(message),
            message_id: None,
            updated_seq: 1,
            origin,
        }
    }

    #[test]
    fn skips_synthetic_and_preserves_original_indices() {
        let messages = vec![
            TranscriptMessage {
                message: LlmMessage::user("first"),
                message_id: None,
                origin: None,
            },
            TranscriptMessage {
                message: turn_aborted_context_message(),
                message_id: None,
                origin: Some(TranscriptMessageOrigin::TurnAborted),
            },
            TranscriptMessage {
                message: LlmMessage::user("second"),
                message_id: None,
                origin: None,
            },
        ];

        let mut indices = Vec::new();
        walk_persisted_messages(
            &messages,
            TranscriptWalkOptions {
                skip_synthetic: true,
                distinguish_compact_summary: false,
            },
            |item| {
                if let TranscriptItem::User { index, .. } = item {
                    indices.push(index);
                }
            },
        );
        assert_eq!(indices, vec![0, 2]);
    }

    #[test]
    fn emits_compact_summary_tool_calls_results_and_unstructured_fallback() {
        let compact = LlmMessage::user(format!("{COMPACT_SUMMARY_MARKER}\ncompact body"));
        let assistant = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![
                LlmContent::Text {
                    text: "running tools".into(),
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "c1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    raw_arguments: None,
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "c2".into(),
                    name: "grep".into(),
                    arguments: serde_json::json!({"q": "x"}),
                    raw_arguments: None,
                },
            ],
            name: None,
            reasoning_content: None,
        };
        let tool_ok = LlmMessage::tool("read", "c1", "ok", false);
        let tool_plain = LlmMessage {
            role: LlmRole::Tool,
            content: vec![LlmContent::Text {
                text: "raw fallback".into(),
            }],
            name: Some("custom".into()),
            reasoning_content: None,
        };

        let messages = vec![
            sequenced(compact, None),
            sequenced(assistant, None),
            sequenced(tool_ok, None),
            sequenced(tool_plain, None),
        ];

        let mut tags = Vec::new();
        walk_sequenced_messages(
            &messages,
            TranscriptWalkOptions {
                skip_synthetic: false,
                distinguish_compact_summary: true,
            },
            |item| match item {
                TranscriptItem::CompactSummary { index, .. } => {
                    tags.push(format!("compact:{index}"))
                },
                TranscriptItem::AssistantMessage { index, .. } => {
                    tags.push(format!("assistant:{index}"))
                },
                TranscriptItem::ToolCall { call_id, name, .. } => {
                    tags.push(format!("call:{call_id}:{name}"))
                },
                TranscriptItem::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => tags.push(format!("result:{tool_call_id}:{content}")),
                TranscriptItem::UnstructuredTool { index, .. } => {
                    tags.push(format!("unstructured:{index}"))
                },
                TranscriptItem::System { .. } | TranscriptItem::User { .. } => {},
            },
        );

        assert_eq!(
            tags,
            vec![
                "compact:0",
                "assistant:1",
                "call:c1:read",
                "call:c2:grep",
                "result:c1:ok",
                "unstructured:3",
            ]
        );
    }
}
