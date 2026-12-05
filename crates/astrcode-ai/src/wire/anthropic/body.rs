//! Anthropic Messages JSON request contract: endpoint resolution, message/tool conversion,
//! cache breakpoints, and count-token body shape. SSE event handling lives in [`super::parser`]
//! and byte-stream transport in [`super::transport`].

use std::sync::Arc;

use astrcode_core::{
    llm::{
        LlmCachePolicy, LlmContent, LlmMessage, LlmRole, PromptCacheRetention,
        ProviderCallIdResolver,
        thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping},
    },
    tool::ToolDefinition,
};

use crate::{common::ends_with_version_segment, tool_result_wire::anthropic_tool_result_content};

/// Anthropic Messages API 版本请求头。流式与 count_tokens 两条路径都需要。
pub(crate) const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// Anthropic Messages API 单次请求允许的最大 `cache_control` 断点数。
const ANTHROPIC_MAX_CACHE_BREAKPOINTS: usize = 4;

#[derive(Debug, Clone, Copy)]
pub(crate) struct AnthropicRequestConfig<'a> {
    pub model_id: &'a str,
    pub max_output_tokens: usize,
    pub supports_strict_tool_use: bool,
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    pub cache_policy: LlmCachePolicy,
    pub thinking: &'a ThinkingConfig,
    pub thinking_capability: Option<&'a ThinkingCapability>,
}

pub(crate) fn endpoint_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/messages") {
        base.to_string()
    } else if ends_with_version_segment(base) {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

pub(crate) fn count_tokens_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/messages/count_tokens") {
        return base.to_string();
    }
    let endpoint = endpoint_url(base_url);
    format!("{endpoint}/count_tokens")
}

pub(crate) fn build_request_body(
    config: AnthropicRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
    stream: bool,
) -> Result<serde_json::Value, astrcode_core::llm::LlmError> {
    let mut request_body = build_request_without_thinking(config, messages, tools);
    request_body["max_tokens"] = serde_json::json!(config.max_output_tokens);
    if stream {
        request_body["stream"] = serde_json::json!(true);
    }
    apply_anthropic_thinking(config, &mut request_body)?;
    Ok(request_body)
}

/// Apply Anthropic thinking fields based on capability mapping.
fn apply_anthropic_thinking(
    config: AnthropicRequestConfig<'_>,
    body: &mut serde_json::Value,
) -> Result<(), astrcode_core::llm::LlmError> {
    let Some(cap) = config.thinking_capability else {
        return Ok(());
    };
    match cap.wire_mapping {
        ThinkingWireMapping::AnthropicAdaptive => {
            if config.thinking.enabled
                && let Some(ref effort) = config.thinking.effort
            {
                body["thinking"] = serde_json::json!({"type": "adaptive"});
                body["output_config"] = serde_json::json!({
                    "effort": effort
                });
            }
            // Disabled → omit thinking field entirely
        },
        ThinkingWireMapping::AnthropicBudget if config.thinking.enabled => {
            let budget = config.thinking.budget_tokens.ok_or_else(|| {
                astrcode_core::llm::LlmError::Unsupported {
                    message: "budget_tokens is required when AnthropicBudget thinking is enabled"
                        .into(),
                }
            })?;
            if budget as usize >= config.max_output_tokens {
                return Err(astrcode_core::llm::LlmError::Unsupported {
                    message: format!(
                        "budget_tokens ({}) must be less than max_output_tokens ({})",
                        budget, config.max_output_tokens
                    ),
                });
            }
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget
            });
        },
        _ => {
            // Not an Anthropic mapping → no change
        },
    }
    Ok(())
}

pub(crate) fn build_count_tokens_body(
    config: AnthropicRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> serde_json::Value {
    build_request_without_thinking(config, messages, tools)
}

/// Build request body without any thinking fields (used for count-tokens).
fn build_request_without_thinking(
    config: AnthropicRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
) -> serde_json::Value {
    let mut converted = convert_messages(messages, config.cache_policy);
    let mut converted_tools =
        (!tools.is_empty()).then(|| convert_tools(tools, config.supports_strict_tool_use));
    let cache_control = cache_control_value(config.prompt_cache_retention);
    apply_cache_breakpoints(
        converted_tools.as_mut(),
        &mut converted.system_blocks,
        &mut converted.api_messages,
        converted.durable_anchor,
        &cache_control,
    );

    let mut request_body = serde_json::json!({
        "model": config.model_id,
        "messages": converted.api_messages,
    });
    if !converted.system_blocks.is_empty() {
        request_body["system"] = serde_json::Value::Array(converted.system_blocks);
    }
    if let Some(tools) = converted_tools {
        request_body["tools"] = serde_json::Value::Array(tools);
    }
    request_body
}

struct ConvertedMessages {
    system_blocks: Vec<serde_json::Value>,
    api_messages: Vec<serde_json::Value>,
    /// 最后一个稳定对话内容块在 `api_messages` 中的 `(message_index, block_index)`。
    durable_anchor: Option<(usize, usize)>,
}

fn convert_messages(
    messages: &[Arc<LlmMessage>],
    cache_policy: LlmCachePolicy,
) -> ConvertedMessages {
    let durable_limit = match cache_policy {
        LlmCachePolicy::FullConversation => messages.len(),
        LlmCachePolicy::ConversationPrefix { durable_prefix_len } => {
            durable_prefix_len.min(messages.len())
        },
    };
    let mut system_blocks: Vec<serde_json::Value> = Vec::new();
    let mut api_messages: Vec<serde_json::Value> = Vec::new();
    let mut call_ids = ProviderCallIdResolver::new();
    let mut durable_anchor = None;

    for (index, msg) in messages.iter().enumerate() {
        let is_durable = index < durable_limit;
        let msg = msg.as_ref();
        match msg.role {
            LlmRole::System => {
                let text = msg.joined_text("\n");
                if !text.is_empty() {
                    system_blocks.push(serde_json::json!({
                        "type": "text",
                        "text": text,
                    }));
                }
            },
            LlmRole::User => {
                let blocks = AnthropicMapper::map_user_blocks(msg, &call_ids);
                push_user_blocks(&mut api_messages, blocks);
                if is_durable {
                    durable_anchor = last_block_coord(&api_messages);
                }
            },
            LlmRole::Assistant => {
                api_messages.push(AnthropicMapper::map_assistant(msg, &mut call_ids));
                if is_durable {
                    durable_anchor = last_block_coord(&api_messages);
                }
            },
            LlmRole::Tool => {
                let block = convert_tool_result_block(msg, &call_ids);
                push_user_blocks(&mut api_messages, vec![block]);
                if is_durable {
                    durable_anchor = last_block_coord(&api_messages);
                }
            },
        }
    }

    ConvertedMessages {
        system_blocks,
        api_messages,
        durable_anchor,
    }
}

/// 将连续的 `user` 角色块（含合并的 `tool_result` 与后续 `user` 文本）并入同一条
/// `role: "user"` 消息，保证符合 Anthropic 交替角色契约，同时不破坏内容块粒度断点。
fn push_user_blocks(api_messages: &mut Vec<serde_json::Value>, blocks: Vec<serde_json::Value>) {
    if let Some(last) = api_messages.last_mut()
        && last["role"] == "user"
        && let Some(content) = last.get_mut("content").and_then(|c| c.as_array_mut())
    {
        content.extend(blocks);
        return;
    }
    api_messages.push(serde_json::json!({
        "role": "user",
        "content": blocks,
    }));
}

fn last_block_coord(api_messages: &[serde_json::Value]) -> Option<(usize, usize)> {
    let msg_idx = api_messages.len().checked_sub(1)?;
    let block_len = api_messages[msg_idx]
        .get("content")
        .and_then(|c| c.as_array())?
        .len();
    let block_idx = block_len.checked_sub(1)?;
    Some((msg_idx, block_idx))
}

struct AnthropicMapper;

impl AnthropicMapper {
    fn map_user_blocks<'a>(
        message: &'a LlmMessage,
        call_ids: &ProviderCallIdResolver<'a>,
    ) -> Vec<serde_json::Value> {
        let mut content = message
            .content
            .iter()
            .filter_map(|item| match item {
                LlmContent::Text { text } => Some(Self::text(text)),
                LlmContent::Image {
                    base64, media_type, ..
                } => Some(Self::image(base64, media_type)),
                LlmContent::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } => Some(Self::tool_result(
                    call_ids.resolve_tool_result(tool_call_id),
                    content,
                    *is_error,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        if content.is_empty() {
            content.push(Self::empty());
        }
        content
    }

    #[cfg(test)]
    fn map_user<'a>(
        message: &'a LlmMessage,
        call_ids: &ProviderCallIdResolver<'a>,
    ) -> serde_json::Value {
        serde_json::json!({"role": "user", "content": Self::map_user_blocks(message, call_ids)})
    }

    fn map_assistant<'a>(
        message: &'a LlmMessage,
        call_ids: &mut ProviderCallIdResolver<'a>,
    ) -> serde_json::Value {
        let mut content = message
            .content
            .iter()
            .filter_map(|item| match item {
                LlmContent::Text { text } => (!text.is_empty()).then(|| Self::text(text)),
                LlmContent::Thinking {
                    thinking,
                    signature,
                } => (!signature.is_empty()).then(|| Self::thinking(thinking, signature)),
                LlmContent::RedactedThinking { data } => {
                    (!data.is_empty()).then(|| Self::redacted_thinking(data))
                },
                LlmContent::ToolCall {
                    call_id,
                    provider_call_id,
                    name,
                    arguments,
                    raw_arguments,
                } => {
                    let resolved_id =
                        call_ids.resolve_tool_call(call_id, provider_call_id.as_deref());
                    Some(Self::tool_call(
                        resolved_id,
                        name,
                        arguments,
                        raw_arguments.as_deref(),
                    ))
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        if content.is_empty() {
            content.push(Self::empty());
        }
        serde_json::json!({"role": "assistant", "content": content})
    }

    fn text(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": text})
    }

    fn thinking(thinking: &str, signature: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "thinking",
            "thinking": thinking,
            "signature": signature,
        })
    }

    fn redacted_thinking(data: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "redacted_thinking",
            "data": data,
        })
    }

    fn image(base64: &str, media_type: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "image",
            "source": {"type": "base64", "data": base64, "media_type": media_type}
        })
    }

    fn tool_call(
        call_id: &str,
        name: &str,
        arguments: &serde_json::Value,
        raw_arguments: Option<&str>,
    ) -> serde_json::Value {
        let empty_input = serde_json::json!({});
        // Unparseable arguments are stored as a string equal to the original
        // text. Replay an empty object alongside their error result.
        let input = if raw_arguments.is_some_and(|raw| arguments.as_str() == Some(raw)) {
            &empty_input
        } else {
            arguments
        };
        serde_json::json!({
            "type": "tool_use",
            "id": call_id,
            "name": name,
            "input": input
        })
    }

    fn tool_result(id: &str, content: &str, is_error: bool) -> serde_json::Value {
        serde_json::json!({
            "type": "tool_result",
            "tool_use_id": id,
            "content": anthropic_tool_result_content(content),
            "is_error": is_error,
        })
    }

    fn empty() -> serde_json::Value {
        serde_json::json!({"type": "text", "text": ""})
    }
}

fn convert_tool_result_block<'a>(
    msg: &'a LlmMessage,
    call_ids: &ProviderCallIdResolver<'a>,
) -> serde_json::Value {
    for content in &msg.content {
        if let LlmContent::ToolResult {
            tool_call_id,
            content,
            is_error,
        } = content
        {
            return AnthropicMapper::tool_result(
                call_ids.resolve_tool_result(tool_call_id),
                content,
                *is_error,
            );
        }
    }
    AnthropicMapper::tool_result("", "", false)
}

fn convert_tools(
    tools: &[ToolDefinition],
    supports_strict_tool_use: bool,
) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|t| {
            let mut converted = serde_json::json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            });
            if supports_strict_tool_use && t.strict {
                converted["strict"] = serde_json::json!(true);
            }
            converted
        })
        .collect()
}

fn cache_control_value(retention: Option<PromptCacheRetention>) -> serde_json::Value {
    match retention {
        Some(PromptCacheRetention::OneHour) => {
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        },
        _ => serde_json::json!({"type": "ephemeral"}),
    }
}

/// 在 Anthropic 4 个断点上限内统一规划 `tools`、`system` 与持久历史的 `cache_control`。
///
/// 断点总数严格不超过 [`ANTHROPIC_MAX_CACHE_BREAKPOINTS`]：
/// 1. 优先保留持久历史尾部断点（排除尾部瞬态注入与一次性 compact 指令）；
/// 2. 标记 `tools` 末尾与 `system` 末尾；
/// 3. 剩余槽位优先给静态 `system[0]`（便于跨会话/子 agent/compact 共享稳定前缀）， 若无独立静态
///    system 块则补充一个较早历史锚点。
fn apply_cache_breakpoints(
    tools: Option<&mut Vec<serde_json::Value>>,
    system_blocks: &mut [serde_json::Value],
    api_messages: &mut [serde_json::Value],
    durable_anchor: Option<(usize, usize)>,
    cache_control: &serde_json::Value,
) {
    let mut remaining = ANTHROPIC_MAX_CACHE_BREAKPOINTS;

    let primary_history = durable_anchor
        .and_then(|anchor| mark_cacheable_message_block(api_messages, anchor, cache_control));
    if primary_history.is_some() {
        remaining -= 1;
    }

    if remaining > 0
        && let Some(last_tool) = tools.and_then(|list| list.last_mut())
    {
        last_tool["cache_control"] = cache_control.clone();
        remaining -= 1;
    }

    if remaining > 0
        && let Some(last_sys) = system_blocks.last_mut()
    {
        last_sys["cache_control"] = cache_control.clone();
        remaining -= 1;
    }

    if remaining > 0 && system_blocks.len() >= 2 {
        system_blocks[0]["cache_control"] = cache_control.clone();
        remaining -= 1;
    }

    if remaining > 0
        && let Some((primary_msg_idx, _)) = primary_history
        && primary_msg_idx > 0
        && let Some(prev_anchor) = last_block_coord(&api_messages[..primary_msg_idx])
    {
        let _ = mark_cacheable_message_block(api_messages, prev_anchor, cache_control);
    }
}

/// 从 `up_to = (msg_idx, block_idx)` 向前寻找最近一个允许挂 `cache_control` 的内容块。
///
/// Anthropic 禁止在 `thinking` / `redacted_thinking` 块上设置 `cache_control`。
fn mark_cacheable_message_block(
    api_messages: &mut [serde_json::Value],
    up_to: (usize, usize),
    cache_control: &serde_json::Value,
) -> Option<(usize, usize)> {
    let max_msg_idx = up_to.0.min(api_messages.len().checked_sub(1)?);
    for msg_idx in (0..=max_msg_idx).rev() {
        let Some(content) = api_messages[msg_idx]
            .get_mut("content")
            .and_then(|c| c.as_array_mut())
        else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        let max_block_idx = if msg_idx == max_msg_idx {
            up_to.1.min(content.len() - 1)
        } else {
            content.len() - 1
        };
        for block_idx in (0..=max_block_idx).rev() {
            let Some(obj) = content[block_idx].as_object_mut() else {
                continue;
            };
            if matches!(
                obj.get("type").and_then(serde_json::Value::as_str),
                Some("thinking" | "redacted_thinking")
            ) {
                continue;
            }
            if obj.contains_key("cache_control") {
                return None;
            }
            obj.insert("cache_control".into(), cache_control.clone());
            return Some((msg_idx, block_idx));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        llm::{LlmContent, LlmMessage, LlmRole, thinking::ThinkingConfig},
        tool::{
            ToolDefinition, ToolOrigin, parse_tool_arguments, read_image::ReadToolInlinePayload,
        },
    };

    use super::*;

    #[test]
    fn user_message_converts_text() {
        let msg = Arc::new(LlmMessage::user("hello"));
        let json = AnthropicMapper::map_user(&msg, &ProviderCallIdResolver::new());
        assert_eq!(json["role"], "user");
        assert_eq!(json["content"][0]["type"], "text");
        assert_eq!(json["content"][0]["text"], "hello");

        let inline_image = ReadToolInlinePayload::image("image/png", "aGVsbG8=")
            .to_content_string()
            .unwrap();
        let user_tool_result = LlmMessage {
            role: LlmRole::User,
            content: vec![LlmContent::ToolResult {
                tool_call_id: "call_img".into(),
                content: inline_image,
                is_error: false,
            }],
            name: None,
            reasoning_content: None,
        };
        let mapped = AnthropicMapper::map_user(&user_tool_result, &ProviderCallIdResolver::new());
        assert_eq!(mapped["content"][0]["content"][0]["type"], "image");
    }

    #[test]
    fn assistant_message_converts_tool_call() {
        for (raw, expected) in [
            (
                Some(r#"{ "path": "foo.rs" }"#),
                serde_json::json!({"path": "foo.rs"}),
            ),
            (
                Some(r#"{"path":"repaired.rs",}"#),
                serde_json::json!({"path": "repaired.rs"}),
            ),
            (Some(r#""foo.rs""#), serde_json::json!("foo.rs")),
            (Some(r#"{"path":"#), serde_json::json!({})),
            (None, serde_json::json!({"path": "synthetic.rs"})),
        ] {
            let arguments = match raw {
                Some(raw) => parse_tool_arguments(raw).unwrap_or_else(|_| serde_json::json!(raw)),
                None => expected.clone(),
            };
            let msg = LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments,
                    raw_arguments: raw.map(str::to_owned),
                }],
                name: None,
                reasoning_content: None,
            };
            let json = AnthropicMapper::map_assistant(&msg, &mut ProviderCallIdResolver::new());
            let block = &json["content"][0];
            assert_eq!(block["type"], "tool_use");
            assert_eq!(block["id"], "call_1");
            assert_eq!(block["name"], "read");
            assert_eq!(block["input"], expected, "raw arguments: {raw:?}");
        }
    }

    #[test]
    fn remaps_provider_call_ids_and_clears_reused_ids_across_request_and_count_bodies() {
        let messages = vec![
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    call_id: "runtime-0".into(),
                    provider_call_id: Some("toolu_0".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "runtime-0", "a", false)),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    call_id: "runtime-1".into(),
                    provider_call_id: Some("toolu_0".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "b.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage {
                role: LlmRole::User,
                content: vec![LlmContent::ToolResult {
                    tool_call_id: "runtime-1".into(),
                    content: "b".into(),
                    is_error: false,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    call_id: "runtime-0".into(),
                    provider_call_id: Some("runtime-0".into()),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "c.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "runtime-0", "c", false)),
        ];
        let config = AnthropicRequestConfig {
            model_id: "claude-test",
            max_output_tokens: 1024,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig::default(),
            thinking_capability: None,
        };

        let request_body = build_request_body(config, &messages, &[], false).unwrap();
        let count_body = build_count_tokens_body(config, &messages, &[]);

        for body in [&request_body, &count_body] {
            assert_eq!(body["messages"][0]["content"][0]["id"], "toolu_0");
            assert_eq!(body["messages"][1]["content"][0]["tool_use_id"], "toolu_0");
            assert_eq!(body["messages"][2]["content"][0]["id"], "toolu_0");
            assert_eq!(body["messages"][3]["content"][0]["tool_use_id"], "toolu_0");
            assert_eq!(body["messages"][4]["content"][0]["id"], "runtime-0");
            assert_eq!(
                body["messages"][5]["content"][0]["tool_use_id"],
                "runtime-0"
            );
        }
    }

    #[test]
    fn tool_results_merge_into_same_user_message() {
        let messages = vec![
            Arc::new(LlmMessage::assistant("I'll check")),
            Arc::new(LlmMessage::tool("read", "call_1", "file content", false)),
            Arc::new(LlmMessage::tool("grep", "call_2", "match found", false)),
        ];
        let converted = convert_messages(&messages, LlmCachePolicy::FullConversation);
        let api_messages = converted.api_messages;

        assert_eq!(api_messages.len(), 2);
        let content = api_messages[1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["tool_use_id"], "call_1");
        assert_eq!(content[1]["tool_use_id"], "call_2");
    }

    #[test]
    fn endpoint_appends_messages() {
        assert_eq!(
            endpoint_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn endpoint_auto_adds_v1_for_bare_base() {
        assert_eq!(
            endpoint_url("https://open.bigmodel.cn/api/anthropic"),
            "https://open.bigmodel.cn/api/anthropic/v1/messages"
        );
    }

    #[test]
    fn endpoint_preserves_full_messages_url() {
        assert_eq!(
            endpoint_url("https://custom.proxy/messages"),
            "https://custom.proxy/messages"
        );
    }

    #[test]
    fn count_tokens_request_reuses_messages_system_and_tools() {
        let tools = vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }];
        let config = AnthropicRequestConfig {
            model_id: "claude-test",
            max_output_tokens: 1024,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig::default(),
            thinking_capability: None,
        };
        let body = build_count_tokens_body(
            config,
            &[
                Arc::new(LlmMessage::system("s")),
                Arc::new(LlmMessage::user("hi")),
            ],
            &tools,
        );

        assert_eq!(
            count_tokens_endpoint("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages/count_tokens"
        );
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["system"][0]["text"], "s");
        assert!(body["messages"].is_array());
        assert!(body["tools"].is_array());
        assert!(body.get("stream").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn serializes_anthropic_strict_only_when_declared_and_supported() {
        for (strict, supported, expected) in [
            (true, true, Some(true)),
            (true, false, None),
            (false, true, None),
        ] {
            let serialized = serde_json::Value::Array(convert_tools(
                &[ToolDefinition {
                    name: "lookup".into(),
                    description: String::new(),
                    parameters: serde_json::json!({"type": "object"}),
                    strict,
                    origin: ToolOrigin::Bundled,
                }],
                supported,
            ));

            assert_eq!(
                serialized
                    .pointer("/0/strict")
                    .and_then(serde_json::Value::as_bool),
                expected
            );
        }
    }

    #[test]
    fn count_tokens_endpoint_preserves_full_count_tokens_url() {
        assert_eq!(
            count_tokens_endpoint("https://custom.proxy/v1/messages/count_tokens"),
            "https://custom.proxy/v1/messages/count_tokens"
        );
    }

    #[test]
    fn convert_messages_extracts_system() {
        let messages = vec![
            Arc::new(LlmMessage::system("You are helpful")),
            Arc::new(LlmMessage::user("hello")),
        ];
        let converted = convert_messages(&messages, LlmCachePolicy::FullConversation);
        let sys = converted.system_blocks;
        let api_messages = converted.api_messages;
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], "You are helpful");
        assert_eq!(api_messages.len(), 1);
        assert_eq!(api_messages[0]["role"], "user");
    }

    // ─── Thinking wire mapping tests ─────────────────────────────────

    #[test]
    fn anthropic_adaptive_thinking_emits_type_adaptive_and_effort() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let thinking_capability = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicAdaptive,
            allowed_effort: Some(vec!["high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };
        let config = AnthropicRequestConfig {
            model_id: "claude-opus-4-6",
            max_output_tokens: 8192,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig {
                enabled: true,
                effort: Some("high".into()),
                budget_tokens: None,
            },
            thinking_capability: Some(&thinking_capability),
        };
        let body = build_request_body(config, &[], &[], false).unwrap();
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn anthropic_budget_thinking_emits_type_enabled_and_budget_tokens() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let thinking_capability = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicBudget,
            allowed_effort: Some(vec![]),
            budget_min: Some(1024),
            budget_max: Some(64000),
            can_disable: true,
        };
        let config = AnthropicRequestConfig {
            model_id: "claude-sonnet-4-6",
            max_output_tokens: 8192,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig {
                enabled: true,
                effort: None,
                budget_tokens: Some(4096),
            },
            thinking_capability: Some(&thinking_capability),
        };
        let body = build_request_body(config, &[], &[], false).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 4096);
    }

    #[test]
    fn anthropic_budget_rejects_when_budget_equals_or_exceeds_max_output_tokens() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let thinking_capability = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicBudget,
            allowed_effort: Some(vec![]),
            budget_min: Some(1024),
            budget_max: Some(64000),
            can_disable: true,
        };
        let config = AnthropicRequestConfig {
            model_id: "claude-sonnet-4-6",
            max_output_tokens: 4096,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig {
                enabled: true,
                effort: None,
                budget_tokens: Some(4096),
            },
            thinking_capability: Some(&thinking_capability),
        };
        let result = build_request_body(config, &[], &[], false);
        assert!(
            result.is_err(),
            "budget >= max_output_tokens should be rejected"
        );
    }

    #[test]
    fn anthropic_thinking_omitted_when_disabled() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let thinking_capability = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicAdaptive,
            allowed_effort: Some(vec!["high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };
        let config = AnthropicRequestConfig {
            model_id: "claude-opus-4-6",
            max_output_tokens: 8192,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig {
                enabled: false,
                effort: None,
                budget_tokens: None,
            },
            thinking_capability: Some(&thinking_capability),
        };
        let body = build_request_body(config, &[], &[], false).unwrap();
        assert!(
            body.get("thinking").is_none(),
            "thinking should be omitted when disabled"
        );
    }

    #[test]
    fn anthropic_count_tokens_omits_thinking() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let thinking_capability = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicAdaptive,
            allowed_effort: Some(vec!["high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };
        let config = AnthropicRequestConfig {
            model_id: "claude-opus-4-6",
            max_output_tokens: 8192,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig {
                enabled: true,
                effort: Some("high".into()),
                budget_tokens: None,
            },
            thinking_capability: Some(&thinking_capability),
        };
        let body = build_count_tokens_body(config, &[], &[]);
        assert!(
            body.get("thinking").is_none(),
            "count tokens body should omit thinking"
        );
        assert!(
            body.get("max_tokens").is_none(),
            "count tokens body should omit max_tokens"
        );
    }

    fn count_cache_control(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_cache_control).sum::<usize>()
            },
            serde_json::Value::Array(items) => items.iter().map(count_cache_control).sum(),
            _ => 0,
        }
    }

    #[test]
    fn cache_breakpoints_enforce_four_slot_cap_exclude_ephemeral_tail_and_emit_1h_ttl() {
        let tools = vec![
            ToolDefinition {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: ToolOrigin::Bundled,
            },
            ToolDefinition {
                name: "write".into(),
                description: "Write a file".into(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: ToolOrigin::Bundled,
            },
        ];
        let messages = vec![
            Arc::new(LlmMessage::system("static base prompt")),
            Arc::new(LlmMessage::system("project rules")),
            Arc::new(LlmMessage::system("tool summary")),
            Arc::new(LlmMessage::system("session env")),
            Arc::new(LlmMessage::user("inspect lib.rs")),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "src/lib.rs"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "call_1", "fn main() {}", false)),
            Arc::new(LlmMessage::user(
                "<ephemeral_reminder>stay focused</ephemeral_reminder>",
            )),
        ];
        let config = AnthropicRequestConfig {
            model_id: "claude-sonnet-4-6",
            max_output_tokens: 4096,
            supports_strict_tool_use: false,
            prompt_cache_retention: Some(PromptCacheRetention::OneHour),
            cache_policy: LlmCachePolicy::ConversationPrefix {
                durable_prefix_len: 7,
            },
            thinking: &ThinkingConfig::default(),
            thinking_capability: None,
        };

        let body = build_request_body(config, &messages, &tools, true).unwrap();
        let expected_cc = serde_json::json!({"type": "ephemeral", "ttl": "1h"});

        assert_eq!(count_cache_control(&body), ANTHROPIC_MAX_CACHE_BREAKPOINTS);
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"], expected_cc);
        assert_eq!(body["system"][0]["cache_control"], expected_cc);
        assert!(body["system"][1].get("cache_control").is_none());
        assert!(body["system"][2].get("cache_control").is_none());
        assert_eq!(body["system"][3]["cache_control"], expected_cc);

        // tool_result 与紧跟的瞬态 user 消息并入同一条 user 消息，断点精确挂在 tool_result 上。
        let api_messages = body["messages"].as_array().unwrap();
        assert_eq!(api_messages.len(), 3);
        let merged_user = api_messages[2]["content"].as_array().unwrap();
        assert_eq!(merged_user.len(), 2);
        assert_eq!(merged_user[0]["type"], "tool_result");
        assert_eq!(merged_user[0]["cache_control"], expected_cc);
        assert_eq!(merged_user[1]["type"], "text");
        assert!(merged_user[1].get("cache_control").is_none());

        // 显式 `5m` 时回退到标准 `{"type": "ephemeral"}`（不带 ttl）。
        let body_5m = build_request_body(
            AnthropicRequestConfig {
                prompt_cache_retention: Some(PromptCacheRetention::FiveMinutes),
                ..config
            },
            &messages,
            &tools,
            true,
        )
        .unwrap();
        assert_eq!(
            body_5m["tools"][1]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn assistant_replays_signed_thinking_omits_empty_text_and_never_marks_thinking_blocks() {
        let messages = vec![
            Arc::new(LlmMessage::user("solve this")),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![
                    LlmContent::Thinking {
                        thinking: "step 1".into(),
                        signature: "sig-1".into(),
                    },
                    LlmContent::RedactedThinking {
                        data: "opaque-blob".into(),
                    },
                    LlmContent::Thinking {
                        thinking: "unsigned should drop".into(),
                        signature: String::new(),
                    },
                    LlmContent::Text {
                        text: String::new(),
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
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("read", "call_1", "ok", false)),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::Thinking {
                    thinking: "only thinking at tail".into(),
                    signature: "sig-tail".into(),
                }],
                name: None,
                reasoning_content: None,
            }),
        ];
        let config = AnthropicRequestConfig {
            model_id: "claude-sonnet-4-6",
            max_output_tokens: 4096,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig::default(),
            thinking_capability: None,
        };

        let body = build_request_body(config, &messages, &[], false).unwrap();
        let first_assistant = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(first_assistant.len(), 3);
        assert_eq!(first_assistant[0]["type"], "thinking");
        assert_eq!(first_assistant[0]["thinking"], "step 1");
        assert_eq!(first_assistant[0]["signature"], "sig-1");
        assert_eq!(first_assistant[1]["type"], "redacted_thinking");
        assert_eq!(first_assistant[1]["data"], "opaque-blob");
        assert_eq!(first_assistant[2]["type"], "tool_use");

        // 末尾 assistant 仅含 thinking 块，cache_control 必须回退到前一条 tool_result，绝不挂在
        // thinking 上。
        let tail_assistant = body["messages"][3]["content"].as_array().unwrap();
        assert_eq!(tail_assistant[0]["type"], "thinking");
        assert!(tail_assistant[0].get("cache_control").is_none());
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }
}
