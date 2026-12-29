//! 消息与工具的借用线缆序列化。
//!
//! 将 `astrcode_core` 的 [`LlmMessage`] / [`LlmContent`] / [`ToolDefinition`]
//! 直接以借用视图序列化为 OpenAI Chat Completions 和 Responses API 所需的 JSON，
//! 避免在送模前先构造整棵 `serde_json::Value` 树。

use std::{borrow::Cow, fmt, sync::Arc};

use astrcode_core::{
    event::CanonicalJson,
    llm::{LlmContent, LlmMessage, LlmRole, PromptCacheRetention, ProviderCallIdResolver},
    tool::{ToolDefinition, normalize_tool_arguments_json},
};
use serde::{Serialize, Serializer};

use super::OpenAiApiMode;
use crate::tool_result_wire::{
    DataUri, OpenAiChatToolResultContent, OpenAiResponsesToolResultOutput, UnhydratedBlobText,
    openai_chat_tool_result_content, openai_responses_tool_result_output,
};

// ─── 工具序列化 ────────────────────────────────────────────────────────

/// 工具 schema 参数借用视图：`Canonical` 仅用于 `prompt_cache_key` 稳定排序哈希。
enum ToolParameters<'a> {
    Raw(&'a serde_json::Value),
    Canonical(&'a serde_json::Value),
}

impl Serialize for ToolParameters<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(value) => value.serialize(serializer),
            Self::Canonical(value) => CanonicalJson(value).serialize(serializer),
        }
    }
}

/// 字段顺序严格按字典序排列，与 `serde_json::Value::sort_all_objects()` 一致，
/// 便于请求体序列化与 `prompt_cache_key` 流式哈希共用同一类型。
#[derive(Serialize)]
struct ChatToolFunction<'a> {
    description: &'a str,
    name: &'a str,
    parameters: ToolParameters<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

#[derive(Serialize)]
struct ChatTool<'a> {
    function: ChatToolFunction<'a>,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ResponsesTool<'a> {
    description: &'a str,
    name: &'a str,
    parameters: ToolParameters<'a>,
    strict: bool,
    #[serde(rename = "type")]
    kind: &'static str,
}

pub(crate) struct OpenAiToolsWire<'a> {
    pub(crate) api_mode: OpenAiApiMode,
    pub(crate) tools: &'a [ToolDefinition],
    pub(crate) supports_strict_tool_use: bool,
    pub(crate) canonical: bool,
}

impl<'a> Serialize for OpenAiToolsWire<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let parameters = |t: &'a ToolDefinition| {
            if self.canonical {
                ToolParameters::Canonical(&t.parameters)
            } else {
                ToolParameters::Raw(&t.parameters)
            }
        };
        match self.api_mode {
            OpenAiApiMode::ChatCompletions => {
                serializer.collect_seq(self.tools.iter().map(|t| ChatTool {
                    function: ChatToolFunction {
                        description: &t.description,
                        name: &t.name,
                        parameters: parameters(t),
                        strict: (self.supports_strict_tool_use && t.strict).then_some(true),
                    },
                    kind: "function",
                }))
            },
            OpenAiApiMode::Responses => {
                serializer.collect_seq(self.tools.iter().map(|t| ResponsesTool {
                    description: &t.description,
                    name: &t.name,
                    parameters: parameters(t),
                    strict: self.supports_strict_tool_use && t.strict,
                    kind: "function",
                }))
            },
        }
    }
}

// ─── 通用借用文本适配器 ────────────────────────────────────────────────

/// 流式序列化工具调用参数 JSON 字符串：已有 `raw_arguments` 时优先零拷贝借用合法原文，
/// 若参数被截断或有可修复语法错误则做保留原始 key 顺序的确定性闭合修复（保证 DeepSeek 等
/// 服务端按 JSON 解析回 DSML 时命中前缀 KV cache，并避免严格网关 400）；否则直接把
/// `serde_json::Value` 格式化进目标 JSON 字符串。
pub(crate) enum ToolCallArguments<'a> {
    Raw(Cow<'a, str>),
    Value(&'a serde_json::Value),
}

impl Serialize for ToolCallArguments<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(raw) => serializer.serialize_str(raw),
            Self::Value(value) => serializer.collect_str(value),
        }
    }
}

fn tool_call_arguments<'a>(
    arguments: &'a serde_json::Value,
    raw_arguments: Option<&'a str>,
) -> ToolCallArguments<'a> {
    match raw_arguments {
        Some(raw) => {
            ToolCallArguments::Raw(normalize_tool_arguments_json(raw).unwrap_or(Cow::Borrowed(raw)))
        },
        None => ToolCallArguments::Value(arguments),
    }
}

struct JoinedContentText<'a>(&'a [LlmContent]);

impl fmt::Display for JoinedContentText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for item in self.0 {
            if let LlmContent::Text { text } = item {
                f.write_str(text)?;
            }
        }
        Ok(())
    }
}

/// 将所有 `System` 消息的文本块以 `\n\n` 连接并流式写入 JSON 字符串，零中间 `String` 分配。
pub(crate) struct SystemInstructions<'a>(pub(crate) &'a [Arc<LlmMessage>]);

impl fmt::Display for SystemInstructions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for message in self.0 {
            if message.role != LlmRole::System {
                continue;
            }
            for item in &message.content {
                if let LlmContent::Text { text } = item {
                    if !first {
                        f.write_str("\n\n")?;
                    }
                    first = false;
                    f.write_str(text)?;
                }
            }
        }
        Ok(())
    }
}

impl Serialize for SystemInstructions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

// ─── Chat Completions 消息 ──────────────────────────────────────────────

#[derive(Serialize)]
struct ChatToolCallFunction<'a> {
    name: &'a str,
    arguments: ToolCallArguments<'a>,
}

#[derive(Serialize)]
pub(crate) struct ChatToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatToolCallFunction<'a>,
}

#[derive(Serialize)]
struct ChatImageUrl<'a> {
    url: DataUri<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum ChatContentPart<'a> {
    #[serde(rename = "text")]
    Text { text: &'a str },
    #[serde(rename = "text")]
    UnhydratedBlob { text: UnhydratedBlobText<'a> },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ChatImageUrl<'a> },
}

pub(crate) struct ChatContent<'a>(&'a [LlmContent]);

impl Serialize for ChatContent<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let has_non_text = self
            .0
            .iter()
            .any(|p| matches!(p, LlmContent::Image { .. } | LlmContent::Attachment { .. }));
        if !has_non_text {
            return serializer.collect_str(&JoinedContentText(self.0));
        }
        serializer.collect_seq(self.0.iter().filter_map(|p| match p {
            LlmContent::Text { text } => Some(ChatContentPart::Text { text }),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Inline(base64),
                media_type,
                ..
            } => Some(ChatContentPart::ImageUrl {
                image_url: ChatImageUrl {
                    url: DataUri { media_type, base64 },
                },
            }),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Blob(blob),
                ..
            }
            | LlmContent::Attachment { blob, .. } => Some(ChatContentPart::UnhydratedBlob {
                text: UnhydratedBlobText(&blob.blob_id),
            }),
            _ => None,
        }))
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ChatMessage<'a> {
    Tool {
        role: &'static str,
        tool_call_id: &'a str,
        content: OpenAiChatToolResultContent<'a>,
    },
    AssistantToolCalls {
        role: &'static str,
        content: ChatContent<'a>,
        tool_calls: Vec<ChatToolCall<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<&'a str>,
    },
    Standard {
        role: &'static str,
        content: ChatContent<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<&'a str>,
    },
}

pub(crate) fn chat_message_wire<'a>(
    message: &'a LlmMessage,
    call_ids: &mut ProviderCallIdResolver<'a>,
) -> ChatMessage<'a> {
    match message.role {
        LlmRole::Tool => {
            let Some(LlmContent::ToolResult {
                tool_call_id,
                content,
                ..
            }) = message.content.first()
            else {
                return ChatMessage::Tool {
                    role: "tool",
                    tool_call_id: "",
                    content: openai_chat_tool_result_content(""),
                };
            };
            let resolved_id = call_ids.resolve_tool_result(tool_call_id);
            ChatMessage::Tool {
                role: "tool",
                tool_call_id: resolved_id,
                content: openai_chat_tool_result_content(content),
            }
        },
        LlmRole::Assistant
            if message
                .content
                .iter()
                .any(|c| matches!(c, LlmContent::ToolCall { .. })) =>
        {
            let tool_calls: Vec<ChatToolCall<'a>> = message
                .content
                .iter()
                .filter_map(|content| match content {
                    LlmContent::ToolCall {
                        call_id,
                        provider_call_id,
                        name,
                        arguments,
                        raw_arguments,
                    } => {
                        let resolved_id =
                            call_ids.resolve_tool_call(call_id, provider_call_id.as_deref());
                        Some(ChatToolCall {
                            id: resolved_id,
                            kind: "function",
                            function: ChatToolCallFunction {
                                name,
                                arguments: tool_call_arguments(arguments, raw_arguments.as_deref()),
                            },
                        })
                    },
                    _ => None,
                })
                .collect();
            ChatMessage::AssistantToolCalls {
                role: "assistant",
                content: ChatContent(&message.content),
                tool_calls,
                reasoning_content: message.reasoning_content.as_deref(),
            }
        },
        role @ (LlmRole::System | LlmRole::User | LlmRole::Assistant) => ChatMessage::Standard {
            role: role.as_str(),
            content: ChatContent(&message.content),
            reasoning_content: if matches!(role, LlmRole::Assistant) {
                message.reasoning_content.as_deref()
            } else {
                None
            },
        },
    }
}

// ─── Responses 输入项 ──────────────────────────────────────────────────

#[derive(Serialize)]
#[serde(tag = "type")]
enum ResponsesMessagePart<'a> {
    #[serde(rename = "input_text")]
    InputText { text: &'a str },
    #[serde(rename = "output_text")]
    OutputText { text: &'a str },
    #[serde(rename = "input_text")]
    UnhydratedBlob { text: UnhydratedBlobText<'a> },
    #[serde(rename = "input_image")]
    InputImage { image_url: DataUri<'a> },
}

pub(crate) struct ResponsesMessageContent<'a> {
    content: &'a [LlmContent],
    input: bool,
}

impl Serialize for ResponsesMessageContent<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let input = self.input;
        serializer.collect_seq(self.content.iter().filter_map(move |p| match p {
            LlmContent::Text { text } => Some(if input {
                ResponsesMessagePart::InputText { text }
            } else {
                ResponsesMessagePart::OutputText { text }
            }),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Inline(base64),
                media_type,
                ..
            } if input => Some(ResponsesMessagePart::InputImage {
                image_url: DataUri { media_type, base64 },
            }),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Blob(blob),
                ..
            }
            | LlmContent::Attachment { blob, .. }
                if input =>
            {
                Some(ResponsesMessagePart::UnhydratedBlob {
                    text: UnhydratedBlobText(&blob.blob_id),
                })
            },
            _ => None,
        }))
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ResponsesInputItem<'a> {
    Message {
        role: &'static str,
        content: ResponsesMessageContent<'a>,
    },
    FunctionCall {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: &'a str,
        name: &'a str,
        arguments: ToolCallArguments<'a>,
    },
    FunctionCallOutput {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: &'a str,
        output: OpenAiResponsesToolResultOutput<'a>,
    },
}

pub(crate) fn push_responses_input_items<'a>(
    items: &mut Vec<ResponsesInputItem<'a>>,
    message: &'a LlmMessage,
    call_ids: &mut ProviderCallIdResolver<'a>,
) {
    match message.role {
        LlmRole::User => items.push(ResponsesInputItem::Message {
            role: "user",
            content: ResponsesMessageContent {
                content: &message.content,
                input: true,
            },
        }),
        LlmRole::Assistant => {
            if message
                .content
                .iter()
                .any(|part| matches!(part, LlmContent::Text { .. }))
            {
                items.push(ResponsesInputItem::Message {
                    role: "assistant",
                    content: ResponsesMessageContent {
                        content: &message.content,
                        input: false,
                    },
                });
            }
            for content in &message.content {
                if let LlmContent::ToolCall {
                    call_id,
                    provider_call_id,
                    name,
                    arguments,
                    raw_arguments,
                } = content
                {
                    let resolved_id =
                        call_ids.resolve_tool_call(call_id, provider_call_id.as_deref());
                    items.push(ResponsesInputItem::FunctionCall {
                        kind: "function_call",
                        call_id: resolved_id,
                        name,
                        arguments: tool_call_arguments(arguments, raw_arguments.as_deref()),
                    });
                }
            }
        },
        LlmRole::Tool => {
            for content in &message.content {
                if let LlmContent::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } = content
                {
                    let resolved_id = call_ids.resolve_tool_result(tool_call_id);
                    items.push(ResponsesInputItem::FunctionCallOutput {
                        kind: "function_call_output",
                        call_id: resolved_id,
                        output: openai_responses_tool_result_output(content),
                    });
                }
            }
        },
        LlmRole::System => {},
    }
}

// ─── Prompt cache 辅助 ─────────────────────────────────────────────────

pub(crate) fn prompt_cache_retention_wire_value(
    api_mode: OpenAiApiMode,
    retention: PromptCacheRetention,
) -> Option<&'static str> {
    match (api_mode, retention) {
        (_, PromptCacheRetention::TwentyFourHours) => Some("24h"),
        (OpenAiApiMode::ChatCompletions, PromptCacheRetention::InMemory) => Some("in_memory"),
        (OpenAiApiMode::Responses, PromptCacheRetention::InMemory) => Some("in-memory"),
        // `1h` 是 Anthropic 扩展缓存 TTL，OpenAI 线缆协议不接受该值。
        (_, PromptCacheRetention::OneHour) => None,
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        llm::{LlmContent, LlmMessage, LlmRole, ProviderCallIdResolver},
        tool::{ToolDefinition, ToolOrigin},
    };

    use super::{OpenAiApiMode, OpenAiToolsWire, chat_message_wire, push_responses_input_items};

    fn strict_tool(strict: bool) -> ToolDefinition {
        ToolDefinition {
            name: "lookup".into(),
            description: String::new(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            strict,
            origin: ToolOrigin::Bundled,
        }
    }

    #[test]
    fn serializes_strict_at_each_openai_wire_location() {
        let cases = [
            (
                OpenAiApiMode::ChatCompletions,
                true,
                true,
                "/0/function/strict",
                Some(true),
            ),
            (
                OpenAiApiMode::ChatCompletions,
                true,
                false,
                "/0/function/strict",
                None,
            ),
            (
                OpenAiApiMode::ChatCompletions,
                false,
                true,
                "/0/function/strict",
                None,
            ),
            (
                OpenAiApiMode::Responses,
                true,
                true,
                "/0/strict",
                Some(true),
            ),
            (
                OpenAiApiMode::Responses,
                true,
                false,
                "/0/strict",
                Some(false),
            ),
            (
                OpenAiApiMode::Responses,
                false,
                true,
                "/0/strict",
                Some(false),
            ),
        ];

        for (api_mode, tool_strict, supports_strict_tool_use, pointer, expected) in cases {
            let serialized = serde_json::to_value(OpenAiToolsWire {
                api_mode,
                tools: &[strict_tool(tool_strict)],
                supports_strict_tool_use,
                canonical: false,
            })
            .unwrap();
            assert_eq!(
                serialized
                    .pointer(pointer)
                    .and_then(serde_json::Value::as_bool),
                expected
            );
        }
    }

    #[test]
    fn chat_tool_call_message_preserves_content_and_reasoning_content() {
        let message = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![
                LlmContent::Text {
                    text: "checking".into(),
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    raw_arguments: None,
                },
            ],
            name: None,
            reasoning_content: Some("private reasoning".into()),
        };

        let value = serde_json::to_value(chat_message_wire(
            &message,
            &mut ProviderCallIdResolver::new(),
        ))
        .unwrap();

        assert_eq!(value["role"], "assistant");
        assert_eq!(value["content"], "checking");
        assert_eq!(value["reasoning_content"], "private reasoning");
        assert_eq!(value["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn openai_history_distinguishes_raw_and_valid_string_arguments() {
        let raw = r#"{"text">"news"}"#;
        let message = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_bad".into(),
                    name: "interact".into(),
                    arguments: serde_json::Value::String(raw.into()),
                    raw_arguments: Some(raw.into()),
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_string".into(),
                    name: "echo".into(),
                    arguments: serde_json::Value::String("hello".into()),
                    raw_arguments: None,
                },
            ],
            name: None,
            reasoning_content: None,
        };

        let chat = serde_json::to_value(chat_message_wire(
            &message,
            &mut ProviderCallIdResolver::new(),
        ))
        .unwrap();
        let mut responses_items = Vec::new();
        push_responses_input_items(
            &mut responses_items,
            &message,
            &mut ProviderCallIdResolver::new(),
        );
        let responses = serde_json::to_value(responses_items).unwrap();

        assert_eq!(chat["tool_calls"][0]["function"]["arguments"], raw);
        assert_eq!(responses[0]["arguments"], raw);
        assert_eq!(
            chat["tool_calls"][1]["function"]["arguments"],
            serde_json::json!(r#""hello""#)
        );
        assert_eq!(responses[1]["arguments"], serde_json::json!(r#""hello""#));
    }

    #[test]
    fn openai_history_repairs_truncated_arguments_preserving_key_order() {
        let valid_raw = r#"{"z_title": "Spec", "a_body": "ok"}"#;
        let truncated_raw = r#"{"z_title": "Spec", "a_body": "cut off"#;
        let expected_repaired = r#"{"z_title": "Spec", "a_body": "cut off"}"#;
        let message = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_valid".into(),
                    name: "write_doc".into(),
                    arguments: serde_json::json!({"a_body": "ok", "z_title": "Spec"}),
                    raw_arguments: Some(valid_raw.into()),
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_trunc".into(),
                    name: "write_doc".into(),
                    arguments: serde_json::json!({"a_body": "cut off", "z_title": "Spec"}),
                    raw_arguments: Some(truncated_raw.into()),
                },
            ],
            name: None,
            reasoning_content: None,
        };

        let chat = serde_json::to_value(chat_message_wire(
            &message,
            &mut ProviderCallIdResolver::new(),
        ))
        .unwrap();
        let mut responses_items = Vec::new();
        push_responses_input_items(
            &mut responses_items,
            &message,
            &mut ProviderCallIdResolver::new(),
        );
        let responses = serde_json::to_value(responses_items).unwrap();

        assert_eq!(chat["tool_calls"][0]["function"]["arguments"], valid_raw);
        assert_eq!(responses[0]["arguments"], valid_raw);
        assert_eq!(
            chat["tool_calls"][1]["function"]["arguments"],
            expected_repaired
        );
        assert_eq!(responses[1]["arguments"], expected_repaired);
    }
}
