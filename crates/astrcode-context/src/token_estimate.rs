//! Provider 请求的轻量 token 估算。
//!
//! 这里刻意使用稳定的字符启发式，而不是 provider 专用 tokenizer；调用方应优先采用
//! provider 返回的真实用量。

use astrcode_core::{
    llm::{LlmContent, LlmMessage},
    tool::{ToolDefinition, read_image::ReadToolInlinePayload},
};

const MESSAGE_BASE_TOKENS: usize = 6;
const TOOL_CALL_BASE_TOKENS: usize = 12;
const CHARS_PER_TOKEN: usize = 4;
const MAX_IMAGE_ESTIMATED_TOKENS: usize = 2048;
const REQUEST_PADDING_NUMERATOR: usize = 4;
const REQUEST_PADDING_DENOMINATOR: usize = 3;

/// 估算 provider 请求的输入 token，并加入保守 padding。
pub fn estimate_request_tokens<M: std::borrow::Borrow<LlmMessage>>(
    messages: &[M],
    system_prompt: Option<&str>,
) -> usize {
    let system_tokens = system_prompt.map_or(0, estimate_text_tokens);
    let raw_total = system_tokens
        + messages
            .iter()
            .map(|message| estimate_message_tokens(message.borrow()))
            .sum::<usize>();
    apply_request_padding(raw_total)
}

pub(crate) fn estimate_raw_message_tokens<'a>(
    messages: impl IntoIterator<Item = &'a LlmMessage>,
) -> usize {
    messages.into_iter().map(estimate_message_tokens).sum()
}

/// 估算一组已经按 provider 线缆形状构造好的消息。
pub fn estimate_provider_message_tokens<'a>(
    messages: impl IntoIterator<Item = &'a LlmMessage>,
) -> usize {
    apply_request_padding(estimate_raw_message_tokens(messages))
}

/// 估算 provider 请求中的工具定义 token。
pub fn estimate_tool_definition_tokens(tools: &[ToolDefinition]) -> usize {
    let raw_total = tools
        .iter()
        .map(|tool| {
            TOOL_CALL_BASE_TOKENS
                + estimate_text_tokens(&tool.name)
                + estimate_text_tokens(&tool.description)
                + estimate_text_tokens(&tool.parameters.to_string())
        })
        .sum();
    apply_request_padding(raw_total)
}

/// 估算已经完成 provider 归一化的完整请求（消息 + 工具定义）。
pub fn estimate_provider_request_tokens(
    messages: &[LlmMessage],
    tools: &[ToolDefinition],
) -> usize {
    estimate_provider_message_tokens(messages)
        .saturating_add(estimate_tool_definition_tokens(tools))
}

pub(crate) fn apply_request_padding(raw_total: usize) -> usize {
    raw_total
        .saturating_mul(REQUEST_PADDING_NUMERATOR)
        .div_ceil(REQUEST_PADDING_DENOMINATOR)
}

/// 估算单条消息的 token，包含固定消息开销。
pub fn estimate_message_tokens(message: &LlmMessage) -> usize {
    MESSAGE_BASE_TOKENS
        + message
            .content
            .iter()
            .map(estimate_content_tokens)
            .sum::<usize>()
}

/// 按四个字符约等于一个 token 的稳定启发式估算文本。
pub fn estimate_text_tokens(text: &str) -> usize {
    estimate_char_tokens(text.chars().count()).max(1)
}

/// 按四个字符约等于一个 token 估算字符数量；零个字符返回零。
pub fn estimate_char_tokens(chars: usize) -> usize {
    chars.div_ceil(CHARS_PER_TOKEN)
}

/// 将 token 预算换算为同一启发式下的最大字符预算。
pub fn estimate_char_budget(tokens: usize) -> usize {
    tokens.saturating_mul(CHARS_PER_TOKEN)
}

fn estimate_content_tokens(content: &LlmContent) -> usize {
    match content {
        LlmContent::Text { text } => estimate_text_tokens(text),
        LlmContent::Image { base64, .. } => {
            // Base64 是 ASCII，字节长度等于字符数；视觉块 token 按上限封顶避免数 MB 图虚高。
            estimate_char_tokens(base64.len()).clamp(1, MAX_IMAGE_ESTIMATED_TOKENS)
        },
        LlmContent::ToolCall {
            call_id,
            name,
            arguments,
            raw_arguments,
            ..
        } => {
            TOOL_CALL_BASE_TOKENS
                + estimate_text_tokens(call_id)
                + estimate_text_tokens(name)
                + raw_arguments.as_deref().map_or_else(
                    || estimate_text_tokens(&arguments.to_string()),
                    estimate_text_tokens,
                )
        },
        LlmContent::ToolResult {
            tool_call_id,
            content,
            ..
        } => {
            let content_tokens = if ReadToolInlinePayload::is_inline_image_json(content) {
                estimate_char_tokens(content.len()).clamp(1, MAX_IMAGE_ESTIMATED_TOKENS)
            } else {
                estimate_text_tokens(content)
            };
            estimate_text_tokens(tool_call_id) + content_tokens
        },
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::ToolOrigin;
    use serde_json::json;

    use super::*;
    #[test]
    fn mixed_request_estimate_preserves_content_overhead_and_padding() {
        let mut message = LlmMessage::user("1234");
        message.content.extend([
            LlmContent::Image {
                base64: "1234".into(),
                media_type: "image/png".into(),
                filename: None,
            },
            LlmContent::ToolCall {
                provider_call_id: None,
                call_id: "1".into(),
                name: String::new(),
                arguments: json!({}),
                raw_arguments: None,
            },
            LlmContent::ToolResult {
                tool_call_id: String::new(),
                content: "12345".into(),
                is_error: false,
            },
        ]);

        assert_eq!(estimate_text_tokens(""), 1);
        assert_eq!(estimate_char_tokens(0), 0);
        assert_eq!(estimate_char_budget(2), 8);
        assert_eq!(estimate_char_budget(usize::MAX), usize::MAX);
        assert_eq!(estimate_message_tokens(&message), 26);
        assert_eq!(
            estimate_request_tokens(std::slice::from_ref(&message), Some("12345")),
            38
        );

        let tools = vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }];
        assert!(estimate_tool_definition_tokens(&tools) > 0);
        assert!(estimate_provider_request_tokens(std::slice::from_ref(&message), &tools) > 26);
    }

    #[test]
    fn large_images_and_inline_image_tool_results_are_capped() {
        let large_base64 = "A".repeat(400_000);
        let mut user_img = LlmMessage::user("");
        user_img.content = vec![LlmContent::Image {
            base64: large_base64.clone(),
            media_type: "image/png".into(),
            filename: None,
        }];
        assert_eq!(
            estimate_message_tokens(&user_img),
            MESSAGE_BASE_TOKENS + MAX_IMAGE_ESTIMATED_TOKENS
        );

        let inline_json = ReadToolInlinePayload::image("image/png", large_base64)
            .to_content_string()
            .expect("serialize inline image");
        let tool_img = LlmMessage::tool("read", "call-1", inline_json, false);
        assert_eq!(
            estimate_message_tokens(&tool_img),
            MESSAGE_BASE_TOKENS + estimate_text_tokens("call-1") + MAX_IMAGE_ESTIMATED_TOKENS
        );
    }
}
