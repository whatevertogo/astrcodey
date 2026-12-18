//! Provider 请求的轻量 token 估算。
//!
//! 这里刻意使用稳定的字符启发式，而不是 provider 专用 tokenizer；调用方应优先采用
//! provider 返回的真实用量。

use astrcode_core::{
    llm::{LlmContent, LlmMessage},
    tool::{ToolDefinition, read_image::ReadToolInlinePayload},
    types::serialized_json_byte_len,
};

const MESSAGE_BASE_TOKENS: usize = 6;
const TOOL_CALL_BASE_TOKENS: usize = 12;
const BYTES_PER_TOKEN: usize = 4;
const MAX_IMAGE_ESTIMATED_TOKENS: usize = 2048;
const REQUEST_PADDING_NUMERATOR: usize = 4;
const REQUEST_PADDING_DENOMINATOR: usize = 3;

/// 估算 provider 请求的输入 token，并加入保守 padding。
pub fn estimate_request_tokens<M: std::borrow::Borrow<LlmMessage>>(messages: &[M]) -> usize {
    let raw_total = messages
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
pub(crate) fn estimate_provider_message_tokens<'a>(
    messages: impl IntoIterator<Item = &'a LlmMessage>,
) -> usize {
    apply_request_padding(estimate_raw_message_tokens(messages))
}

/// 估算 provider 请求中的工具定义 token。
pub fn estimate_tool_definition_tokens<T: std::borrow::Borrow<ToolDefinition>>(
    tools: &[T],
) -> usize {
    let raw_total = tools
        .iter()
        .map(|tool| {
            let tool = tool.borrow();
            TOOL_CALL_BASE_TOKENS
                + estimate_text_tokens(&tool.name)
                + estimate_text_tokens(&tool.description)
                + estimate_byte_tokens(serialized_json_byte_len(&tool.parameters)).max(1)
        })
        .sum();
    apply_request_padding(raw_total)
}

pub(crate) fn apply_request_padding(raw_total: usize) -> usize {
    raw_total
        .saturating_mul(REQUEST_PADDING_NUMERATOR)
        .div_ceil(REQUEST_PADDING_DENOMINATOR)
}

/// 估算单条消息的 token，包含固定消息开销。
pub(crate) fn estimate_message_tokens(message: &LlmMessage) -> usize {
    MESSAGE_BASE_TOKENS
        + message
            .content
            .iter()
            .map(estimate_content_tokens)
            .sum::<usize>()
}

/// 按四个字节约等于一个 token 的 O(1) 启发式估算文本（ASCII 与字符数等价，CJK 按 UTF-8
/// 字节更贴近 BPE 真实切分，且避免重复扫描整段历史文本）。
pub(crate) fn estimate_text_tokens(text: &str) -> usize {
    estimate_byte_tokens(text.len()).max(1)
}

/// 按四个字节约等于一个 token 估算字节数量；零个字节返回零。
fn estimate_byte_tokens(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// 将 token 预算换算为同一启发式下的最大 UTF-8 字节预算。
pub(crate) fn estimate_byte_budget(tokens: usize) -> usize {
    tokens.saturating_mul(BYTES_PER_TOKEN)
}

fn estimate_content_tokens(content: &LlmContent) -> usize {
    match content {
        LlmContent::Text { text } => estimate_text_tokens(text),
        LlmContent::Image { source, .. } => {
            // Base64 是 ASCII，字节长度等于字符数；视觉块 token 按上限封顶避免数 MB 图虚高。
            estimate_byte_tokens(source.estimated_base64_len()).clamp(1, MAX_IMAGE_ESTIMATED_TOKENS)
        },
        LlmContent::Attachment { blob, .. } => estimate_byte_tokens(blob.byte_len_usize()).max(1),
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
                    || estimate_byte_tokens(serialized_json_byte_len(arguments)).max(1),
                    estimate_text_tokens,
                )
        },
        LlmContent::ToolResult {
            tool_call_id,
            content,
            ..
        } => {
            let content_tokens =
                if let Some(base64_len) = ReadToolInlinePayload::estimated_base64_len(content) {
                    estimate_byte_tokens(base64_len).clamp(1, MAX_IMAGE_ESTIMATED_TOKENS)
                } else {
                    estimate_text_tokens(content)
                };
            estimate_text_tokens(tool_call_id) + content_tokens
        },
        LlmContent::Thinking {
            thinking,
            signature,
        } => estimate_text_tokens(thinking) + estimate_text_tokens(signature),
        LlmContent::RedactedThinking { data } => estimate_byte_tokens(data.len()).max(1),
        LlmContent::ToolReference { tool_name } => {
            TOOL_CALL_BASE_TOKENS + estimate_text_tokens(tool_name)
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
            LlmContent::image_base64("1234", "image/png", None),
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
        assert_eq!(estimate_byte_tokens(0), 0);
        assert_eq!(estimate_byte_budget(2), 8);
        assert_eq!(estimate_byte_budget(usize::MAX), usize::MAX);
        assert_eq!(estimate_message_tokens(&message), 26);
        assert_eq!(estimate_request_tokens(std::slice::from_ref(&message)), 35);

        let cjk_args = json!({"查询": "测试中文参数与转义\n\"引号\""});
        let raw_args = serde_json::to_string(&cjk_args).unwrap();
        let with_raw = LlmContent::ToolCall {
            provider_call_id: None,
            call_id: "c1".into(),
            name: "search".into(),
            arguments: cjk_args.clone(),
            raw_arguments: Some(raw_args),
        };
        let without_raw = LlmContent::ToolCall {
            provider_call_id: None,
            call_id: "c1".into(),
            name: "search".into(),
            arguments: cjk_args,
            raw_arguments: None,
        };
        assert_eq!(
            estimate_content_tokens(&with_raw),
            estimate_content_tokens(&without_raw)
        );

        let tools = vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }];
        assert!(estimate_tool_definition_tokens(&tools) > 0);
    }

    #[test]
    fn large_images_and_inline_image_tool_results_are_capped() {
        let large_base64 = "A".repeat(400_000);
        let mut user_img = LlmMessage::user("");
        user_img.content = vec![LlmContent::image_base64(
            large_base64.clone(),
            "image/png",
            None,
        )];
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

        let large_blob = astrcode_core::blob::SessionBlobRef {
            blob_id: format!("sha256-{}", "c".repeat(64)),
            byte_len: 300_000,
        };
        let mut blob_img = LlmMessage::user("");
        blob_img.content = vec![LlmContent::Image {
            source: astrcode_core::blob::InlineOrBlob::Blob(large_blob.clone()),
            media_type: "image/png".into(),
            filename: Some("big.png".into()),
        }];
        assert_eq!(
            estimate_message_tokens(&blob_img),
            MESSAGE_BASE_TOKENS + MAX_IMAGE_ESTIMATED_TOKENS
        );

        let mut blob_doc = LlmMessage::user("");
        blob_doc.content = vec![LlmContent::Attachment {
            blob: large_blob,
            media_type: "text/plain".into(),
            filename: Some("log.txt".into()),
        }];
        assert_eq!(
            estimate_message_tokens(&blob_doc),
            MESSAGE_BASE_TOKENS + estimate_byte_tokens(300_000)
        );
    }
}
