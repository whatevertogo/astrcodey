//! Anthropic Messages SSE event state machine.
//!
//! 将解码后的 SSE 行（`event:`/`data:` 配对在此完成）规范化为
//! [`LlmEvent`]。`Done` 至多发一次的守卫与累积/增量文本去重分别复用
//! [`crate::common::DoneOnce`] 与 [`crate::common::TextDeltaAccumulator`]，
//! 与 OpenAI parser 共享同一实现。

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use astrcode_core::llm::{LlmEvent, LlmTokenUsage, LlmTokenUsageSource, ThinkingBlock};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::mpsc;

use crate::common::{
    DoneOnce, TextDeltaAccumulator, TolerantObject, deserialize_opt_cow, deserialize_opt_object,
    deserialize_opt_u64, extract_raw_error_message, send_event, token_usage_has_value,
};

// ─── 借用 SSE 线缆 DTO（零 Value 树反序列化） ───────────────────────────

#[derive(Default, Deserialize)]
struct AnthropicSseEvent<'a> {
    #[serde(
        default,
        rename = "type",
        borrow,
        deserialize_with = "deserialize_opt_cow"
    )]
    kind: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    index: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    message: Option<AnthropicMessageStart>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    content_block: Option<AnthropicContentBlockWire<'a>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    delta: Option<AnthropicDeltaWire<'a>>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    usage: Option<AnthropicUsageWire>,
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
}

#[derive(Default, Clone, Copy, Deserialize)]
struct AnthropicMessageStart {
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    usage: Option<AnthropicUsageWire>,
}

#[derive(Default, Clone, Copy, Deserialize)]
struct AnthropicUsageWire {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_read_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct AnthropicContentBlockWire<'a> {
    #[serde(
        default,
        rename = "type",
        borrow,
        deserialize_with = "deserialize_opt_cow"
    )]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    input: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    data: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct AnthropicDeltaWire<'a> {
    #[serde(
        default,
        rename = "type",
        borrow,
        deserialize_with = "deserialize_opt_cow"
    )]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    partial_json: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    stop_reason: Option<Cow<'a, str>>,
}

#[derive(Debug, Default)]
pub(crate) struct AnthropicStreamState {
    pub(crate) sink: DoneOnce,
    usage_reported: bool,
    usage: Option<LlmTokenUsage>,
    /// SSE content block index → actual tool call id。
    index_to_call_id: HashMap<u64, String>,
    block_stream_state: HashMap<u64, BlockStreamState>,
    /// 已开始但尚未收到 `content_block_stop` 的 tool call id；流结束时补发完成事件。
    started_tool_call_ids: HashSet<String>,
    saw_tool_call: bool,
}

impl AnthropicStreamState {
    pub(crate) fn has_started_tool_call(&self) -> bool {
        self.saw_tool_call
    }

    /// 流结束时补发未收到 `content_block_stop` 的工具调用完成事件，防止调用方卡死等待。
    pub(crate) fn emit_pending_tool_completions(
        &mut self,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) -> bool {
        for call_id in self.started_tool_call_ids.drain() {
            if !send_event(tx, LlmEvent::ToolCallArgumentsCompleted { call_id }) {
                return false;
            }
        }
        true
    }
}

/// 校验 content_block 事件的 `index` 字段；缺失视为协议违规，告警后由调用方跳过该事件。
fn require_block_index(index: Option<u64>, what: &str) -> Option<u64> {
    if index.is_none() {
        tracing::warn!("Anthropic {what} event missing `index`; skipping event");
    }
    index
}

/// 若 `raw` 为非空 JSON 对象则直接返回其原始文本；空对象 `{}` 或非对象返回 `None`。
fn non_empty_json_object(raw: &RawValue) -> Option<String> {
    let trimmed = raw.get().trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    (!inner.trim().is_empty()).then(|| trimmed.to_owned())
}

#[derive(Debug)]
struct BlockStreamState {
    text: TextDeltaAccumulator,
    thinking: TextDeltaAccumulator,
    is_thinking: bool,
    signature: String,
}

impl Default for BlockStreamState {
    fn default() -> Self {
        Self {
            text: TextDeltaAccumulator::non_retaining(),
            thinking: TextDeltaAccumulator::default(),
            is_thinking: false,
            signature: String::new(),
        }
    }
}

fn emit_block_stream_delta<'a>(
    state: &mut BlockStreamState,
    tx: &mpsc::UnboundedSender<LlmEvent>,
    fragment: Cow<'a, str>,
    is_thinking: bool,
) -> bool {
    let accumulator = if is_thinking {
        &mut state.thinking
    } else {
        &mut state.text
    };
    let Some(incremental) = accumulator.push(fragment) else {
        return true;
    };
    let event = if is_thinking {
        LlmEvent::ThinkingDelta { delta: incremental }
    } else {
        LlmEvent::ContentDelta { delta: incremental }
    };
    send_event(tx, event)
}

fn handle_anthropic_event(
    event_type: &str,
    event: AnthropicSseEvent<'_>,
    tx: &mpsc::UnboundedSender<LlmEvent>,
    state: &mut AnthropicStreamState,
) -> bool {
    match event_type {
        "message_start" => {
            if let Some(usage) = event.message.and_then(|message| message.usage) {
                merge_anthropic_token_usage(&mut state.usage, usage);
            }
            true
        },
        "content_block_start" => {
            let Some(block) = event.content_block else {
                return true;
            };
            match block.kind.as_deref() {
                Some("tool_use") => {
                    let Some(call_id) = block.id else {
                        tracing::warn!(
                            "Anthropic content_block_start tool_use missing `id`; skipping event"
                        );
                        return true;
                    };
                    let name = match block.name {
                        Some(name) => name.into_owned(),
                        None => {
                            tracing::warn!("Anthropic content_block_start tool_use missing `name`");
                            String::new()
                        },
                    };
                    let call_id = call_id.into_owned();
                    if let Some(index) = event.index {
                        state.index_to_call_id.insert(index, call_id.clone());
                    }
                    state.started_tool_call_ids.insert(call_id.clone());
                    state.saw_tool_call = true;
                    let initial_args = block
                        .input
                        .and_then(non_empty_json_object)
                        .unwrap_or_default();
                    send_event(
                        tx,
                        LlmEvent::ToolCallStart {
                            call_id,
                            name,
                            arguments: initial_args,
                        },
                    )
                },
                Some("thinking") => {
                    let Some(index) =
                        require_block_index(event.index, "content_block_start thinking")
                    else {
                        return true;
                    };
                    let block_state = state
                        .block_stream_state
                        .entry(index)
                        .insert_entry(BlockStreamState {
                            is_thinking: true,
                            ..BlockStreamState::default()
                        })
                        .into_mut();
                    if let Some(signature) = block.signature {
                        block_state.signature.push_str(&signature);
                    }
                    if let Some(thinking) = block.thinking {
                        emit_block_stream_delta(block_state, tx, thinking, true)
                    } else {
                        true
                    }
                },
                Some("redacted_thinking") => {
                    let Some(data) = block.data.filter(|s| !s.is_empty()) else {
                        tracing::warn!(
                            "Anthropic content_block_start redacted_thinking missing or empty \
                             `data`; skipping event"
                        );
                        return true;
                    };
                    send_event(
                        tx,
                        LlmEvent::ThinkingBlock {
                            block: ThinkingBlock::RedactedThinking {
                                data: data.into_owned(),
                            },
                        },
                    )
                },
                Some("text") => {
                    let Some(index) = require_block_index(event.index, "content_block_start text")
                    else {
                        return true;
                    };
                    let block_state = state
                        .block_stream_state
                        .entry(index)
                        .insert_entry(BlockStreamState::default())
                        .into_mut();
                    if let Some(text) = block.text {
                        emit_block_stream_delta(block_state, tx, text, false)
                    } else {
                        true
                    }
                },
                _ => true,
            }
        },
        "content_block_delta" => {
            let Some(delta) = event.delta else {
                return true;
            };
            match delta.kind.as_deref() {
                Some("text_delta") => {
                    let Some(index) =
                        require_block_index(event.index, "content_block_delta text_delta")
                    else {
                        return true;
                    };
                    if let Some(text) = delta.text {
                        let block_state = state.block_stream_state.entry(index).or_default();
                        emit_block_stream_delta(block_state, tx, text, false)
                    } else {
                        true
                    }
                },
                Some("thinking_delta") => {
                    let Some(index) =
                        require_block_index(event.index, "content_block_delta thinking_delta")
                    else {
                        return true;
                    };
                    if let Some(thinking) = delta.thinking {
                        let block_state = state.block_stream_state.entry(index).or_default();
                        block_state.is_thinking = true;
                        emit_block_stream_delta(block_state, tx, thinking, true)
                    } else {
                        true
                    }
                },
                Some("signature_delta") => {
                    let Some(index) =
                        require_block_index(event.index, "content_block_delta signature_delta")
                    else {
                        return true;
                    };
                    if let Some(signature) = delta.signature {
                        let block_state = state.block_stream_state.entry(index).or_default();
                        block_state.is_thinking = true;
                        block_state.signature.push_str(&signature);
                    }
                    true
                },
                Some("input_json_delta") => {
                    let Some(index) =
                        require_block_index(event.index, "content_block_delta input_json_delta")
                    else {
                        return true;
                    };
                    let Some(partial) = delta.partial_json else {
                        return true;
                    };
                    let Some(call_id) = state.index_to_call_id.get(&index).cloned() else {
                        tracing::warn!(
                            index,
                            "Anthropic input_json_delta for unknown tool_use block index; \
                             skipping event"
                        );
                        return true;
                    };
                    send_event(
                        tx,
                        LlmEvent::ToolCallDelta {
                            call_id,
                            delta: partial.into_owned(),
                        },
                    )
                },
                _ => true,
            }
        },
        "content_block_stop" => {
            let Some(index) = event.index else {
                tracing::warn!(
                    "Anthropic content_block_stop event missing `index`; tool call completion \
                     deferred to stream end"
                );
                return true;
            };
            if let Some(block_state) = state.block_stream_state.remove(&index)
                && block_state.is_thinking
                && !block_state.signature.is_empty()
                && !send_event(
                    tx,
                    LlmEvent::ThinkingBlock {
                        block: ThinkingBlock::Thinking {
                            thinking: block_state.thinking.into_accumulated(),
                            signature: block_state.signature,
                        },
                    },
                )
            {
                return false;
            }
            if let Some(call_id) = state.index_to_call_id.remove(&index) {
                state.started_tool_call_ids.remove(&call_id);
                return send_event(tx, LlmEvent::ToolCallArgumentsCompleted { call_id });
            }
            true
        },
        "message_delta" => {
            if let Some(usage) = event.usage {
                merge_anthropic_token_usage(&mut state.usage, usage);
            }
            if let Some(stop_reason) = event.delta.and_then(|delta| delta.stop_reason) {
                if !emit_anthropic_token_usage(tx, state) {
                    return false;
                }
                state.sink.emit(tx, stop_reason.into_owned())
            } else {
                true
            }
        },
        "message_stop" => emit_anthropic_token_usage(tx, state) && state.sink.emit(tx, "stop"),
        "error" => {
            state.sink.suppress();
            state.started_tool_call_ids.clear();
            state.index_to_call_id.clear();
            let message = extract_raw_error_message(event.error)
                .unwrap_or_else(|| "unknown Anthropic error".to_string());
            send_event(tx, LlmEvent::Error { message })
        },
        _ => {
            tracing::debug!("Ignoring unknown Anthropic event type: {event_type}");
            true
        },
    }
}

fn merge_anthropic_token_usage(accumulated: &mut Option<LlmTokenUsage>, usage: AnthropicUsageWire) {
    let token_usage = LlmTokenUsage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cache_read_input_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        input_accounting: Some(astrcode_core::llm::LlmInputTokenAccounting::Components),
        output_tokens: usage.output_tokens,
        reasoning_output_tokens: None,
        total_tokens: None,
        source: Some(LlmTokenUsageSource::ProviderUsage),
    };
    if !token_usage_has_value(&token_usage) {
        return;
    }

    let accumulated = accumulated.get_or_insert_with(LlmTokenUsage::default);
    if token_usage.input_tokens.is_some() {
        accumulated.input_tokens = token_usage.input_tokens;
    }
    if token_usage.cached_input_tokens.is_some() {
        accumulated.cached_input_tokens = token_usage.cached_input_tokens;
    }
    if token_usage.cache_creation_input_tokens.is_some() {
        accumulated.cache_creation_input_tokens = token_usage.cache_creation_input_tokens;
    }
    if token_usage.output_tokens.is_some() {
        accumulated.output_tokens = token_usage.output_tokens;
    }
    accumulated.input_accounting = token_usage.input_accounting;
    accumulated.source = token_usage.source;
}

pub(super) fn emit_anthropic_token_usage(
    tx: &mpsc::UnboundedSender<LlmEvent>,
    state: &mut AnthropicStreamState,
) -> bool {
    if state.usage_reported {
        return true;
    }
    let Some(usage) = state.usage.clone() else {
        return true;
    };
    if !send_event(tx, LlmEvent::Usage { usage }) {
        return false;
    }
    state.usage_reported = true;
    true
}

/// 处理单行 SSE 输出。返回 `false` 表示接收端已关闭。
///
/// 跟踪 `event:` 行并在空行或每条 `data:` 派发后清空事件类型（Anthropic SSE 语义）；
/// 当代理省略 `event:` 头时回退读取 JSON 载荷中的 `type` 字段；`[DONE]` 与空 `data:` 行被静默跳过。
pub(crate) fn process_sse_line(
    line: &str,
    tx: &mpsc::UnboundedSender<LlmEvent>,
    state: &mut AnthropicStreamState,
    current_event_type: &mut String,
    has_data_line: &mut bool,
) -> bool {
    if line.trim().is_empty() {
        current_event_type.clear();
        return true;
    }

    // event: 行
    if let Some(ev_type) = line.strip_prefix("event:") {
        current_event_type.clear();
        current_event_type.push_str(ev_type.trim());
        return true;
    }

    // data: 行
    let Some(data) = line.strip_prefix("data:") else {
        return true;
    };
    *has_data_line = true;
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        current_event_type.clear();
        return true;
    }

    if tx.is_closed() {
        current_event_type.clear();
        return false;
    }

    match serde_json::from_str::<TolerantObject<AnthropicSseEvent<'_>>>(data) {
        Ok(TolerantObject(event)) => {
            let mut event = event.unwrap_or_default();
            let payload_kind = event.kind.take();
            let event_type = if current_event_type.is_empty() {
                payload_kind.as_deref().unwrap_or("")
            } else {
                current_event_type.as_str()
            };
            if !handle_anthropic_event(event_type, event, tx, state) {
                current_event_type.clear();
                return false;
            }
        },
        Err(error) => {
            tracing::warn!(
                "Failed to parse Anthropic SSE data (event type: {:?}): {} bytes, preview: {:?}: \
                 {error}",
                current_event_type,
                data.len(),
                astrcode_core::types::utf8_prefix(data, 80)
            );
        },
    }
    current_event_type.clear();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle_json(
        event_type: &str,
        value: &serde_json::Value,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        state: &mut AnthropicStreamState,
    ) -> bool {
        let raw = serde_json::to_string(value).unwrap();
        let parsed: AnthropicSseEvent<'_> = serde_json::from_str(&raw).unwrap();
        handle_anthropic_event(event_type, parsed, tx, state)
    }

    #[test]
    fn process_sse_line_resets_event_type_after_each_data_line() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let mut current_event_type = String::new();
        let mut has_data_line = false;

        assert!(process_sse_line(
            "event: content_block_start",
            &tx,
            &mut state,
            &mut current_event_type,
            &mut has_data_line,
        ));
        assert_eq!(current_event_type, "content_block_start");

        // 第一条 data: 以记录的 event_type 派发，随后清空。
        assert!(process_sse_line(
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            &tx,
            &mut state,
            &mut current_event_type,
            &mut has_data_line,
        ));
        assert_eq!(current_event_type, "");

        // 空行被忽略。
        assert!(process_sse_line(
            "",
            &tx,
            &mut state,
            &mut current_event_type,
            &mut has_data_line,
        ));

        // 没有 event: 前导的下一条 data: 回退读取 JSON 内的 type 字段并派发。
        assert!(process_sse_line(
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            &tx,
            &mut state,
            &mut current_event_type,
            &mut has_data_line,
        ));
        assert_eq!(current_event_type, "");
        assert!(has_data_line);
    }

    #[test]
    fn process_sse_line_falls_back_to_payload_type_and_resets_stale_event_headers() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let mut ev = String::new();
        let mut has_data = false;

        let lines = [
            // 1. 代理省略 event: 头时，按 JSON 内 type 字段派发
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
            // 2. 孤立 event: error 后跟空行，必须清空，不能污染后续帧
            "event: error",
            "",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}}"#,
            // 3. event: ping 后跟空 data: 或 [DONE]，同样必须清空
            "event: ping",
            "data:",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"!"}}"#,
            "event: error",
            "data: [DONE]",
            r#"data: {"type":"message_stop"}"#,
        ];
        for line in lines {
            assert!(process_sse_line(
                line,
                &tx,
                &mut state,
                &mut ev,
                &mut has_data
            ));
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ContentDelta { delta: d1 },
                LlmEvent::ContentDelta { delta: d2 },
                LlmEvent::ContentDelta { delta: d3 },
                LlmEvent::Done { finish_reason },
            ] if d1 == "hello" && d2 == " world" && d3 == "!" && finish_reason == "stop"
        ));
    }

    #[test]
    fn orphan_input_json_delta_is_skipped_without_synthetic_call_id() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let delta = serde_json::json!({
            "index": 3,
            "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.rs\"}"}
        });
        assert!(handle_json("content_block_delta", &delta, &tx, &mut state));
        assert!(
            rx.try_recv().is_err(),
            "未映射的 tool_use index 不应伪造 call_id 发送孤儿增量"
        );
    }

    #[test]
    fn message_usage_merges_start_input_with_final_delta_output_before_done() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let start = serde_json::json!({
            "message": {"usage": {
                "input_tokens": 100,
                "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 7,
                "output_tokens": 1
            }}
        });
        assert!(handle_json("message_start", &start, &tx, &mut state));
        assert!(handle_json(
            "message_delta",
            &serde_json::json!({
                "usage": {"output_tokens": 10},
                "delta": {"stop_reason": null}
            }),
            &tx,
            &mut state,
        ));
        assert!(rx.try_recv().is_err());
        assert!(handle_json(
            "message_delta",
            &serde_json::json!({
                "usage": {"output_tokens": 20},
                "delta": {"stop_reason": "end_turn"}
            }),
            &tx,
            &mut state,
        ));

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::Usage { usage },
                LlmEvent::Done { finish_reason }
            ] if usage.input_tokens == Some(100)
                && usage.cached_input_tokens == Some(40)
                && usage.cache_creation_input_tokens == Some(7)
                && usage.input_accounting
                    == Some(astrcode_core::llm::LlmInputTokenAccounting::Components)
                && usage.output_tokens == Some(20)
                && usage.reasoning_output_tokens.is_none()
                && usage.total_tokens.is_none()
                && usage.source == Some(LlmTokenUsageSource::ProviderUsage)
                && finish_reason == "end_turn"
        ));
    }

    #[test]
    fn thinking_start_plus_cumulative_delta_does_not_duplicate() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let start = serde_json::json!({
            "index": 0,
            "content_block": {"type": "thinking", "thinking": "The"}
        });
        assert!(handle_json("content_block_start", &start, &tx, &mut state));

        let delta = serde_json::json!({
            "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "The user"}
        });
        assert!(handle_json("content_block_delta", &delta, &tx, &mut state));

        let thinking: String = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                LlmEvent::ThinkingDelta { delta } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "The user");
    }

    #[test]
    fn content_block_delta_missing_index_is_skipped() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let delta = serde_json::json!({
            "delta": {"type": "text_delta", "text": "hi"}
        });
        assert!(handle_json("content_block_delta", &delta, &tx, &mut state));
        assert!(rx.try_recv().is_err(), "缺 index 的增量不应落入默认块");
    }

    #[test]
    fn tool_use_start_missing_id_is_skipped() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let start = serde_json::json!({
            "index": 0,
            "content_block": {"type": "tool_use", "name": "read", "input": {}}
        });
        assert!(handle_json("content_block_start", &start, &tx, &mut state));
        assert!(rx.try_recv().is_err());
        assert!(state.started_tool_call_ids.is_empty());
        assert!(!state.has_started_tool_call());
    }

    #[test]
    fn tool_call_without_stop_is_completed_at_stream_end() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let start = serde_json::json!({
            "index": 0,
            "content_block": {"type": "tool_use", "id": "call_1", "name": "read", "input": {}}
        });
        assert!(handle_json("content_block_start", &start, &tx, &mut state));
        assert!(rx.try_recv().is_ok(), "ToolCallStart 应已发送");
        assert!(state.has_started_tool_call());

        assert!(state.emit_pending_tool_completions(&tx));
        let completed: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| matches!(event, LlmEvent::ToolCallArgumentsCompleted { .. }))
            .collect();
        assert!(completed.iter().any(
            |event| matches!(event, LlmEvent::ToolCallArgumentsCompleted { call_id } if call_id == "call_1")
        ));
    }

    #[test]
    fn content_block_stop_removes_tool_call_from_pending() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let start = serde_json::json!({
            "index": 0,
            "content_block": {"type": "tool_use", "id": "call_1", "name": "read"}
        });
        assert!(handle_json("content_block_start", &start, &tx, &mut state));
        let stop = serde_json::json!({"index": 0});
        assert!(handle_json("content_block_stop", &stop, &tx, &mut state));
        let completed: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| matches!(event, LlmEvent::ToolCallArgumentsCompleted { .. }))
            .collect();
        assert!(completed.iter().any(
            |event| matches!(event, LlmEvent::ToolCallArgumentsCompleted { call_id } if call_id == "call_1")
        ));

        assert!(state.emit_pending_tool_completions(&tx));
        assert!(
            rx.try_recv().is_err(),
            "已收到 stop 的工具调用不应在流结束时重复补发"
        );
    }

    #[test]
    fn error_event_suppresses_done_and_clears_pending_tool_calls() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();

        let start = serde_json::json!({
            "index": 0,
            "content_block": {"type": "tool_use", "id": "call_err", "name": "read"}
        });
        assert!(handle_json("content_block_start", &start, &tx, &mut state));
        let err = serde_json::json!({"error": {"message": "overloaded"}});
        assert!(handle_json("error", &err, &tx, &mut state));
        assert!(state.sink.sent());

        assert!(state.emit_pending_tool_completions(&tx));
        assert!(handle_json(
            "message_stop",
            &serde_json::json!({}),
            &tx,
            &mut state,
        ));

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ToolCallStart { call_id, .. },
                LlmEvent::Error { message }
            ] if call_id == "call_err" && message == "overloaded"
        ));
    }

    #[test]
    fn thinking_block_emits_deltas_signed_block_and_redacted_thinking() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let frames = [
            (
                "content_block_start",
                serde_json::json!({"index": 0, "content_block": {"type": "thinking", "thinking": "Plan: "}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"index": 0, "delta": {"type": "thinking_delta", "thinking": "inspect"}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"index": 0, "delta": {"type": "signature_delta", "signature": "sig-1"}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"index": 0, "delta": {"type": "signature_delta", "signature": "-2"}}),
            ),
            ("content_block_stop", serde_json::json!({"index": 0})),
            (
                "content_block_start",
                serde_json::json!({"index": 1, "content_block": {"type": "thinking", "thinking": "unsigned"}}),
            ),
            ("content_block_stop", serde_json::json!({"index": 1})),
            (
                "content_block_start",
                serde_json::json!({"index": 2, "content_block": {"type": "redacted_thinking", "data": "opaque"}}),
            ),
        ];
        for (kind, payload) in &frames {
            assert!(handle_json(kind, payload, &tx, &mut state));
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let blocks: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                LlmEvent::ThinkingBlock { block } => Some(block.clone()),
                _ => None,
            })
            .collect();
        let deltas: String = events
            .iter()
            .filter_map(|e| match e {
                LlmEvent::ThinkingDelta { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            blocks,
            vec![
                ThinkingBlock::Thinking {
                    thinking: "Plan: inspect".into(),
                    signature: "sig-1-2".into(),
                },
                ThinkingBlock::RedactedThinking {
                    data: "opaque".into(),
                },
            ]
        );
        assert_eq!(deltas, "Plan: inspectunsigned");
    }

    #[test]
    fn typed_parser_handles_escaped_text_non_empty_input_and_non_object_error() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let mut ev = String::new();
        let mut has_data = false;

        let lines = [
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hello\n\"world\""}}"#,
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" \u4e2d\u6587"}}"#,
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_obj","name":"read","input":{"path":"a.rs"}}}"#,
            "event: content_block_delta",
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"extra\":\"x\"}"}}"#,
            "event: error",
            r#"data: {"type":"error","error":"string_error_shape"}"#,
        ];
        for line in lines {
            assert!(process_sse_line(
                line,
                &tx,
                &mut state,
                &mut ev,
                &mut has_data
            ));
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ContentDelta { delta: d1 },
                LlmEvent::ContentDelta { delta: d2 },
                LlmEvent::ToolCallStart { call_id, name, arguments },
                LlmEvent::ToolCallDelta { call_id: d_call_id, delta: d_args },
                LlmEvent::Error { message },
            ] if d1 == "hello\n\"world\""
                && d2 == " 中文"
                && call_id == "call_obj"
                && name == "read"
                && arguments == r#"{"path":"a.rs"}"#
                && d_call_id == "call_obj"
                && d_args == r#"{"extra":"x"}"#
                && message == "unknown Anthropic error"
        ));
    }

    #[test]
    fn typed_parser_tolerates_proxy_type_quirks_without_losing_errors_or_stop_reason() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        let mut ev = String::new();
        let mut has_data = false;

        let lines = [
            // 1. 非整数 index（-1）的 tool_use 仍发出 ToolCallStart
            "event: content_block_start",
            r#"data: {"type":"content_block_start","index":-1,"content_block":{"type":"tool_use","id":"call_neg","name":"read"}}"#,
            // 2. 含浮点 output_tokens 的 message_delta 仍保留 stop_reason
            "event: message_delta",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15.0}}"#,
        ];
        for line in lines {
            assert!(process_sse_line(
                line,
                &tx,
                &mut state,
                &mut ev,
                &mut has_data
            ));
        }

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ToolCallStart { call_id, name, .. },
                LlmEvent::Done { finish_reason },
            ] if call_id == "call_neg" && name == "read" && finish_reason == "tool_use"
        ));

        // 3. 带顶层字符串 message 及非对象 usage 的 error 帧必须上报 Error 并封存 Done
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        assert!(process_sse_line(
            "event: error",
            &tx,
            &mut state,
            &mut ev,
            &mut has_data
        ));
        assert!(process_sse_line(
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"message":"Overloaded","usage":"none"}"#,
            &tx,
            &mut state,
            &mut ev,
            &mut has_data,
        ));
        assert!(state.sink.sent());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Error { message }] if message == "Overloaded"
        ));

        // 4. 顶层非对象合法 JSON 的 error 帧同样封存 Done 并上报兜底错误
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = AnthropicStreamState::default();
        assert!(process_sse_line(
            "event: error",
            &tx,
            &mut state,
            &mut ev,
            &mut has_data
        ));
        assert!(process_sse_line(
            r#"data: "overloaded""#,
            &tx,
            &mut state,
            &mut ev,
            &mut has_data,
        ));
        assert!(state.sink.sent());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Error { message }] if message == "unknown Anthropic error"
        ));
    }
}
