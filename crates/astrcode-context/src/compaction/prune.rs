//! Zero-LLM deterministic micro-compact for stale oversized tool results.
//!
//! Operates strictly on the outbound provider projection without mutating the durable
//! JSONL event log. Callers anchor the pruning boundary to a per-session sticky watermark
//! so the pruned prefix remains byte-for-byte stable across subsequent turns for KV cache reuse.

use std::sync::Arc;

use astrcode_core::{
    llm::{LlmContent, LlmMessage, LlmRole},
    tool::read_image::ReadToolInlinePayload,
};

use super::split_compact_start;

/// Trigger micro-compact once estimated input tokens reach this share of the compact threshold.
pub const MICRO_COMPACT_TRIGGER_RATIO: f64 = 0.65;
/// Minimum character savings required before advancing the session micro-compact watermark.
pub const MICRO_COMPACT_MIN_SAVINGS_CHARS: usize = 2_048;

const DEFAULT_MAX_TOOL_RESULT_CHARS: usize = 8_192;
const DEFAULT_HEAD_CHARS: usize = 4_096;
const DEFAULT_TAIL_CHARS: usize = 1_024;
const PRUNE_MARKER_PREFIX: &str = "[... ";
const PRUNE_MARKER_SUFFIX: &str =
    " chars omitted from earlier tool output; re-read source if needed ...]";

/// Configuration for deterministic head/tail pruning of older tool results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolResultPrunePolicy {
    pub max_tool_result_chars: usize,
    pub head_chars: usize,
    pub tail_chars: usize,
    pub min_savings_chars: usize,
}

impl Default for ToolResultPrunePolicy {
    fn default() -> Self {
        Self {
            max_tool_result_chars: DEFAULT_MAX_TOOL_RESULT_CHARS,
            head_chars: DEFAULT_HEAD_CHARS,
            tail_chars: DEFAULT_TAIL_CHARS,
            min_savings_chars: MICRO_COMPACT_MIN_SAVINGS_CHARS,
        }
    }
}

/// Result of applying micro-compact pruning to a provider message sequence.
#[derive(Debug, Clone)]
pub struct ToolResultPruneReport {
    pub messages: Vec<Arc<LlmMessage>>,
    pub pruned_count: usize,
    pub chars_saved: usize,
}

/// Computes the safe exclusive cutoff index up to which stale tool results may be pruned.
///
/// Shares the exact turn/step safety boundary with full compaction so the recent working window
/// is never disturbed.
pub fn micro_compact_cutoff(
    messages: &[Arc<LlmMessage>],
    keep_recent_turns: Option<usize>,
) -> Option<usize> {
    split_compact_start(messages, keep_recent_turns)
}

/// Prunes oversized non-error tool results strictly before `cutoff`.
///
/// Untouched messages keep their original `Arc<LlmMessage>` pointer without cloning.
pub fn prune_tool_results_before(
    messages: &[Arc<LlmMessage>],
    cutoff: usize,
    policy: &ToolResultPrunePolicy,
) -> ToolResultPruneReport {
    let limit = cutoff.min(messages.len());
    if limit == 0 {
        return ToolResultPruneReport {
            messages: messages.to_vec(),
            pruned_count: 0,
            chars_saved: 0,
        };
    }

    let mut out = Vec::with_capacity(messages.len());
    let mut pruned_count = 0usize;
    let mut chars_saved = 0usize;

    for (index, message) in messages.iter().enumerate() {
        if index >= limit || message.role != LlmRole::Tool {
            out.push(Arc::clone(message));
            continue;
        }
        match prune_tool_message(message, policy) {
            Some((rewritten, blocks_pruned, saved)) => {
                out.push(Arc::new(rewritten));
                pruned_count += blocks_pruned;
                chars_saved += saved;
            },
            None => out.push(Arc::clone(message)),
        }
    }

    ToolResultPruneReport {
        messages: out,
        pruned_count,
        chars_saved,
    }
}

fn prune_tool_message(
    message: &LlmMessage,
    policy: &ToolResultPrunePolicy,
) -> Option<(LlmMessage, usize, usize)> {
    let mut new_content: Option<Vec<LlmContent>> = None;
    let mut pruned_blocks = 0usize;
    let mut total_saved = 0usize;

    for (index, block) in message.content.iter().enumerate() {
        let pruned_block = match block {
            LlmContent::ToolResult {
                tool_call_id,
                content,
                is_error: false,
            } if content.len() > policy.max_tool_result_chars
                && !should_skip_tool_result(content) =>
            {
                prune_text_head_tail(content, policy).map(|(pruned, saved)| {
                    pruned_blocks += 1;
                    total_saved += saved;
                    LlmContent::ToolResult {
                        tool_call_id: tool_call_id.clone(),
                        content: pruned,
                        is_error: false,
                    }
                })
            },
            _ => None,
        };

        match (&mut new_content, pruned_block) {
            (None, None) => {},
            (None, Some(replacement)) => {
                let mut content = Vec::with_capacity(message.content.len());
                content.extend(message.content[..index].iter().cloned());
                content.push(replacement);
                new_content = Some(content);
            },
            (Some(content), Some(replacement)) => content.push(replacement),
            (Some(content), None) => content.push(block.clone()),
        }
    }

    new_content.map(|content| {
        (
            LlmMessage {
                role: message.role,
                content,
                name: message.name.clone(),
                reasoning_content: message.reasoning_content.clone(),
            },
            pruned_blocks,
            total_saved,
        )
    })
}

fn should_skip_tool_result(content: &str) -> bool {
    content.contains(PRUNE_MARKER_SUFFIX) || ReadToolInlinePayload::is_inline_image_json(content)
}

fn prune_text_head_tail(text: &str, policy: &ToolResultPrunePolicy) -> Option<(String, usize)> {
    if text.len() <= policy.max_tool_result_chars {
        return None;
    }
    let total_chars = text.chars().count();
    if total_chars <= policy.max_tool_result_chars {
        return None;
    }
    let keep_chars = policy.head_chars.saturating_add(policy.tail_chars);
    if total_chars <= keep_chars {
        return None;
    }
    let omitted = total_chars - keep_chars;
    let marker = format!("\n\n{PRUNE_MARKER_PREFIX}{omitted}{PRUNE_MARKER_SUFFIX}\n\n");
    let marker_chars = marker.chars().count();
    if omitted <= marker_chars {
        return None;
    }
    let saved = omitted - marker_chars;
    let head_end = nth_char_byte_offset(text, policy.head_chars);
    let tail_start = if policy.tail_chars == 0 {
        text.len()
    } else {
        text.char_indices()
            .rev()
            .nth(policy.tail_chars - 1)
            .map_or(0, |(byte_idx, _)| byte_idx)
    };
    if head_end >= tail_start {
        return None;
    }
    let mut pruned = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    pruned.push_str(&text[..head_end]);
    pruned.push_str(&marker);
    pruned.push_str(&text[tail_start..]);
    Some((pruned, saved))
}

fn nth_char_byte_offset(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_call_msg(call_id: &str) -> Arc<LlmMessage> {
        Arc::new(LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: call_id.into(),
                name: "read".into(),
                arguments: serde_json::json!({ "path": "big.rs" }),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        })
    }

    #[test]
    fn prunes_only_stale_oversized_non_error_tool_results_and_preserves_arc_sharing() {
        let big_old = format!("{}{}", "汉".repeat(5_000), "字".repeat(5_000));
        let big_recent = "r".repeat(12_000);
        let big_error = "e".repeat(12_000);

        let messages = vec![
            Arc::new(LlmMessage::user("turn 1")),
            tool_call_msg("c1"),
            Arc::new(LlmMessage::tool("read", "c1", &big_old, false)),
            tool_call_msg("c2"),
            Arc::new(LlmMessage::tool("shell", "c2", &big_error, true)),
            Arc::new(LlmMessage::assistant("done turn 1")),
            Arc::new(LlmMessage::user("turn 2")),
            tool_call_msg("c3"),
            Arc::new(LlmMessage::tool("read", "c3", &big_recent, false)),
            Arc::new(LlmMessage::assistant("done turn 2")),
        ];

        let cutoff = micro_compact_cutoff(&messages, Some(1)).expect("cutoff before turn 2");
        assert_eq!(cutoff, 6);

        let report =
            prune_tool_results_before(&messages, cutoff, &ToolResultPrunePolicy::default());
        assert_eq!(report.pruned_count, 1);
        assert!(report.chars_saved > 4_000);
        // Untouched messages keep Arc pointer identity.
        assert!(Arc::ptr_eq(&report.messages[0], &messages[0]));
        assert!(
            Arc::ptr_eq(&report.messages[4], &messages[4]),
            "error tool result must not be pruned"
        );
        assert!(
            Arc::ptr_eq(&report.messages[8], &messages[8]),
            "recent tool result must not be pruned"
        );

        let LlmContent::ToolResult { content, .. } = &report.messages[2].content[0] else {
            panic!("expected tool result");
        };
        assert!(content.starts_with(&"汉".repeat(100)));
        assert!(content.ends_with(&"字".repeat(100)));
        assert!(content.contains("chars omitted from earlier tool output"));

        // Second pass is strictly idempotent.
        let second =
            prune_tool_results_before(&report.messages, cutoff, &ToolResultPrunePolicy::default());
        assert_eq!(second.pruned_count, 0);
        assert_eq!(second.chars_saved, 0);
        assert!(Arc::ptr_eq(&second.messages[2], &report.messages[2]));
    }
}
