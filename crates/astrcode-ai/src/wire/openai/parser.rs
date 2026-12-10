//! OpenAI-compatible SSE parsing and event accumulation.

use std::{borrow::Cow, collections::BTreeMap};

use astrcode_core::llm::{LlmEvent, LlmTokenUsage, LlmTokenUsageSource};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::mpsc;

use super::OpenAiApiMode;
use crate::{
    common::{
        DoneOnce, OneOrMany, TextDeltaAccumulator, TolerantObject, decode_raw_json_str,
        deserialize_opt_cow, deserialize_opt_object, deserialize_opt_u64,
        extract_raw_error_message, is_present_raw, send_event, token_usage_has_value,
    },
    stream_decoder::{clean_json_fragment, clean_json_fragment_cow},
};

// ─── 借用 SSE 线缆 DTO（零 Value 树反序列化） ───────────────────────────

#[derive(Default, Clone, Copy, Deserialize)]
struct CachedTokensDetails {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cached_tokens: Option<u64>,
}

#[derive(Default, Clone, Copy, Deserialize)]
struct ReasoningTokensDetails {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    reasoning_tokens: Option<u64>,
}

#[derive(Default, Clone, Copy, Deserialize)]
struct OpenAiUsageWire {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    prompt_tokens_details: Option<CachedTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    input_tokens_details: Option<CachedTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    completion_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    completion_tokens_details: Option<ReasoningTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    output_tokens_details: Option<ReasoningTokensDetails>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    total_tokens: Option<u64>,
}

impl OpenAiUsageWire {
    fn into_token_usage(self) -> Option<LlmTokenUsage> {
        let usage = LlmTokenUsage {
            input_tokens: self.prompt_tokens.or(self.input_tokens),
            cached_input_tokens: self
                .prompt_tokens_details
                .and_then(|d| d.cached_tokens)
                .or_else(|| self.input_tokens_details.and_then(|d| d.cached_tokens)),
            cache_creation_input_tokens: None,
            input_accounting: Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive),
            output_tokens: self.completion_tokens.or(self.output_tokens),
            reasoning_output_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens)
                .or_else(|| self.output_tokens_details.and_then(|d| d.reasoning_tokens)),
            total_tokens: self.total_tokens,
            source: Some(LlmTokenUsageSource::ProviderUsage),
        };
        token_usage_has_value(&usage).then_some(usage)
    }
}

#[derive(Deserialize)]
struct ResponseEnvelopeWire<'a> {
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    usage: Option<OpenAiUsageWire>,
}

#[derive(Deserialize)]
struct ChatCompletionChunk<'a> {
    #[serde(
        default,
        rename = "type",
        borrow,
        deserialize_with = "deserialize_opt_cow"
    )]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    message: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    response: Option<ResponseEnvelopeWire<'a>>,
    #[serde(default, borrow)]
    choices: OneOrMany<ChatChoice<'a>>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    usage: Option<OpenAiUsageWire>,
}

#[derive(Deserialize)]
struct ChatChoice<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    delta: Option<ChatDelta<'a>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ReasoningDetail<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    text: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ChatFunctionDelta<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ChatToolCallDelta<'a> {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    index: Option<u64>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    function: Option<ChatFunctionDelta<'a>>,
}

#[derive(Deserialize)]
struct ChatDelta<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    content: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    reasoning: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning_details: OneOrMany<ReasoningDetail<'a>>,
    #[serde(default, borrow)]
    tool_calls: OneOrMany<ChatToolCallDelta<'a>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    function_call: Option<ChatFunctionDelta<'a>>,
}

#[derive(Deserialize)]
struct ResponsesOutputItem<'a> {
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
    call_id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ResponsesStreamEvent<'a> {
    #[serde(
        default,
        rename = "type",
        borrow,
        deserialize_with = "deserialize_opt_cow"
    )]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    message: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    response: Option<ResponseEnvelopeWire<'a>>,
    #[serde(default, deserialize_with = "deserialize_opt_object")]
    usage: Option<OpenAiUsageWire>,
    #[serde(default, borrow)]
    delta: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_object")]
    item: Option<ResponsesOutputItem<'a>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    item_id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    call_id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    arguments: Option<&'a RawValue>,
}

// ─── StandardAccumulator ────────────────────────────────────────────────

#[derive(Debug, Default)]
struct PartialToolCall {
    call_id: Option<String>,
    emitted_call_id: Option<String>,
    name: Option<String>,
    started: bool,
    completed: bool,
    arguments_delta_seen: bool,
    pending_arguments: String,
}

impl PartialToolCall {
    fn resolved_call_id(&self, fallback: impl FnOnce() -> String) -> String {
        self.emitted_call_id
            .clone()
            .or_else(|| self.call_id.clone())
            .unwrap_or_else(fallback)
    }

    fn try_start(
        &mut self,
        fallback: impl FnOnce() -> String,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        saw_tool_call: &mut bool,
    ) -> Option<&str> {
        if self.started {
            return self.emitted_call_id.as_deref();
        }
        let name = self.name.clone()?;
        let call_id = self.resolved_call_id(fallback);
        self.started = true;
        *saw_tool_call = true;
        send_event(
            tx,
            LlmEvent::ToolCallStart {
                call_id: call_id.clone(),
                name,
                arguments: String::new(),
            },
        );
        if !self.pending_arguments.is_empty() {
            let delta = std::mem::take(&mut self.pending_arguments);
            send_event(
                tx,
                LlmEvent::ToolCallDelta {
                    call_id: call_id.clone(),
                    delta,
                },
            );
        }
        Some(self.emitted_call_id.insert(call_id).as_str())
    }

    fn push_arguments(
        &mut self,
        fallback: impl FnOnce() -> String,
        arguments: String,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        if arguments.is_empty() {
            return;
        }
        if self.started {
            send_event(
                tx,
                LlmEvent::ToolCallDelta {
                    call_id: self.resolved_call_id(fallback),
                    delta: arguments,
                },
            );
        } else {
            self.pending_arguments.push_str(&arguments);
        }
    }

    fn complete_if_started(
        &mut self,
        fallback: impl FnOnce() -> String,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) -> bool {
        if !self.started || self.completed {
            return true;
        }
        let call_id = self.resolved_call_id(fallback);
        if !call_id.is_empty() && !send_event(tx, LlmEvent::ToolCallArgumentsCompleted { call_id })
        {
            return false;
        }
        self.completed = true;
        true
    }
}

/// 标准 OpenAI 格式的流累积器。
pub(crate) struct StandardAccumulator {
    text: TextDeltaAccumulator,
    tool_calls: BTreeMap<u64, PartialToolCall>,
    response_tool_items: BTreeMap<String, PartialToolCall>,
    done: DoneOnce,
    finish_reason: Option<String>,
    cache_usage_reported: bool,
    /// 累计的 reasoning 文本，用于 diff 提取增量。
    reasoning_accumulated: TextDeltaAccumulator,
    saw_tool_call: bool,
}

impl Default for StandardAccumulator {
    fn default() -> Self {
        Self {
            text: TextDeltaAccumulator::non_retaining(),
            tool_calls: BTreeMap::new(),
            response_tool_items: BTreeMap::new(),
            done: DoneOnce::default(),
            finish_reason: None,
            cache_usage_reported: false,
            reasoning_accumulated: TextDeltaAccumulator::non_retaining(),
            saw_tool_call: false,
        }
    }
}

impl StandardAccumulator {
    pub(crate) fn has_started_tool_call(&self) -> bool {
        self.saw_tool_call
    }

    fn with_response_tool_item<R>(
        &mut self,
        item_id: &str,
        f: impl FnOnce(&mut PartialToolCall, &mut bool) -> R,
    ) -> R {
        if let Some(partial) = self.response_tool_items.get_mut(item_id) {
            return f(partial, &mut self.saw_tool_call);
        }
        let partial = self
            .response_tool_items
            .entry(item_id.to_string())
            .or_default();
        f(partial, &mut self.saw_tool_call)
    }

    fn ingest_tool_call_like_delta(
        &mut self,
        index: u64,
        id: Option<Cow<'_, str>>,
        fallback_id: Option<&str>,
        function: ChatFunctionDelta<'_>,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        let partial = self.tool_calls.entry(index).or_default();
        if let Some(id) = id {
            partial.call_id = Some(id.into_owned());
        } else if partial.call_id.is_none()
            && let Some(fallback_id) = fallback_id
        {
            partial.call_id = Some(fallback_id.to_string());
        }
        if let Some(name) = function.name {
            partial.name = Some(name.into_owned());
        }

        let arguments = function.arguments.and_then(raw_argument_fragment);
        partial.try_start(|| index.to_string(), tx, &mut self.saw_tool_call);
        if let Some(arguments) = arguments {
            partial.push_arguments(|| index.to_string(), arguments, tx);
        }
    }

    fn report_usage_once(
        &mut self,
        usage: Option<OpenAiUsageWire>,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        if !self.cache_usage_reported
            && let Some(usage) = usage.and_then(OpenAiUsageWire::into_token_usage)
        {
            send_event(tx, LlmEvent::Usage { usage });
            self.cache_usage_reported = true;
        }
    }

    fn ingest_chat_completion(
        &mut self,
        chunk: ChatCompletionChunk<'_>,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        let usage = chunk
            .usage
            .or_else(|| chunk.response.as_ref().and_then(|r| r.usage));
        self.report_usage_once(usage, tx);
        for choice in chunk.choices {
            if let Some(delta) = choice.delta {
                if let Some(content) = delta.content
                    && let Some(incremental) = self.text.push(content)
                {
                    send_event(tx, LlmEvent::ContentDelta { delta: incremental });
                }
                if let Some(reasoning) = delta
                    .reasoning_content
                    .or(delta.reasoning)
                    .or(delta.thinking)
                    && let Some(incremental) = self.reasoning_accumulated.push(reasoning)
                {
                    send_event(tx, LlmEvent::ThinkingDelta { delta: incremental });
                }
                // Some providers emit cumulative reasoning_details[].text.
                let mut texts = delta.reasoning_details.into_iter().filter_map(|d| d.text);
                if let Some(first) = texts.next() {
                    let combined = match texts.next() {
                        None => first,
                        Some(second) => {
                            let mut joined = String::with_capacity(first.len() + second.len());
                            joined.push_str(&first);
                            joined.push_str(&second);
                            for next in texts {
                                joined.push_str(&next);
                            }
                            Cow::Owned(joined)
                        },
                    };
                    if let Some(incremental) = self.reasoning_accumulated.push(combined) {
                        send_event(tx, LlmEvent::ThinkingDelta { delta: incremental });
                    }
                }
                for tc in delta.tool_calls {
                    if let Some(function) = tc.function {
                        let idx = tc.index.unwrap_or(0);
                        self.ingest_tool_call_like_delta(idx, tc.id, None, function, tx);
                    }
                }
                if let Some(function_call) = delta.function_call {
                    self.ingest_tool_call_like_delta(
                        0,
                        None,
                        Some("function_call"),
                        function_call,
                        tx,
                    );
                }
            }
            if let Some(finish) = choice.finish_reason {
                self.finish_reason = Some(finish.into_owned());
            }
        }
    }

    fn ingest_responses(
        &mut self,
        event: ResponsesStreamEvent<'_>,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        let usage = event
            .usage
            .or_else(|| event.response.as_ref().and_then(|r| r.usage));
        self.report_usage_once(usage, tx);
        let Some(event_type) = event.kind.as_deref() else {
            return;
        };
        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = event.delta.and_then(decode_raw_json_str)
                    && let Some(incremental) = self.text.push(delta)
                {
                    send_event(tx, LlmEvent::ContentDelta { delta: incremental });
                }
            },
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.delta.and_then(decode_raw_json_str)
                    && let Some(incremental) = self.reasoning_accumulated.push(delta)
                {
                    send_event(tx, LlmEvent::ThinkingDelta { delta: incremental });
                }
            },
            "response.output_item.added" => {
                let Some(item) = event.item else {
                    return;
                };
                if item.kind.as_deref() != Some("function_call") {
                    return;
                }
                let Some(item_id) = item.id.or(event.item_id) else {
                    tracing::warn!(
                        "OpenAI Responses output_item.added function_call missing item id; \
                         skipping event"
                    );
                    return;
                };
                let call_id = item
                    .call_id
                    .map(Cow::into_owned)
                    .unwrap_or_else(|| item_id.as_ref().to_owned());
                let name = match item.name {
                    Some(name) => name.into_owned(),
                    None => {
                        tracing::warn!(
                            "OpenAI Responses output_item.added function_call missing `name`"
                        );
                        String::new()
                    },
                };
                let item_arguments = item.arguments.and_then(raw_argument_fragment);
                let item_id_ref = item_id.as_ref();
                self.with_response_tool_item(item_id_ref, |partial, saw_tool_call| {
                    partial.call_id = Some(call_id);
                    partial.name = Some(name);
                    if let Some(call_id) =
                        partial.try_start(|| item_id_ref.to_string(), tx, saw_tool_call)
                        && let Some(arguments) = item_arguments
                        && !arguments.is_empty()
                    {
                        let call_id = call_id.to_string();
                        partial.arguments_delta_seen = true;
                        send_event(
                            tx,
                            LlmEvent::ToolCallDelta {
                                call_id,
                                delta: arguments,
                            },
                        );
                    }
                });
            },
            "response.function_call_arguments.delta" => {
                let Some(item_id) = event.item_id.as_deref().filter(|id| !id.is_empty()) else {
                    tracing::warn!(
                        "OpenAI Responses function_call_arguments.delta missing `item_id`; \
                         skipping event"
                    );
                    return;
                };
                if let Some(delta) = event.delta.and_then(raw_argument_fragment) {
                    if delta.is_empty() {
                        return;
                    }
                    self.with_response_tool_item(item_id, |partial, _| {
                        partial.arguments_delta_seen = true;
                        partial.push_arguments(|| item_id.to_string(), delta, tx);
                    });
                }
            },
            "response.function_call_arguments.done" => {
                let Some(item_id) = event.item_id.as_deref().filter(|id| !id.is_empty()) else {
                    tracing::warn!(
                        "OpenAI Responses function_call_arguments.done missing `item_id`; \
                         skipping event"
                    );
                    return;
                };
                let call_id_override = event.call_id;
                let name_override = event.name;
                let done_arguments = event.arguments;
                self.with_response_tool_item(item_id, |partial, saw_tool_call| {
                    if let Some(call_id) = call_id_override {
                        partial.call_id = Some(call_id.into_owned());
                    }
                    if let Some(name) = name_override {
                        partial.name = Some(name.into_owned());
                    }
                    let call_id = partial
                        .try_start(|| item_id.to_string(), tx, saw_tool_call)
                        .map(str::to_owned)
                        .unwrap_or_else(|| partial.resolved_call_id(|| item_id.to_string()));
                    if !partial.arguments_delta_seen
                        && let Some(arguments) = done_arguments.and_then(raw_argument_fragment)
                        && !arguments.is_empty()
                    {
                        send_event(
                            tx,
                            LlmEvent::ToolCallDelta {
                                call_id: call_id.clone(),
                                delta: arguments,
                            },
                        );
                    }
                    partial.completed = true;
                    send_event(tx, LlmEvent::ToolCallArgumentsCompleted { call_id });
                });
            },
            "response.completed" if !self.done.sent() => {
                self.emit_pending_tool_completions(tx);
                self.done.emit(tx, "stop");
            },
            _ => {
                tracing::debug!("Ignoring unknown OpenAI Responses event type: {event_type}");
            },
        }
    }

    pub(crate) fn done_sent(&self) -> bool {
        self.done.sent()
    }

    fn emit_pending_tool_completions(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>) {
        for (index, partial) in &mut self.tool_calls {
            if !partial.complete_if_started(|| index.to_string(), tx) {
                return;
            }
        }
        for (item_id, partial) in &mut self.response_tool_items {
            if !partial.complete_if_started(|| item_id.clone(), tx) {
                return;
            }
        }
    }
}

// ─── SSE 行处理 ─────────────────────────────────────────────────────────

pub(crate) fn process_sse_line(
    line: &str,
    accumulator: &mut StandardAccumulator,
    api_mode: OpenAiApiMode,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(after_prefix) = trimmed.strip_prefix("data:") else {
        return;
    };
    let data = after_prefix.trim_start();
    if data == "[DONE]" {
        emit_done_once(accumulator, tx);
        return;
    }

    process_sse_data(data, accumulator, api_mode, tx);
}

pub(crate) fn emit_done_once(
    accumulator: &mut StandardAccumulator,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) {
    if accumulator.done.sent() {
        return;
    }
    accumulator.emit_pending_tool_completions(tx);
    let finish_reason = accumulator
        .finish_reason
        .take()
        .unwrap_or_else(|| "stop".to_string());
    accumulator.done.emit(tx, finish_reason);
}

fn process_sse_data(
    data: &str,
    accumulator: &mut StandardAccumulator,
    api_mode: OpenAiApiMode,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) {
    if try_ingest_sse_data(data, accumulator, api_mode, tx) {
        return;
    }

    if let Cow::Owned(cleaned) = clean_json_fragment(data)
        && try_ingest_sse_data(&cleaned, accumulator, api_mode, tx)
    {
        return;
    }

    let api_mode_name = match api_mode {
        OpenAiApiMode::ChatCompletions => "Chat Completions",
        OpenAiApiMode::Responses => "Responses",
    };
    tracing::warn!(
        "Failed to parse {} SSE data: {} bytes, preview: {:?}",
        api_mode_name,
        data.len(),
        astrcode_core::types::utf8_prefix(data, 80)
    );
}

fn try_ingest_sse_data(
    data: &str,
    accumulator: &mut StandardAccumulator,
    api_mode: OpenAiApiMode,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) -> bool {
    match api_mode {
        OpenAiApiMode::ChatCompletions => {
            let Ok(TolerantObject(chunk)) =
                serde_json::from_str::<TolerantObject<ChatCompletionChunk<'_>>>(data)
            else {
                return false;
            };
            let Some(chunk) = chunk else {
                return true;
            };
            if !emit_stream_error(
                chunk.kind.as_deref(),
                chunk.error,
                chunk.response.as_ref().and_then(|r| r.error),
                chunk.message.as_deref(),
                data,
                accumulator,
                tx,
            ) {
                accumulator.ingest_chat_completion(chunk, tx);
            }
            true
        },
        OpenAiApiMode::Responses => {
            let Ok(TolerantObject(event)) =
                serde_json::from_str::<TolerantObject<ResponsesStreamEvent<'_>>>(data)
            else {
                return false;
            };
            let Some(event) = event else {
                return true;
            };
            if !emit_stream_error(
                event.kind.as_deref(),
                event.error,
                event.response.as_ref().and_then(|r| r.error),
                event.message.as_deref(),
                data,
                accumulator,
                tx,
            ) {
                accumulator.ingest_responses(event, tx);
            }
            true
        },
    }
}

// ─── 辅助函数 ──────────────────────────────────────────────────────────

fn emit_stream_error(
    kind: Option<&str>,
    error: Option<&RawValue>,
    response_error: Option<&RawValue>,
    message: Option<&str>,
    raw_data: &str,
    accumulator: &mut StandardAccumulator,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) -> bool {
    let is_error = is_present_raw(error)
        || is_present_raw(response_error)
        || matches!(kind, Some("error" | "response.failed"));
    if !is_error {
        return false;
    }

    let resolved = extract_raw_error_message(error)
        .or_else(|| extract_raw_error_message(response_error))
        .or_else(|| message.map(str::to_owned))
        .or_else(|| error.and_then(decode_raw_json_str).map(Cow::into_owned))
        .unwrap_or_else(|| raw_data.to_owned());

    accumulator.done.suppress();
    send_event(tx, LlmEvent::Error { message: resolved });
    true
}

fn raw_argument_fragment(raw: &RawValue) -> Option<String> {
    let text = raw.get().trim();
    if text == "null" {
        return None;
    }
    if let Some(decoded) = decode_raw_json_str(raw) {
        return Some(clean_json_fragment_cow(decoded).into_owned());
    }
    // 兼容极少数直接返回 JSON 对象/数组作为 arguments 的代理，保持紧凑序列化。
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| serde_json::to_string(&value).ok())
}

#[cfg(test)]
mod fixture_tests {
    use super::*;

    fn parse_fixture(api_mode: OpenAiApiMode, fixture: &str) -> Vec<LlmEvent> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut accumulator = StandardAccumulator::default();
        for line in fixture.lines() {
            process_sse_line(line, &mut accumulator, api_mode, &tx);
        }
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn openai_compatible_chat_fixture_streams_tool_call() {
        let events = parse_fixture(
            OpenAiApiMode::ChatCompletions,
            include_str!("../../../tests/fixtures/openai_compatible_tool_call.sse"),
        );

        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ContentDelta { delta },
                LlmEvent::ToolCallStart { call_id, name, .. },
                LlmEvent::ToolCallDelta { call_id: delta_call_id, delta: first_delta },
                LlmEvent::ToolCallDelta { call_id: second_delta_call_id, delta: second_delta },
                LlmEvent::ToolCallArgumentsCompleted { call_id: completed_call_id },
                LlmEvent::Done { finish_reason },
            ]
            if delta == "I will inspect it."
                && call_id == "call_read"
                && name == "read"
                && delta_call_id == "call_read"
                && first_delta == "{\"path\""
                && second_delta_call_id == "call_read"
                && second_delta == ":\"Cargo.toml\"}"
                && completed_call_id == "call_read"
                && finish_reason == "tool_calls"
        ));
    }

    #[test]
    fn qwen_chat_fixture_streams_reasoning_alias() {
        let events = parse_fixture(
            OpenAiApiMode::ChatCompletions,
            include_str!("../../../tests/fixtures/qwen_reasoning_chat.sse"),
        );

        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ThinkingDelta { delta: thinking },
                LlmEvent::ContentDelta { delta: content },
                LlmEvent::Done { finish_reason },
            ]
            if thinking == "先看上下文。"
                && content == "可以这样做。"
                && finish_reason == "stop"
        ));
    }

    #[test]
    fn ark_responses_fixture_streams_tool_call_and_usage() {
        let events = parse_fixture(
            OpenAiApiMode::Responses,
            include_str!("../../../tests/fixtures/ark_responses_tool_call.sse"),
        );

        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ContentDelta { delta },
                LlmEvent::ToolCallStart { call_id, name, .. },
                LlmEvent::ToolCallDelta { call_id: delta_call_id, delta: arguments_delta },
                LlmEvent::ToolCallArgumentsCompleted { call_id: completed_call_id },
                LlmEvent::Usage { usage },
                LlmEvent::Done { finish_reason },
            ]
            if delta == "我来读文件。"
                && call_id == "call_1"
                && name == "read"
                && delta_call_id == "call_1"
                && arguments_delta == "{\"path\""
                && completed_call_id == "call_1"
                && usage.input_tokens == Some(10)
                && usage.output_tokens == Some(5)
                && usage.total_tokens == Some(15)
                && finish_reason == "stop"
        ));
    }
}

/// 直接针对 [`StandardAccumulator`] / [`process_sse_line`] 的单元测试。
///
/// 这些场景覆盖 fixture（端到端 SSE）之外的累积语义：usage 与 done 的先后顺序、
/// 迟到的 tool-call id、reasoning 别名、累积/增量去重、null-error 载荷、Responses
/// 的参数增量/完成顺序等。
#[cfg(test)]
mod accumulator_tests {
    use super::*;

    fn ingest_chat_json(
        acc: &mut StandardAccumulator,
        value: &serde_json::Value,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        let raw = serde_json::to_string(value).unwrap();
        let chunk: ChatCompletionChunk<'_> = serde_json::from_str(&raw).unwrap();
        acc.ingest_chat_completion(chunk, tx);
    }

    fn ingest_responses_json(
        acc: &mut StandardAccumulator,
        value: &serde_json::Value,
        tx: &mpsc::UnboundedSender<LlmEvent>,
    ) {
        let raw = serde_json::to_string(value).unwrap();
        let event: ResponsesStreamEvent<'_> = serde_json::from_str(&raw).unwrap();
        acc.ingest_responses(event, tx);
    }

    fn drain_events(rx: &mut mpsc::UnboundedReceiver<LlmEvent>) -> Vec<LlmEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn chat_completion_usage_emits_token_usage() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "usage": {
                    "prompt_tokens": 100,
                    "prompt_tokens_details": {"cached_tokens": 64},
                    "completion_tokens": 20,
                    "completion_tokens_details": {"reasoning_tokens": 5},
                    "total_tokens": 120
                },
                "choices": []
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Usage { usage }]
                if usage.input_tokens == Some(100)
                    && usage.cached_input_tokens == Some(64)
                    && usage.input_accounting
                        == Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive)
                    && usage.output_tokens == Some(20)
                    && usage.reasoning_output_tokens == Some(5)
                    && usage.total_tokens == Some(120)
                    && usage.source == Some(LlmTokenUsageSource::ProviderUsage)
        ));
    }

    #[test]
    fn chat_completion_usage_after_finish_is_emitted_before_done_marker() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        process_sse_line(
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        process_sse_line(
            r#"data: {"usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":64},"completion_tokens":20,"total_tokens":120},"choices":[]}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        process_sse_line(
            "data: [DONE]",
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::Usage { usage },
                LlmEvent::Done { finish_reason }
            ] if usage.input_tokens == Some(100)
                && usage.cached_input_tokens == Some(64)
                && usage.input_accounting
                    == Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive)
                && usage.output_tokens == Some(20)
                && usage.total_tokens == Some(120)
                && usage.source == Some(LlmTokenUsageSource::ProviderUsage)
                && finish_reason == "stop"
        ));
        assert!(acc.done_sent());
    }

    #[test]
    fn responses_usage_emits_after_initial_delta_without_usage() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "ok"
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.completed",
                "response": {
                    "usage": {
                        "input_tokens": 50,
                        "input_tokens_details": {"cached_tokens": 32},
                        "output_tokens": 10,
                        "output_tokens_details": {"reasoning_tokens": 3},
                        "total_tokens": 60
                    }
                }
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LlmEvent::ContentDelta { delta } if delta == "ok"))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            LlmEvent::Usage { usage }
                if usage.input_tokens == Some(50)
                    && usage.cached_input_tokens == Some(32)
                    && usage.input_accounting
                        == Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive)
                    && usage.output_tokens == Some(10)
                    && usage.reasoning_output_tokens == Some(3)
                    && usage.total_tokens == Some(60)
                    && usage.source == Some(LlmTokenUsageSource::ProviderUsage)
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LlmEvent::Done { .. }))
        );
    }

    #[test]
    fn chat_tool_call_buffers_arguments_until_name_arrives() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": {"arguments": "{\"pattern\""}
                }]}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"name": "glob", "arguments": ":\"*.rs\"}"}
                }]}}]
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(acc.has_started_tool_call());
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { call_id, name, arguments }
            if call_id == "call_1" && name == "glob" && arguments.is_empty()
        )));
        let arguments = events
            .into_iter()
            .filter_map(|e| match e {
                LlmEvent::ToolCallDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(arguments, "{\"pattern\":\"*.rs\"}");
    }

    #[test]
    fn chat_tool_call_accepts_object_arguments_from_compat_providers() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": {"name": "grep", "arguments": {"pattern": "agent"}}
                }]}}]
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { name, .. } if name == "grep"
        )));
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { delta, .. } if delta == "{\"pattern\":\"agent\"}"
        )));
    }

    #[test]
    fn chat_stream_accepts_reasoning_aliases_from_compat_providers() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"reasoning": "plan"}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"thinking": " more"}}]
            }),
            &tx,
        );

        let reasoning = drain_events(&mut rx)
            .into_iter()
            .filter_map(|event| match event {
                LlmEvent::ThinkingDelta { delta } => Some(delta),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(reasoning, "plan more");
    }

    #[test]
    fn chat_stream_deduplicates_cumulative_content_and_reasoning() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"reasoning": "The"}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"reasoning": "The user"}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"content": "说实话，"}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"content": "说实话，逗人开心"}}]
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        let thinking: String = events
            .iter()
            .filter_map(|event| match event {
                LlmEvent::ThinkingDelta { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        let content: String = events
            .iter()
            .filter_map(|event| match event {
                LlmEvent::ContentDelta { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "The user");
        assert_eq!(content, "说实话，逗人开心");
    }

    #[test]
    fn chat_tool_call_keeps_call_id_stable_if_provider_sends_id_late() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"name": "glob"}
                }]}}]
            }),
            &tx,
        );
        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "late_id",
                    "function": {"arguments": "{\"pattern\":\"*.rs\"}"}
                }]}}]
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { call_id, .. } if call_id == "0"
        )));
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { call_id, delta }
            if call_id == "0" && delta == "{\"pattern\":\"*.rs\"}"
        )));
    }

    #[test]
    fn chat_legacy_function_call_streams_arguments() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_chat_json(
            &mut acc,
            &serde_json::json!({
                "choices": [{"delta": {"function_call": {
                    "name": "glob",
                    "arguments": "{\"pattern\":\"*.rs\"}"
                }}}]
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { call_id, name, arguments }
            if call_id == "function_call" && name == "glob" && arguments.is_empty()
        )));
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { call_id, delta }
            if call_id == "function_call" && delta == "{\"pattern\":\"*.rs\"}"
        )));
    }

    #[test]
    fn streaming_error_payload_emits_error_without_done() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        process_sse_line(
            r#"data: {"error":{"message":"compat provider rejected request"}}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Error { message }] if message == "compat provider rejected request"
        ));
        assert!(acc.done_sent());
    }

    #[test]
    fn streaming_null_error_payload_is_not_treated_as_error() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        process_sse_line(
            r#"data: {"error":null,"choices":[{"delta":{"content":"ok"}}]}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::ContentDelta { delta }] if delta == "ok"
        ));
        assert!(!acc.done_sent());
    }

    #[test]
    fn responses_delta_then_done_does_not_replay_arguments() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.output_item.added",
                "item": { "type": "function_call", "id": "i1", "call_id": "c1", "name": "r" }
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "i1", "delta": "{\"path\""
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1", "arguments": "{\"path\":\"Cargo.toml\"}"
            }),
            &tx,
        );

        let deltas: Vec<_> = drain_events(&mut rx)
            .into_iter()
            .filter_map(|e| match e {
                LlmEvent::ToolCallDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["{\"path\""]);
    }

    #[test]
    fn responses_done_then_completed_does_not_duplicate_tool_completion() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.output_item.added",
                "item": { "type": "function_call", "id": "i1", "call_id": "c1", "name": "read" }
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1",
                "arguments": "{\"path\":\"Cargo.toml\"}"
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({"type": "response.completed"}),
            &tx,
        );

        let completed_count = drain_events(&mut rx)
            .into_iter()
            .filter(
                |event| matches!(event, LlmEvent::ToolCallArgumentsCompleted { call_id } if call_id == "c1"),
            )
            .count();
        assert_eq!(completed_count, 1);
    }

    #[test]
    fn responses_completed_completes_started_tool_calls() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.output_item.added",
                "item": { "type": "function_call", "id": "i1", "call_id": "c1", "name": "read" }
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({"type": "response.completed"}),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|event| {
            matches!(event, LlmEvent::ToolCallArgumentsCompleted { call_id } if call_id == "c1")
        }));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LlmEvent::Done { .. }))
        );
    }

    #[test]
    fn responses_arguments_delta_before_item_start_is_not_lost() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "i1",
                "delta": "{\"path\":\"Cargo.toml\"}"
            }),
            &tx,
        );
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.output_item.added",
                "item": {
                    "type": "function_call",
                    "id": "i1",
                    "call_id": "c1",
                    "name": "read"
                }
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { call_id, name, .. }
            if call_id == "c1" && name == "read"
        )));
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { call_id, delta }
            if call_id == "c1" && delta == "{\"path\":\"Cargo.toml\"}"
        )));
    }

    #[test]
    fn responses_stream_accepts_reasoning_delta_and_done_marker() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        process_sse_line(
            r#"data: {"type":"response.reasoning_summary_text.delta","delta":"thinking"}"#,
            &mut acc,
            OpenAiApiMode::Responses,
            &tx,
        );
        process_sse_line("data: [DONE]", &mut acc, OpenAiApiMode::Responses, &tx);

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ThinkingDelta { delta },
                LlmEvent::Done { finish_reason }
            ] if delta == "thinking" && finish_reason == "stop"
        ));
        assert!(acc.done_sent());
    }

    #[test]
    fn responses_done_without_deltas_still_emits_arguments() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();
        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1", "name": "read", "arguments": "{\"path\":\"Cargo.toml\"}"
            }),
            &tx,
        );
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallStart { call_id, name, .. }
            if call_id == "i1" && name == "read"
        )));
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { call_id, delta }
            if call_id == "i1" && delta == "{\"path\":\"Cargo.toml\"}"
        )));
    }

    #[test]
    fn responses_done_accepts_object_arguments_from_compat_providers() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        ingest_responses_json(
            &mut acc,
            &serde_json::json!({
                "type": "response.function_call_arguments.done",
                "item_id": "i1",
                "name": "read",
                "arguments": {"path": "Cargo.toml"}
            }),
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e, LlmEvent::ToolCallDelta { delta, .. } if delta == "{\"path\":\"Cargo.toml\"}"
        )));
    }

    #[test]
    fn responses_events_without_item_id_are_skipped() {
        let payloads = [
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "call_id": "c1", "name": "read"}
            }),
            serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "delta": "{\"path\""
            }),
            serde_json::json!({
                "type": "response.function_call_arguments.done",
                "call_id": "c1",
                "name": "read",
                "arguments": "{}"
            }),
        ];
        for payload in payloads {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut acc = StandardAccumulator::default();
            ingest_responses_json(&mut acc, &payload, &tx);
            assert!(
                rx.try_recv().is_err(),
                "missing item id must not emit synthetic event for {payload}"
            );
        }
    }

    #[test]
    fn chat_chunk_borrows_unescaped_text_and_inlines_single_choice() {
        let raw = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}],"usage":null}"#;
        let chunk: ChatCompletionChunk<'_> = serde_json::from_str(raw).unwrap();
        assert!(matches!(
            chunk.choices,
            OneOrMany::One(ChatChoice {
                delta: Some(ChatDelta {
                    content: Some(Cow::Borrowed("hello")),
                    ..
                }),
                finish_reason: None,
            })
        ));
    }

    #[test]
    fn typed_parser_handles_escaped_text_reasoning_details_control_chars_and_string_error() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();

        // 1. 含转义与多段 reasoning_details 及 null 字段
        process_sse_line(
            r#"data: {"error":null,"choices":[{"delta":{"content":"line1\n\"line2\"","reasoning_details":[{"text":"step 1 "},{"text":"step 2"}],"tool_calls":null},"finish_reason":null}]}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        // 2. 夹带控制字符的 SSE 行通过 clean_json_fragment 兜底恢复
        process_sse_line(
            "data: {\"choices\":[{\"delta\":{\"content\":\"\u{0007}ok\"}}]}",
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        // 3. 字符串形态的 error 载荷仍正确上报为 Error 并封存 Done
        process_sse_line(
            r#"data: {"error":"bad gateway"}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );

        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::ContentDelta { delta: d1 },
                LlmEvent::ThinkingDelta { delta: r1 },
                LlmEvent::ContentDelta { delta: d2 },
                LlmEvent::Error { message },
            ] if d1 == "line1\n\"line2\""
                && r1 == "step 1 step 2"
                && d2 == "ok"
                && message == "bad gateway"
        ));
        assert!(acc.done_sent());
    }

    #[test]
    fn typed_parser_tolerates_non_array_non_object_and_negative_int_proxy_quirks() {
        // 1. 非数组/非对象字段与数组内非对象项不会拖垮内容帧与工具调用帧
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();
        process_sse_line(
            r#"data: {"choices":[null,"bad",{"delta":{"content":"hello","reasoning_details":["raw",{"text":"plan"}],"tool_calls":[{"index":-1,"id":"call_1","function":{"name":"read","arguments":"{}"}}],"function_call":""}}],"usage":{"prompt_tokens":100,"prompt_tokens_details":[]}}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        let events = drain_events(&mut rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LlmEvent::ContentDelta { delta } if delta == "hello"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LlmEvent::ThinkingDelta { delta } if delta == "plan"))
        );
        assert!(events.iter().any(
            |e| matches!(e, LlmEvent::ToolCallStart { call_id, name, .. } if call_id == "call_1" && name == "read")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LlmEvent::Usage { usage } if usage.input_tokens == Some(100)))
        );

        // 2. 错误帧附带异形 sibling 字段（非数组 choices / 字符串 response）仍正确封存 Done
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();
        process_sse_line(
            r#"data: {"error":{"message":"upstream rate limited"},"choices":"not-an-array","response":"502 Bad Gateway"}"#,
            &mut acc,
            OpenAiApiMode::ChatCompletions,
            &tx,
        );
        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Error { message }] if message == "upstream rate limited"
        ));
        assert!(acc.done_sent());

        // 3. Responses response.completed 含负整数 token 及 response.failed 附带非对象 usage
        //    仍正常处理
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();
        process_sse_line(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":50,"output_tokens":-1,"total_tokens":50}}}"#,
            &mut acc,
            OpenAiApiMode::Responses,
            &tx,
        );
        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::Usage { usage },
                LlmEvent::Done { finish_reason },
            ] if usage.input_tokens == Some(50) && usage.output_tokens.is_none() && finish_reason == "stop"
        ));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = StandardAccumulator::default();
        process_sse_line(
            r#"data: {"type":"response.failed","response":{"error":{"message":"rate limit"},"usage":"none"}}"#,
            &mut acc,
            OpenAiApiMode::Responses,
            &tx,
        );
        let events = drain_events(&mut rx);
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Error { message }] if message == "rate limit"
        ));
        assert!(acc.done_sent());
    }
}
