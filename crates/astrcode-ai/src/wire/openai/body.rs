//! OpenAI-compatible wire request construction.
//!
//! This module is intentionally unaware of HTTP transport and stream parsing. Its job is to encode
//! AstrCode's internal messages/tools into the exact JSON contracts required by Chat Completions
//! and Responses.

use std::{io::Write as _, sync::Arc};

use astrcode_core::{
    event::Fnv1a64,
    llm::{
        LlmError, LlmMessage, LlmRole, PromptCacheRetention, ProviderCallIdResolver,
        thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping},
    },
    tool::ToolDefinition,
};
use bytes::Bytes;
use serde::Serialize;

use super::{
    OpenAiApiMode,
    serialization::{
        ChatMessage, ChatToolsWire, ResponsesInputItem, ResponsesToolsWire, SystemInstructions,
        chat_message_wire, prompt_cache_retention_wire_value, push_responses_input_items,
    },
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenAiRequestConfig<'a> {
    pub api_mode: OpenAiApiMode,
    pub model_id: &'a str,
    pub max_output_tokens: usize,
    pub supports_stream_usage: bool,
    pub supports_prompt_cache_key: bool,
    pub supports_strict_tool_use: bool,
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    pub thinking: &'a ThinkingConfig,
    pub thinking_capability: Option<&'a ThinkingCapability>,
}

pub(crate) fn endpoint_url(api_mode: OpenAiApiMode, base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match api_mode {
        OpenAiApiMode::ChatCompletions => {
            if base.ends_with("/chat/completions") {
                base.to_string()
            } else {
                format!("{base}/chat/completions")
            }
        },
        OpenAiApiMode::Responses => {
            if base.ends_with("/responses") {
                base.to_string()
            } else {
                format!("{base}/responses")
            }
        },
    }
}

pub(crate) fn input_tokens_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/responses/input_tokens") {
        base.to_string()
    } else if base.ends_with("/responses") {
        format!("{base}/input_tokens")
    } else {
        format!("{base}/responses/input_tokens")
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct OpenAiChatThinking {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct OpenAiResponsesReasoning<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
struct ChatRequestBody<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    max_tokens: usize,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ChatToolsWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<OpenAiChatThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'static str>,
}

#[derive(Serialize)]
struct ResponsesRequestBody<'a> {
    model: &'a str,
    instructions: SystemInstructions<'a>,
    input: Vec<ResponsesInputItem<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ResponsesToolsWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<OpenAiResponsesReasoning<'a>>,
}

fn serialize_wire_body<T: Serialize>(body: &T) -> Result<Bytes, LlmError> {
    serde_json::to_vec(body)
        .map(Bytes::from)
        .map_err(|error| LlmError::transport(format!("failed to serialize OpenAI body: {error}")))
}

pub(crate) fn build_request_body(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> Result<Bytes, LlmError> {
    match config.api_mode {
        OpenAiApiMode::ChatCompletions => build_chat_request_body(config, messages, tools),
        OpenAiApiMode::Responses => build_responses_request_body(config, messages, tools),
    }
}

pub(crate) fn build_input_token_count_body(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> Result<Bytes, LlmError> {
    let body = build_responses_wire_body(config, messages, tools, false);
    serialize_wire_body(&body)
}

fn build_chat_request_body(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> Result<Bytes, LlmError> {
    let mut call_ids = ProviderCallIdResolver::new();
    let wire_messages: Vec<ChatMessage<'_>> = messages
        .iter()
        .map(|m| chat_message_wire(m.as_ref(), &mut call_ids))
        .collect();
    let (thinking, reasoning_effort) = chat_thinking_fields(config);
    let (prompt_cache_key, prompt_cache_retention) = prompt_cache_fields(config, messages, tools);

    let body = ChatRequestBody {
        model: config.model_id,
        messages: wire_messages,
        max_tokens: config.max_output_tokens,
        stream: true,
        stream_options: config.supports_stream_usage.then_some(StreamOptions {
            include_usage: true,
        }),
        tools: (!tools.is_empty()).then_some(ChatToolsWire {
            tools,
            supports_strict_tool_use: config.supports_strict_tool_use,
            canonical: false,
        }),
        tool_choice: (!tools.is_empty()).then_some("auto"),
        thinking,
        reasoning_effort,
        prompt_cache_key,
        prompt_cache_retention,
    };
    serialize_wire_body(&body)
}

/// Apply OpenAI Chat Completions thinking fields based on capability mapping.
fn chat_thinking_fields<'a>(
    config: OpenAiRequestConfig<'a>,
) -> (Option<OpenAiChatThinking>, Option<&'a str>) {
    let Some(cap) = config.thinking_capability else {
        // Unknown/no capability: emit no thinking fields
        return (None, None);
    };
    if cap.wire_mapping != ThinkingWireMapping::OpenAiChat {
        return (None, None);
    }
    if config.thinking.enabled {
        // If effort set for an explicitly declared OpenAiChat capability,
        // also emit reasoning_effort using that exact allowed value.
        (
            Some(OpenAiChatThinking { kind: "enabled" }),
            config.thinking.effort.as_deref(),
        )
    } else {
        (Some(OpenAiChatThinking { kind: "disabled" }), None)
    }
}

/// 构建 Responses 请求体：正式流式请求（`streaming == true`）携带流式/缓存/推理字段，
/// `input_tokens` 计数路径仅保留 `model`/`instructions`/`input`/`tools`。
fn build_responses_wire_body<'a>(
    config: OpenAiRequestConfig<'a>,
    messages: &'a [Arc<LlmMessage>],
    tools: &'a [ToolDefinition],
    streaming: bool,
) -> ResponsesRequestBody<'a> {
    let mut call_ids = ProviderCallIdResolver::new();
    let mut input = Vec::with_capacity(messages.len());
    for message in messages {
        if !matches!(message.role, LlmRole::System) {
            push_responses_input_items(&mut input, message.as_ref(), &mut call_ids);
        }
    }
    let (prompt_cache_key, prompt_cache_retention) = if streaming {
        prompt_cache_fields(config, messages, tools)
    } else {
        (None, None)
    };
    let reasoning = if streaming {
        responses_thinking_field(config)
    } else {
        None
    };

    ResponsesRequestBody {
        model: config.model_id,
        instructions: SystemInstructions(messages),
        input,
        max_output_tokens: streaming.then_some(config.max_output_tokens),
        stream: streaming.then_some(true),
        parallel_tool_calls: (streaming && !tools.is_empty()).then_some(true),
        tools: (!tools.is_empty()).then_some(ResponsesToolsWire {
            tools,
            supports_strict_tool_use: config.supports_strict_tool_use,
            canonical: false,
        }),
        prompt_cache_key,
        prompt_cache_retention,
        reasoning,
    }
}

fn build_responses_request_body(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> Result<Bytes, LlmError> {
    let body = build_responses_wire_body(config, messages, tools, true);
    serialize_wire_body(&body)
}

/// Apply OpenAI Responses thinking fields.
/// Emits reasoning.effort only when capability is OpenAiResponses, thinking enabled, and effort
/// set.
fn responses_thinking_field<'a>(
    config: OpenAiRequestConfig<'a>,
) -> Option<OpenAiResponsesReasoning<'a>> {
    let cap = config.thinking_capability?;
    if cap.wire_mapping != ThinkingWireMapping::OpenAiResponses || !config.thinking.enabled {
        return None;
    }
    config
        .thinking
        .effort
        .as_deref()
        .map(|effort| OpenAiResponsesReasoning { effort })
}

fn prompt_cache_fields(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> (Option<String>, Option<&'static str>) {
    if !config.supports_prompt_cache_key {
        return (None, None);
    }

    let key = prompt_cache_key(config, messages, tools);
    let retention = config
        .prompt_cache_retention
        .and_then(|retention| prompt_cache_retention_wire_value(config.api_mode, retention));
    (Some(key), retention)
}

/// 派生 OpenAI prompt cache key：流式哈希 (model, system 文本, 按键排序的 tools 线缆 JSON)。
///
/// 直接向 [`Fnv1a64`] 写入规范化字节流，不克隆 `serde_json::Value` 树，不分配工具 JSON 字符串。
fn prompt_cache_key(
    config: OpenAiRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> String {
    let mut hasher = Fnv1a64::new();
    hasher.update_str(config.model_id);
    hasher.finish_segment();

    let _ = write!(hasher, "{}", SystemInstructions(messages));
    hasher.finish_segment();

    if tools.is_empty() {
        hasher.update_str("[]");
    } else {
        match config.api_mode {
            OpenAiApiMode::ChatCompletions => {
                let canonical = ChatToolsWire {
                    tools,
                    supports_strict_tool_use: config.supports_strict_tool_use,
                    canonical: true,
                };
                let _ = serde_json::to_writer(&mut hasher, &canonical);
            },
            OpenAiApiMode::Responses => {
                let canonical = ResponsesToolsWire {
                    tools,
                    supports_strict_tool_use: config.supports_strict_tool_use,
                    canonical: true,
                };
                let _ = serde_json::to_writer(&mut hasher, &canonical);
            },
        }
    }
    hasher.finish_segment();

    format!("astrcode-{}", hasher.finish_hex())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_json(bytes: Bytes) -> serde_json::Value {
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn resolves_responses_input_tokens_endpoint_from_base_url() {
        assert_eq!(
            input_tokens_endpoint("https://api.test/v1"),
            "https://api.test/v1/responses/input_tokens"
        );
        assert_eq!(
            input_tokens_endpoint("https://api.test/v1/responses"),
            "https://api.test/v1/responses/input_tokens"
        );
    }

    #[test]
    fn resolves_chat_and_responses_endpoint_from_base_url() {
        assert_eq!(
            endpoint_url(OpenAiApiMode::ChatCompletions, "https://api.test/v1"),
            "https://api.test/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url(OpenAiApiMode::Responses, "https://api.test/v1"),
            "https://api.test/v1/responses"
        );
    }

    // ─── Thinking wire mapping tests ─────────────────────────────────

    fn openai_thinking_config<'a>(
        api_mode: OpenAiApiMode,
        model_id: &'a str,
        thinking: &'a astrcode_core::llm::thinking::ThinkingConfig,
        thinking_capability: Option<&'a astrcode_core::llm::thinking::ThinkingCapability>,
    ) -> OpenAiRequestConfig<'a> {
        OpenAiRequestConfig {
            api_mode,
            model_id,
            max_output_tokens: 1024,
            supports_stream_usage: false,
            supports_prompt_cache_key: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking,
            thinking_capability,
        }
    }

    #[test]
    fn responses_thinking_wire_mapping() {
        use astrcode_core::llm::thinking::{
            ThinkingCapability, ThinkingConfig, ThinkingWireMapping,
        };
        let cap = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::OpenAiResponses,
            allowed_effort: Some(vec!["high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: false,
        };
        let enabled_effort = ThinkingConfig {
            enabled: true,
            effort: Some("high".into()),
            budget_tokens: None,
        };
        let disabled = ThinkingConfig::default();
        let enabled_no_effort = ThinkingConfig {
            enabled: true,
            effort: None,
            budget_tokens: None,
        };

        let body = decode_json(
            build_responses_request_body(
                openai_thinking_config(
                    OpenAiApiMode::Responses,
                    "o3-mini",
                    &enabled_effort,
                    Some(&cap),
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(body["reasoning"]["effort"], "high");

        for (label, thinking, cap_ref) in [
            ("no capability", &enabled_effort, None),
            ("disabled", &disabled, Some(&cap)),
            ("no effort", &enabled_no_effort, Some(&cap)),
        ] {
            let body = decode_json(
                build_responses_request_body(
                    openai_thinking_config(OpenAiApiMode::Responses, "o3-mini", thinking, cap_ref),
                    &[],
                    &[],
                )
                .unwrap(),
            );
            assert!(
                body.get("reasoning").is_none(),
                "reasoning should be omitted for {label}"
            );
        }
    }

    #[test]
    fn chat_thinking_wire_mapping() {
        use astrcode_core::llm::thinking::{
            ThinkingCapability, ThinkingConfig, ThinkingWireMapping,
        };
        let toggle_cap = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::OpenAiChat,
            allowed_effort: Some(vec![]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };
        let effort_cap = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::OpenAiChat,
            allowed_effort: Some(vec!["low".into(), "medium".into(), "high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };

        let enabled = ThinkingConfig {
            enabled: true,
            effort: None,
            budget_tokens: None,
        };
        let body = decode_json(
            build_chat_request_body(
                openai_thinking_config(
                    OpenAiApiMode::ChatCompletions,
                    "deepseek-chat",
                    &enabled,
                    Some(&toggle_cap),
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body.get("reasoning_effort").is_none());

        let disabled = ThinkingConfig::default();
        let disabled_body = decode_json(
            build_chat_request_body(
                openai_thinking_config(
                    OpenAiApiMode::ChatCompletions,
                    "deepseek-chat",
                    &disabled,
                    Some(&toggle_cap),
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(disabled_body["thinking"]["type"], "disabled");

        let with_effort = ThinkingConfig {
            enabled: true,
            effort: Some("low".into()),
            budget_tokens: None,
        };
        let generic_body = decode_json(
            build_chat_request_body(
                openai_thinking_config(
                    OpenAiApiMode::ChatCompletions,
                    "generic-model",
                    &with_effort,
                    None,
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert!(generic_body.get("thinking").is_none());
        assert!(generic_body.get("reasoning_effort").is_none());

        let effort_body = decode_json(
            build_chat_request_body(
                openai_thinking_config(
                    OpenAiApiMode::ChatCompletions,
                    "deepseek-chat",
                    &with_effort,
                    Some(&effort_cap),
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(effort_body["thinking"]["type"], "enabled");
        assert_eq!(effort_body["reasoning_effort"], "low");
    }

    #[test]
    fn prompt_cache_key_pinned_for_chat_and_responses() {
        use astrcode_core::{
            llm::{LlmMessage, thinking::ThinkingConfig},
            tool::{ToolDefinition, ToolOrigin},
        };
        let thinking = ThinkingConfig {
            enabled: false,
            effort: None,
            budget_tokens: None,
        };
        let sample_tool = || ToolDefinition {
            name: "read".into(),
            description: "read a file".into(),
            parameters: serde_json::json!({"type":"object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        };
        let messages = [
            Arc::new(LlmMessage::system("sys")),
            Arc::new(LlmMessage::user("hi")),
        ];

        let responses_body = decode_json(
            build_responses_request_body(
                OpenAiRequestConfig {
                    api_mode: OpenAiApiMode::Responses,
                    model_id: "pin-model",
                    max_output_tokens: 1024,
                    supports_stream_usage: false,
                    supports_prompt_cache_key: true,
                    supports_strict_tool_use: false,
                    prompt_cache_retention: None,
                    thinking: &thinking,
                    thinking_capability: None,
                },
                &messages,
                &[sample_tool()],
            )
            .unwrap(),
        );
        let chat_body = decode_json(
            build_chat_request_body(
                OpenAiRequestConfig {
                    api_mode: OpenAiApiMode::ChatCompletions,
                    model_id: "pin-model",
                    max_output_tokens: 1024,
                    supports_stream_usage: false,
                    supports_prompt_cache_key: true,
                    supports_strict_tool_use: false,
                    prompt_cache_retention: None,
                    thinking: &thinking,
                    thinking_capability: None,
                },
                &messages,
                &[sample_tool()],
            )
            .unwrap(),
        );
        // 缓存键是与上游网关的事实线缆契约，逐位钉死：重构（复用 body["tools"]、
        // system_text 只算一次）后必须保持不变。
        assert_eq!(
            responses_body["prompt_cache_key"],
            "astrcode-9c44520b23fa5dcf"
        );
        assert_eq!(chat_body["prompt_cache_key"], "astrcode-08191e4b2a01666b");
    }

    #[test]
    fn remaps_provider_call_ids_across_chat_responses_and_count_bodies() {
        use astrcode_core::llm::{LlmContent, thinking::ThinkingConfig};

        let messages = [
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    call_id: "r0".into(),
                    provider_call_id: Some("w0".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "r0", "first", false)),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    call_id: "r0".into(),
                    provider_call_id: Some("r0".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "b.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "r0", "second", false)),
        ];
        let thinking = ThinkingConfig::default();
        let base_config = OpenAiRequestConfig {
            api_mode: OpenAiApiMode::ChatCompletions,
            model_id: "gpt-test",
            max_output_tokens: 1024,
            supports_stream_usage: false,
            supports_prompt_cache_key: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking: &thinking,
            thinking_capability: None,
        };

        let chat_body = decode_json(build_chat_request_body(base_config, &messages, &[]).unwrap());
        assert_eq!(chat_body["messages"][0]["tool_calls"][0]["id"], "w0");
        assert_eq!(chat_body["messages"][1]["tool_call_id"], "w0");
        assert_eq!(chat_body["messages"][2]["tool_calls"][0]["id"], "r0");
        assert_eq!(chat_body["messages"][3]["tool_call_id"], "r0");

        let responses_config = OpenAiRequestConfig {
            api_mode: OpenAiApiMode::Responses,
            ..base_config
        };
        let responses_body =
            decode_json(build_responses_request_body(responses_config, &messages, &[]).unwrap());
        let count_body =
            decode_json(build_input_token_count_body(responses_config, &messages, &[]).unwrap());
        for body in [&responses_body, &count_body] {
            assert_eq!(body["input"][0]["call_id"], "w0");
            assert_eq!(body["input"][1]["call_id"], "w0");
            assert_eq!(body["input"][2]["call_id"], "r0");
            assert_eq!(body["input"][3]["call_id"], "r0");
        }
    }

    #[test]
    fn openai_omits_anthropic_only_one_hour_prompt_cache_retention() {
        use astrcode_core::llm::{PromptCacheRetention, thinking::ThinkingConfig};

        let thinking = ThinkingConfig::default();
        for (api_mode, retention, expected) in [
            (
                OpenAiApiMode::ChatCompletions,
                PromptCacheRetention::OneHour,
                None,
            ),
            (
                OpenAiApiMode::Responses,
                PromptCacheRetention::OneHour,
                None,
            ),
            (
                OpenAiApiMode::Responses,
                PromptCacheRetention::TwentyFourHours,
                Some("24h"),
            ),
        ] {
            let config = OpenAiRequestConfig {
                api_mode,
                model_id: "gpt-4.1",
                max_output_tokens: 1024,
                supports_stream_usage: false,
                supports_prompt_cache_key: true,
                supports_strict_tool_use: false,
                prompt_cache_retention: Some(retention),
                thinking: &thinking,
                thinking_capability: None,
            };
            let body = decode_json(
                match api_mode {
                    OpenAiApiMode::ChatCompletions => build_chat_request_body(config, &[], &[]),
                    OpenAiApiMode::Responses => build_responses_request_body(config, &[], &[]),
                }
                .unwrap(),
            );
            assert_eq!(
                body.get("prompt_cache_retention").and_then(|v| v.as_str()),
                expected
            );
        }
    }
}
