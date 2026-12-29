//! Anthropic Messages JSON request contract: endpoint resolution, message/tool conversion,
//! cache breakpoints, and count-token body shape. SSE event handling lives in [`super::parser`]
//! and byte-stream transport in [`super::transport`].

use std::{borrow::Cow, collections::HashSet, sync::Arc};

use astrcode_core::{
    llm::{
        LlmCachePolicy, LlmContent, LlmError, LlmMessage, LlmRole, PromptCacheRetention,
        ProviderCallIdResolver,
        thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping},
    },
    tool::{ToolDefinition, normalize_tool_arguments_json},
};
use bytes::Bytes;
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::value::RawValue;

use crate::{
    common::ends_with_version_segment,
    tool_result_wire::{
        AnthropicImageSource, AnthropicToolResultContent, UnhydratedBlobText,
        anthropic_tool_result_content,
    },
};

/// Anthropic Messages API 版本请求头。流式与 count_tokens 两条路径都需要。
pub(crate) const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// Anthropic 原生延迟工具加载（`defer_loading` + `tool_reference`）所需的 beta 头。
pub(crate) const ANTHROPIC_ADVANCED_TOOL_USE_BETA: &str = "advanced-tool-use-2025-11-20";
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

#[derive(Clone, Copy, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

#[derive(Serialize)]
struct AnthropicSystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct AnthropicTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

enum AnthropicText<'a> {
    Str(&'a str),
    UnhydratedBlob(&'a str),
}

impl Serialize for AnthropicText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Str(text) => serializer.serialize_str(text),
            Self::UnhydratedBlob(blob_id) => UnhydratedBlobText(blob_id).serialize(serializer),
        }
    }
}

enum AnthropicToolInput<'a> {
    EmptyObject,
    RawBorrowed(&'a RawValue),
    RawOwned(Box<RawValue>),
    Value(&'a serde_json::Value),
}

impl Serialize for AnthropicToolInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::EmptyObject => serializer.serialize_map(Some(0))?.end(),
            Self::RawBorrowed(raw) => raw.serialize(serializer),
            Self::RawOwned(raw) => raw.serialize(serializer),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlock<'a> {
    Text {
        text: AnthropicText<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: &'a str,
        signature: &'a str,
    },
    RedactedThinking {
        data: &'a str,
    },
    Image {
        source: AnthropicImageSource<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: AnthropicToolInput<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: AnthropicToolResultContent<'a>,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl AnthropicContentBlock<'_> {
    /// 返回可挂 `cache_control` 的槽位；Anthropic 禁止在 `thinking` / `redacted_thinking`
    /// 上设断点。
    fn cache_control_slot(&mut self) -> Option<&mut Option<CacheControl>> {
        match self {
            Self::Text { cache_control, .. }
            | Self::Image { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => Some(cache_control),
            Self::Thinking { .. } | Self::RedactedThinking { .. } => None,
        }
    }
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    role: &'static str,
    content: Vec<AnthropicContentBlock<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicThinkingWire {
    Adaptive,
    Enabled { budget_tokens: u32 },
}

#[derive(Serialize)]
struct AnthropicOutputConfig<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
struct AnthropicRequestBody<'a> {
    model: &'a str,
    messages: Vec<AnthropicMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<AnthropicSystemBlock<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<AnthropicTool<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinkingWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig<'a>>,
}

fn serialize_wire_body(body: &AnthropicRequestBody<'_>) -> Result<Bytes, LlmError> {
    serde_json::to_vec(body).map(Bytes::from).map_err(|error| {
        LlmError::transport(format!("failed to serialize Anthropic body: {error}"))
    })
}

pub(crate) fn build_request_body(
    config: AnthropicRequestConfig<'_>,
    messages: &[Arc<LlmMessage>],
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
) -> Result<Bytes, LlmError> {
    let mut request_body = build_request_without_thinking(config, messages, tools, deferred_tools);
    request_body.max_tokens = Some(config.max_output_tokens);
    request_body.stream = Some(true);
    apply_anthropic_thinking(config, &mut request_body)?;
    serialize_wire_body(&request_body)
}

/// Apply Anthropic thinking fields based on capability mapping.
fn apply_anthropic_thinking<'a>(
    config: AnthropicRequestConfig<'a>,
    body: &mut AnthropicRequestBody<'a>,
) -> Result<(), LlmError> {
    let Some(cap) = config.thinking_capability else {
        return Ok(());
    };
    match cap.wire_mapping {
        ThinkingWireMapping::AnthropicAdaptive => {
            if config.thinking.enabled
                && let Some(ref effort) = config.thinking.effort
            {
                body.thinking = Some(AnthropicThinkingWire::Adaptive);
                body.output_config = Some(AnthropicOutputConfig {
                    effort: effort.as_str(),
                });
            }
            // Disabled → omit thinking field entirely
        },
        ThinkingWireMapping::AnthropicBudget if config.thinking.enabled => {
            let budget = config
                .thinking
                .budget_tokens
                .ok_or_else(|| LlmError::Unsupported {
                    message: "budget_tokens is required when AnthropicBudget thinking is enabled"
                        .into(),
                })?;
            if budget as usize >= config.max_output_tokens {
                return Err(LlmError::Unsupported {
                    message: format!(
                        "budget_tokens ({}) must be less than max_output_tokens ({})",
                        budget, config.max_output_tokens
                    ),
                });
            }
            body.thinking = Some(AnthropicThinkingWire::Enabled {
                budget_tokens: budget,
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
) -> Result<Bytes, LlmError> {
    let request_body = build_request_without_thinking(config, messages, tools, &[]);
    serialize_wire_body(&request_body)
}

/// Build request body without any thinking fields (used for count-tokens).
fn build_request_without_thinking<'a>(
    config: AnthropicRequestConfig<'a>,
    messages: &'a [Arc<LlmMessage>],
    tools: &'a [ToolDefinition],
    deferred_tools: &'a [ToolDefinition],
) -> AnthropicRequestBody<'a> {
    // Anthropic/DeepSeek 约束：不能所有工具都带 `defer_loading: true`；
    // 仅当至少存在 1 个常驻非延迟工具时才启用原生 `defer_loading`，否则降级为普通工具列表。
    let use_defer_loading = !tools.is_empty() && !deferred_tools.is_empty();
    let deferred_names: HashSet<&str> = if use_defer_loading {
        deferred_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect()
    } else {
        HashSet::new()
    };
    let mut converted = convert_messages(messages, config.cache_policy, &deferred_names);
    let mut converted_tools = (!tools.is_empty() || !deferred_tools.is_empty()).then(|| {
        let mut all = Vec::with_capacity(tools.len() + deferred_tools.len());
        append_converted_tools(&mut all, tools, config.supports_strict_tool_use, false);
        append_converted_tools(
            &mut all,
            deferred_tools,
            config.supports_strict_tool_use,
            use_defer_loading,
        );
        all
    });
    let cache_control = cache_control_value(config.prompt_cache_retention);
    apply_cache_breakpoints(
        converted_tools.as_deref_mut(),
        &mut converted.system_blocks,
        &mut converted.api_messages,
        converted.durable_anchor,
        cache_control,
    );

    AnthropicRequestBody {
        model: config.model_id,
        messages: converted.api_messages,
        system: converted.system_blocks,
        tools: converted_tools,
        max_tokens: None,
        stream: None,
        thinking: None,
        output_config: None,
    }
}

struct ConvertedMessages<'a> {
    system_blocks: Vec<AnthropicSystemBlock<'a>>,
    api_messages: Vec<AnthropicMessage<'a>>,
    /// 最后一个稳定对话内容块在 `api_messages` 中的 `(message_index, block_index)`。
    durable_anchor: Option<(usize, usize)>,
}

fn joined_text_cow<'a>(content: &'a [LlmContent], sep: &str) -> Cow<'a, str> {
    let mut texts = content.iter().filter_map(|item| match item {
        LlmContent::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let Some(first) = texts.next() else {
        return Cow::Borrowed("");
    };
    let Some(second) = texts.next() else {
        return Cow::Borrowed(first);
    };
    let mut joined = String::with_capacity(first.len() + sep.len() + second.len());
    joined.push_str(first);
    joined.push_str(sep);
    joined.push_str(second);
    for next in texts {
        joined.push_str(sep);
        joined.push_str(next);
    }
    Cow::Owned(joined)
}

fn convert_messages<'a>(
    messages: &'a [Arc<LlmMessage>],
    cache_policy: LlmCachePolicy,
    deferred_tool_names: &HashSet<&str>,
) -> ConvertedMessages<'a> {
    let durable_limit = match cache_policy {
        LlmCachePolicy::FullConversation => messages.len(),
        LlmCachePolicy::ConversationPrefix { durable_prefix_len } => {
            durable_prefix_len.min(messages.len())
        },
    };
    let mut system_blocks: Vec<AnthropicSystemBlock<'a>> = Vec::new();
    let mut api_messages: Vec<AnthropicMessage<'a>> = Vec::with_capacity(messages.len());
    let mut call_ids = ProviderCallIdResolver::new();
    let mut durable_anchor = None;

    for (index, msg) in messages.iter().enumerate() {
        let is_durable = index < durable_limit;
        let msg = msg.as_ref();
        match msg.role {
            LlmRole::System => {
                let text = joined_text_cow(&msg.content, "\n");
                if !text.is_empty() {
                    system_blocks.push(AnthropicSystemBlock {
                        kind: "text",
                        text,
                        cache_control: None,
                    });
                }
            },
            LlmRole::User => {
                append_user_message(&mut api_messages, msg, &call_ids);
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
                let block = convert_tool_result_block(msg, &call_ids, deferred_tool_names);
                push_user_block(&mut api_messages, block);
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

/// 将连续的 `user` 角色块（含合并的 `tool_result` 与后续 `user` 文本）直接并入尾部
/// `role: "user"` 消息，避免为合并分支额外分配临时 `Vec`。
fn append_user_message<'a>(
    api_messages: &mut Vec<AnthropicMessage<'a>>,
    message: &'a LlmMessage,
    call_ids: &ProviderCallIdResolver<'a>,
) {
    if let Some(last) = api_messages.last_mut()
        && last.role == "user"
    {
        AnthropicMapper::push_user_blocks(&mut last.content, message, call_ids);
        return;
    }
    let mut content = Vec::with_capacity(message.content.len().max(1));
    AnthropicMapper::push_user_blocks(&mut content, message, call_ids);
    api_messages.push(AnthropicMessage {
        role: "user",
        content,
    });
}

fn push_user_block<'a>(
    api_messages: &mut Vec<AnthropicMessage<'a>>,
    block: AnthropicContentBlock<'a>,
) {
    if let Some(last) = api_messages.last_mut()
        && last.role == "user"
    {
        last.content.push(block);
        return;
    }
    api_messages.push(AnthropicMessage {
        role: "user",
        content: vec![block],
    });
}

fn last_block_coord(api_messages: &[AnthropicMessage<'_>]) -> Option<(usize, usize)> {
    let msg_idx = api_messages.len().checked_sub(1)?;
    let block_idx = api_messages[msg_idx].content.len().checked_sub(1)?;
    Some((msg_idx, block_idx))
}

struct AnthropicMapper;

impl AnthropicMapper {
    fn push_user_blocks<'a>(
        target: &mut Vec<AnthropicContentBlock<'a>>,
        message: &'a LlmMessage,
        call_ids: &ProviderCallIdResolver<'a>,
    ) {
        let before = target.len();
        target.extend(message.content.iter().filter_map(|item| match item {
            LlmContent::Text { text } => Some(Self::text(text)),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Inline(base64),
                media_type,
                ..
            } => Some(Self::image(base64, media_type)),
            LlmContent::Image {
                source: astrcode_core::blob::InlineOrBlob::Blob(blob),
                ..
            }
            | LlmContent::Attachment { blob, .. } => Some(AnthropicContentBlock::Text {
                text: AnthropicText::UnhydratedBlob(&blob.blob_id),
                cache_control: None,
            }),
            LlmContent::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => Some(Self::tool_result(
                call_ids.resolve_tool_result(tool_call_id),
                content,
                *is_error,
                &[],
            )),
            _ => None,
        }));
        if target.len() == before {
            target.push(Self::empty());
        }
    }

    fn map_assistant<'a>(
        message: &'a LlmMessage,
        call_ids: &mut ProviderCallIdResolver<'a>,
    ) -> AnthropicMessage<'a> {
        let mut content = message
            .content
            .iter()
            .filter_map(|item| match item {
                LlmContent::Text { text } => (!text.is_empty()).then(|| Self::text(text)),
                LlmContent::Thinking {
                    thinking,
                    signature,
                } => (!signature.is_empty()).then(|| AnthropicContentBlock::Thinking {
                    thinking,
                    signature,
                }),
                LlmContent::RedactedThinking { data } => {
                    (!data.is_empty()).then(|| AnthropicContentBlock::RedactedThinking { data })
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
        AnthropicMessage {
            role: "assistant",
            content,
        }
    }

    fn text(text: &str) -> AnthropicContentBlock<'_> {
        AnthropicContentBlock::Text {
            text: AnthropicText::Str(text),
            cache_control: None,
        }
    }

    fn image<'a>(base64: &'a str, media_type: &'a str) -> AnthropicContentBlock<'a> {
        AnthropicContentBlock::Image {
            source: AnthropicImageSource {
                kind: "base64",
                data: Cow::Borrowed(base64),
                media_type: Cow::Borrowed(media_type),
            },
            cache_control: None,
        }
    }

    fn tool_call<'a>(
        call_id: &'a str,
        name: &'a str,
        arguments: &'a serde_json::Value,
        raw_arguments: Option<&'a str>,
    ) -> AnthropicContentBlock<'a> {
        // Prefer raw/repaired JSON text via `RawValue` so object key order stays identical to
        // model emission (preventing `serde_json::Value`'s `BTreeMap` reordering from breaking
        // prefix KV cache on key-order-sensitive backends). Unrepairable arguments stored as
        // `Value::String(raw)` replay as `{}` alongside their error result.
        let input = match raw_arguments {
            Some(raw) => match normalize_tool_arguments_json(raw) {
                Some(Cow::Borrowed(valid)) => serde_json::from_str::<&'a RawValue>(valid)
                    .map(AnthropicToolInput::RawBorrowed)
                    .unwrap_or(AnthropicToolInput::Value(arguments)),
                Some(Cow::Owned(repaired)) => serde_json::from_str::<Box<RawValue>>(&repaired)
                    .map(AnthropicToolInput::RawOwned)
                    .unwrap_or(AnthropicToolInput::Value(arguments)),
                None if arguments.as_str() == Some(raw) => AnthropicToolInput::EmptyObject,
                None => AnthropicToolInput::Value(arguments),
            },
            None => AnthropicToolInput::Value(arguments),
        };
        AnthropicContentBlock::ToolUse {
            id: call_id,
            name,
            input,
            cache_control: None,
        }
    }

    fn tool_result<'a>(
        id: &'a str,
        content: &'a str,
        is_error: bool,
        tool_references: &[&'a str],
    ) -> AnthropicContentBlock<'a> {
        AnthropicContentBlock::ToolResult {
            tool_use_id: id,
            content: anthropic_tool_result_content(content, tool_references),
            is_error,
            cache_control: None,
        }
    }

    fn empty() -> AnthropicContentBlock<'static> {
        Self::text("")
    }
}

fn convert_tool_result_block<'a>(
    msg: &'a LlmMessage,
    call_ids: &ProviderCallIdResolver<'a>,
    deferred_tool_names: &HashSet<&str>,
) -> AnthropicContentBlock<'a> {
    let tool_references: Vec<&'a str> = if deferred_tool_names.is_empty() {
        Vec::new()
    } else {
        msg.content
            .iter()
            .filter_map(|content| match content {
                LlmContent::ToolReference { tool_name }
                    if deferred_tool_names.contains(tool_name.as_str()) =>
                {
                    Some(tool_name.as_str())
                },
                _ => None,
            })
            .collect()
    };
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
                &tool_references,
            );
        }
    }
    AnthropicMapper::tool_result("", "", false, &tool_references)
}

fn append_converted_tools<'a>(
    out: &mut Vec<AnthropicTool<'a>>,
    tools: &'a [ToolDefinition],
    supports_strict_tool_use: bool,
    defer_loading: bool,
) {
    out.extend(tools.iter().map(|t| AnthropicTool {
        name: &t.name,
        description: &t.description,
        input_schema: &t.parameters,
        strict: (supports_strict_tool_use && t.strict).then_some(true),
        defer_loading: defer_loading.then_some(true),
        cache_control: None,
    }));
}

fn cache_control_value(retention: Option<PromptCacheRetention>) -> CacheControl {
    match retention {
        Some(PromptCacheRetention::OneHour) => CacheControl {
            kind: "ephemeral",
            ttl: Some("1h"),
        },
        _ => CacheControl {
            kind: "ephemeral",
            ttl: None,
        },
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
    tools: Option<&mut [AnthropicTool<'_>]>,
    system_blocks: &mut [AnthropicSystemBlock<'_>],
    api_messages: &mut [AnthropicMessage<'_>],
    durable_anchor: Option<(usize, usize)>,
    cache_control: CacheControl,
) {
    let mut remaining = ANTHROPIC_MAX_CACHE_BREAKPOINTS;

    let primary_history = durable_anchor
        .and_then(|anchor| mark_cacheable_message_block(api_messages, anchor, cache_control));
    if primary_history.is_some() {
        remaining -= 1;
    }

    if remaining > 0
        // 断点必须落在最后一个非延迟工具上；`defer_loading: true` 工具不参与初始前缀缓存。
        && let Some(last_tool) = tools.and_then(|list| {
            list.iter_mut()
                .rev()
                .find(|tool| tool.defer_loading != Some(true))
        })
    {
        last_tool.cache_control = Some(cache_control);
        remaining -= 1;
    }

    if remaining > 0
        && let Some(last_sys) = system_blocks.last_mut()
    {
        last_sys.cache_control = Some(cache_control);
        remaining -= 1;
    }

    if remaining > 0 && system_blocks.len() >= 2 {
        system_blocks[0].cache_control = Some(cache_control);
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
    api_messages: &mut [AnthropicMessage<'_>],
    up_to: (usize, usize),
    cache_control: CacheControl,
) -> Option<(usize, usize)> {
    let max_msg_idx = up_to.0.min(api_messages.len().checked_sub(1)?);
    for msg_idx in (0..=max_msg_idx).rev() {
        let content = &mut api_messages[msg_idx].content;
        if content.is_empty() {
            continue;
        }
        let max_block_idx = if msg_idx == max_msg_idx {
            up_to.1.min(content.len() - 1)
        } else {
            content.len() - 1
        };
        for block_idx in (0..=max_block_idx).rev() {
            let Some(slot) = content[block_idx].cache_control_slot() else {
                continue;
            };
            if slot.is_some() {
                return None;
            }
            *slot = Some(cache_control);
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

    fn decode_json(bytes: Bytes) -> serde_json::Value {
        serde_json::from_slice(&bytes).unwrap()
    }

    fn map_user_blocks_json(message: &LlmMessage) -> serde_json::Value {
        let mut blocks = Vec::new();
        AnthropicMapper::push_user_blocks(&mut blocks, message, &ProviderCallIdResolver::new());
        serde_json::to_value(blocks).unwrap()
    }

    #[test]
    fn user_message_converts_text() {
        let msg = Arc::new(LlmMessage::user("hello"));
        let blocks = map_user_blocks_json(&msg);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "hello");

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
        let mapped = map_user_blocks_json(&user_tool_result);
        assert_eq!(mapped[0]["content"][0]["type"], "image");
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
            let json = serde_json::to_value(AnthropicMapper::map_assistant(
                &msg,
                &mut ProviderCallIdResolver::new(),
            ))
            .unwrap();
            let block = &json["content"][0];
            assert_eq!(block["type"], "tool_use");
            assert_eq!(block["id"], "call_1");
            assert_eq!(block["name"], "read");
            assert_eq!(block["input"], expected, "raw arguments: {raw:?}");
        }
    }

    #[test]
    fn anthropic_tool_use_preserves_raw_key_order_on_wire_for_valid_and_truncated_arguments() {
        let messages = vec![
            Arc::new(LlmMessage::user("write spec")),
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "call_valid".into(),
                        name: "write_doc".into(),
                        arguments: serde_json::json!({"a_body": "ok", "z_title": "Spec"}),
                        raw_arguments: Some(r#"  {"z_title":"Spec","a_body":"ok"}  "#.into()),
                    },
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "call_trunc".into(),
                        name: "write_doc".into(),
                        arguments: serde_json::json!({"a_body": "cut off", "z_title": "Spec"}),
                        raw_arguments: Some(r#"{"z_title":"Spec","a_body":"cut off"#.into()),
                    },
                ],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool("write_doc", "call_valid", "ok", false)),
            Arc::new(LlmMessage::tool("write_doc", "call_trunc", "err", true)),
        ];
        let config = AnthropicRequestConfig {
            model_id: "deepseek-chat",
            max_output_tokens: 1024,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            cache_policy: LlmCachePolicy::FullConversation,
            thinking: &ThinkingConfig::default(),
            thinking_capability: None,
        };

        let bytes = build_request_body(config, &messages, &[], &[]).unwrap();
        let wire = std::str::from_utf8(&bytes).unwrap();

        assert!(
            wire.contains(r#""input":{"z_title":"Spec","a_body":"ok"}"#),
            "valid tool_use wire JSON should preserve original key order: {wire}"
        );
        assert!(
            wire.contains(r#""input":{"z_title":"Spec","a_body":"cut off"}"#),
            "truncated tool_use wire JSON should close validly while preserving key order: {wire}"
        );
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

        let request_body = decode_json(build_request_body(config, &messages, &[], &[]).unwrap());
        let count_body = decode_json(build_count_tokens_body(config, &messages, &[]).unwrap());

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
        let converted =
            convert_messages(&messages, LlmCachePolicy::FullConversation, &HashSet::new());
        let api_messages = serde_json::to_value(converted.api_messages).unwrap();
        let api_messages = api_messages.as_array().unwrap();

        assert_eq!(api_messages.len(), 2);
        let content = api_messages[1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["tool_use_id"], "call_1");
        assert_eq!(content[1]["tool_use_id"], "call_2");
    }

    #[test]
    fn endpoint_urls_normalize_base_paths() {
        assert_eq!(
            endpoint_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            endpoint_url("https://open.bigmodel.cn/api/anthropic"),
            "https://open.bigmodel.cn/api/anthropic/v1/messages"
        );
        assert_eq!(
            endpoint_url("https://custom.proxy/messages"),
            "https://custom.proxy/messages"
        );
        assert_eq!(
            count_tokens_endpoint("https://custom.proxy/v1/messages/count_tokens"),
            "https://custom.proxy/v1/messages/count_tokens"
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
        let body = decode_json(
            build_count_tokens_body(
                config,
                &[
                    Arc::new(LlmMessage::system("s")),
                    Arc::new(LlmMessage::user("hi")),
                ],
                &tools,
            )
            .unwrap(),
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
            let mut converted = Vec::new();
            let defs = [ToolDefinition {
                name: "lookup".into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
                strict,
                origin: ToolOrigin::Bundled,
            }];
            append_converted_tools(&mut converted, &defs, supported, false);
            let serialized = serde_json::to_value(converted).unwrap();

            assert_eq!(
                serialized
                    .pointer("/0/strict")
                    .and_then(serde_json::Value::as_bool),
                expected
            );
        }
    }

    // ─── Thinking wire mapping tests ─────────────────────────────────

    #[test]
    fn anthropic_thinking_wire_mapping_covers_adaptive_budget_and_count_tokens() {
        use astrcode_core::llm::thinking::{ThinkingCapability, ThinkingWireMapping};
        let adaptive_cap = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicAdaptive,
            allowed_effort: Some(vec!["high".into()]),
            budget_min: None,
            budget_max: None,
            can_disable: true,
        };
        let budget_cap = ThinkingCapability {
            wire_mapping: ThinkingWireMapping::AnthropicBudget,
            allowed_effort: Some(vec![]),
            budget_min: Some(1024),
            budget_max: Some(64000),
            can_disable: true,
        };
        let make_config =
            |model_id, max_output_tokens, thinking, thinking_capability| AnthropicRequestConfig {
                model_id,
                max_output_tokens,
                supports_strict_tool_use: false,
                prompt_cache_retention: None,
                cache_policy: LlmCachePolicy::FullConversation,
                thinking,
                thinking_capability,
            };

        let adaptive_enabled = ThinkingConfig {
            enabled: true,
            effort: Some("high".into()),
            budget_tokens: None,
        };
        let body = decode_json(
            build_request_body(
                make_config(
                    "claude-opus-4-6",
                    8192,
                    &adaptive_enabled,
                    Some(&adaptive_cap),
                ),
                &[],
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");

        let count_body = decode_json(
            build_count_tokens_body(
                make_config(
                    "claude-opus-4-6",
                    8192,
                    &adaptive_enabled,
                    Some(&adaptive_cap),
                ),
                &[],
                &[],
            )
            .unwrap(),
        );
        assert!(count_body.get("thinking").is_none());
        assert!(count_body.get("max_tokens").is_none());

        let disabled = ThinkingConfig::default();
        let disabled_body = decode_json(
            build_request_body(
                make_config("claude-opus-4-6", 8192, &disabled, Some(&adaptive_cap)),
                &[],
                &[],
                &[],
            )
            .unwrap(),
        );
        assert!(disabled_body.get("thinking").is_none());

        let budget_enabled = ThinkingConfig {
            enabled: true,
            effort: None,
            budget_tokens: Some(4096),
        };
        let budget_body = decode_json(
            build_request_body(
                make_config(
                    "claude-sonnet-4-6",
                    8192,
                    &budget_enabled,
                    Some(&budget_cap),
                ),
                &[],
                &[],
                &[],
            )
            .unwrap(),
        );
        assert_eq!(budget_body["thinking"]["type"], "enabled");
        assert_eq!(budget_body["thinking"]["budget_tokens"], 4096);

        let rejected = build_request_body(
            make_config(
                "claude-sonnet-4-6",
                4096,
                &budget_enabled,
                Some(&budget_cap),
            ),
            &[],
            &[],
            &[],
        );
        assert!(
            rejected.is_err(),
            "budget >= max_output_tokens should be rejected"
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

    fn cache_test_config(
        thinking: &ThinkingConfig,
        retention: Option<PromptCacheRetention>,
        cache_policy: LlmCachePolicy,
    ) -> AnthropicRequestConfig<'_> {
        AnthropicRequestConfig {
            model_id: "claude-sonnet-4-6",
            max_output_tokens: 4096,
            supports_strict_tool_use: false,
            prompt_cache_retention: retention,
            cache_policy,
            thinking,
            thinking_capability: None,
        }
    }

    #[test]
    fn cache_breakpoints_thinking_replay_and_native_defer_loading_invariants() {
        let thinking = ThinkingConfig::default();
        let tool = |name: &str| ToolDefinition {
            name: name.into(),
            description: name.into(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        };
        let tool_call_msg = Arc::new(LlmMessage {
            role: LlmRole::Assistant,
            content: vec![
                LlmContent::Thinking {
                    thinking: "step 1".into(),
                    signature: "sig-1".into(),
                },
                LlmContent::RedactedThinking {
                    data: "opaque".into(),
                },
                LlmContent::Thinking {
                    thinking: "unsigned drops".into(),
                    signature: String::new(),
                },
                LlmContent::Text {
                    text: String::new(),
                },
                LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call_1".into(),
                    name: "tool_search_tool".into(),
                    arguments: serde_json::json!({"query": "github"}),
                    raw_arguments: None,
                },
            ],
            name: None,
            reasoning_content: None,
        });
        let tool_result_with_refs = Arc::new(LlmMessage {
            role: LlmRole::Tool,
            content: vec![
                LlmContent::ToolResult {
                    tool_call_id: "call_1".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__github__issue".into(),
                },
                // 已下线工具的陈旧引用必须被过滤，避免触发 HTTP 400。
                LlmContent::ToolReference {
                    tool_name: "mcp__removed__tool".into(),
                },
            ],
            name: None,
            reasoning_content: None,
        });

        // 1. 4 断点上限 + 1h TTL + 瞬态尾巴隔离 + 签名 thinking + 原生
        //    defer_loading/tool_reference。
        let messages = vec![
            Arc::new(LlmMessage::system("base")),
            Arc::new(LlmMessage::system("rules")),
            Arc::new(LlmMessage::system("tools")),
            Arc::new(LlmMessage::system("env")),
            Arc::new(LlmMessage::user("inspect")),
            tool_call_msg.clone(),
            tool_result_with_refs.clone(),
            Arc::new(LlmMessage::user("<ephemeral>hint</ephemeral>")),
        ];
        let body = decode_json(
            build_request_body(
                cache_test_config(
                    &thinking,
                    Some(PromptCacheRetention::OneHour),
                    LlmCachePolicy::ConversationPrefix {
                        durable_prefix_len: 7,
                    },
                ),
                &messages,
                &[tool("read"), tool("tool_search_tool")],
                &[tool("mcp__github__issue"), tool("mcp__slack__post")],
            )
            .unwrap(),
        );
        let cc_1h = serde_json::json!({"type": "ephemeral", "ttl": "1h"});

        assert_eq!(count_cache_control(&body), ANTHROPIC_MAX_CACHE_BREAKPOINTS);
        // 断点落在最后一个非延迟工具（tool_search_tool），defer_loading 工具不带 cache_control。
        assert_eq!(body["tools"][1]["cache_control"], cc_1h);
        assert_eq!(body["tools"][2]["defer_loading"], serde_json::json!(true));
        assert!(body["tools"][2].get("cache_control").is_none());
        assert_eq!(body["system"][0]["cache_control"], cc_1h);
        assert_eq!(body["system"][3]["cache_control"], cc_1h);
        let assistant = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 3);
        assert_eq!(assistant[0]["signature"], "sig-1");
        assert_eq!(assistant[1]["data"], "opaque");
        let merged = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(merged[0]["cache_control"], cc_1h);
        assert!(merged[1].get("cache_control").is_none());
        let ref_blocks = merged[0]["content"].as_array().unwrap();
        assert_eq!(ref_blocks.len(), 2);
        assert_eq!(
            ref_blocks[1],
            serde_json::json!({"type": "tool_reference", "tool_name": "mcp__github__issue"})
        );

        // 2. 末尾仅含 thinking 时断点回退且默认输出标准 ephemeral；常驻工具为空时降级防全量 defer
        //    400。
        let thinking_tail = vec![
            Arc::new(LlmMessage::user("solve")),
            tool_call_msg,
            tool_result_with_refs,
            Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::Thinking {
                    thinking: "tail".into(),
                    signature: "sig-tail".into(),
                }],
                name: None,
                reasoning_content: None,
            }),
        ];
        let body_tail = decode_json(
            build_request_body(
                cache_test_config(&thinking, None, LlmCachePolicy::FullConversation),
                &thinking_tail,
                &[],
                &[tool("mcp__github__issue")],
            )
            .unwrap(),
        );
        assert!(body_tail["tools"][0].get("defer_loading").is_none());
        assert!(body_tail["messages"][2]["content"][0]["content"].is_string());
        assert!(
            body_tail["messages"][3]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body_tail["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }
}
