//! Compact 输入规划。
//!
//! 这里把原始 LLM 消息转换成适合摘要模型阅读的紧凑消息序列，并识别
//! 是否存在上一轮 compact summary。真正的“保留哪些尾部消息”在
//! `compaction` 主流程中完成。

use std::borrow::Borrow;

use astrcode_core::{
    llm::{LlmContent, LlmMessage, LlmRole},
    tool::read_image::ReadToolInlinePayload,
};

use super::{
    assemble::{
        collapse_compaction_whitespace, parse_compact_summary_message, sanitize_compact_summary,
    },
    is_compact_summary_message, is_synthetic_context_message,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompactPromptMode {
    /// 首次压缩，没有可合并的旧 summary。
    Fresh,
    /// 原始前缀已原样保留上一轮 `<compact_summary>`（cache-sharing 路径），指令提示就地合并。
    IncrementalInTranscript,
    /// 降级路径（已剥离旧 `<compact_summary>` 并归一化消息），把旧 summary 内嵌到尾部指令。
    Incremental { previous_summary: String },
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedCompactInput {
    /// 归一化后的历史消息，用作 compact request 的对话正文。
    pub messages: Vec<LlmMessage>,
    /// 决定使用 fresh 还是 incremental prompt。
    pub prompt_mode: CompactPromptMode,
}

fn is_compressible_message(message: &LlmMessage) -> bool {
    match message.role {
        LlmRole::System => false,
        LlmRole::User if is_synthetic_context_message(message) => false,
        LlmRole::User | LlmRole::Assistant | LlmRole::Tool => {
            message.content.iter().any(|content| match content {
                LlmContent::Text { text } => !text.trim_start().is_empty(),
                LlmContent::Image { .. }
                | LlmContent::Attachment { .. }
                | LlmContent::ToolCall { .. } => true,
                LlmContent::ToolResult { content, .. } => !content.trim_start().is_empty(),
                LlmContent::Thinking { .. }
                | LlmContent::RedactedThinking { .. }
                | LlmContent::ToolReference { .. } => false,
            })
        },
    }
}

/// 零分配返回前缀中首条可压缩可见消息的下标。
pub(crate) fn first_compressible_index<M: Borrow<LlmMessage>>(messages: &[M]) -> Option<usize> {
    messages
        .iter()
        .position(|message| is_compressible_message(message.borrow()))
}

/// 零分配判断前缀中是否已包含上一轮 `<compact_summary>`。
pub(crate) fn has_previous_summary<M: Borrow<LlmMessage>>(messages: &[M]) -> bool {
    messages.iter().rev().any(|message| {
        let message = message.borrow();
        is_compact_summary_message(message)
            && message
                .content
                .iter()
                .filter_map(LlmContent::as_text)
                .any(|text| parse_compact_summary_message(text).is_some())
    })
}

/// 准备摘要模型要读取的消息前缀。
///
/// Synthetic compact summary 不再作为普通用户消息重复压缩，而是转成
/// incremental prompt 的 previous summary。
pub(crate) fn prepare_compact_input<M: Borrow<LlmMessage>>(messages: &[M]) -> PreparedCompactInput {
    let prompt_mode = latest_previous_summary(messages)
        .map(|previous_summary| CompactPromptMode::Incremental { previous_summary })
        .unwrap_or(CompactPromptMode::Fresh);
    let messages = messages
        .iter()
        .filter_map(|message| normalize_compaction_message(message.borrow()))
        .collect::<Vec<_>>();
    PreparedCompactInput {
        messages,
        prompt_mode,
    }
}

/// 把多模态/工具内容降级成摘要模型可读的纯文本。
pub(crate) fn visible_message_text(message: &LlmMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            LlmContent::Text { text } => Some(text.clone()),
            LlmContent::Image { .. } => Some("[image]".to_string()),
            LlmContent::Attachment { filename, .. } => Some(match filename {
                Some(name) if !name.is_empty() => format!("[attachment: {name}]"),
                _ => "[attachment]".to_string(),
            }),
            LlmContent::ToolCall {
                name, arguments, ..
            } => Some(format!("requested tool {name} with {arguments}")),
            LlmContent::ToolResult { content, .. } => {
                Some(if ReadToolInlinePayload::is_inline_image_json(content) {
                    "[image]".to_string()
                } else {
                    content.clone()
                })
            },
            LlmContent::Thinking { .. }
            | LlmContent::RedactedThinking { .. }
            | LlmContent::ToolReference { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 找到最近一次 compact summary，用于 incremental compact。
fn latest_previous_summary<M: Borrow<LlmMessage>>(messages: &[M]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        let message = message.borrow();
        if !is_compact_summary_message(message) {
            return None;
        }
        message
            .content
            .iter()
            .filter_map(LlmContent::as_text)
            .find_map(|text| {
                parse_compact_summary_message(text)
                    .map(|envelope| sanitize_compact_summary(&envelope.summary))
            })
    })
}

/// 去掉 system/synthetic message，并把 provider 协议消息渲染成纯 transcript 文本。
fn normalize_compaction_message(message: &LlmMessage) -> Option<LlmMessage> {
    match message.role {
        LlmRole::System => None,
        LlmRole::User if is_synthetic_context_message(message) => None,
        LlmRole::User => {
            let text = collapse_compaction_whitespace(&visible_message_text(message));
            (!text.is_empty()).then(|| LlmMessage::user(text))
        },
        LlmRole::Assistant => {
            let text = collapse_compaction_whitespace(&visible_message_text(message));
            (!text.is_empty()).then(|| LlmMessage::assistant(text))
        },
        LlmRole::Tool => {
            let text = collapse_compaction_whitespace(&visible_message_text(message));
            (!text.is_empty())
                .then(|| LlmMessage::user(tool_result_transcript_text(message, &text)))
        },
    }
}

fn tool_result_transcript_text(message: &LlmMessage, text: &str) -> String {
    let tool_name = message.name.as_deref().unwrap_or("tool");
    let call_id = first_tool_call_id(message);
    let status = if first_tool_is_error(message) {
        "error"
    } else {
        "result"
    };
    match call_id {
        Some(call_id) => format!("tool {tool_name} {status} ({call_id}):\n{text}"),
        None => format!("tool {tool_name} {status}:\n{text}"),
    }
}

fn first_tool_call_id(message: &LlmMessage) -> Option<String> {
    message.content.iter().find_map(|content| match content {
        LlmContent::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
        _ => None,
    })
}

fn first_tool_is_error(message: &LlmMessage) -> bool {
    message
        .content
        .iter()
        .any(|content| matches!(content, LlmContent::ToolResult { is_error: true, .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_message_text_replaces_inline_image_tool_result_with_placeholder() {
        let payload = ReadToolInlinePayload::image("image/png", "aGVsbG8=".repeat(128))
            .to_content_string()
            .expect("serialize inline image");
        let tool_msg = LlmMessage::tool("read", "call-img", payload, false);
        assert_eq!(visible_message_text(&tool_msg), "[image]");

        let prepared = prepare_compact_input(&[tool_msg]);
        assert_eq!(prepared.messages.len(), 1);
        assert_eq!(
            visible_message_text(&prepared.messages[0]),
            "tool read result (call-img):\n[image]"
        );
    }

    #[test]
    fn ordinary_user_messages_stay_in_fresh_compact_mode() {
        let messages = vec![
            LlmMessage::user("please fix the bug in auth.rs"),
            LlmMessage::assistant("looking into auth.rs"),
            LlmMessage::user("also check session-level tests"),
        ];

        assert!(!has_previous_summary(&messages));
        let prepared = prepare_compact_input(&messages);
        assert_eq!(prepared.prompt_mode, CompactPromptMode::Fresh);
        assert_eq!(prepared.messages.len(), 3);
    }

    #[test]
    fn real_compact_summary_activates_incremental_compact_mode() {
        let prior = crate::compaction::assemble::compact_summary_message_text(
            "1. Primary Request and Intent:\n   earlier work",
            &crate::CompactSummaryRenderOptions::default(),
        );
        let messages = vec![
            LlmMessage::user(prior),
            LlmMessage::user("follow-up task"),
            LlmMessage::assistant("working on follow-up"),
        ];

        assert!(has_previous_summary(&messages));
        let prepared = prepare_compact_input(&messages);
        assert_eq!(
            prepared.prompt_mode,
            CompactPromptMode::Incremental {
                previous_summary: "1. Primary Request and Intent:\n   earlier work".to_owned(),
            }
        );
        assert_eq!(prepared.messages.len(), 2);
    }
}
