//! Provider 可见上下文、system prompt、usage 与 compact rewrite 投影。

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    compaction::CompactStrategy,
    event::{
        AssistantAttemptOutcome, ContextTokenAnchor, DurableEvent, DurableEventPayload,
        PersistedSystemPrompt, RenderedSystemPrompt, StoredEvent, SystemPromptSource,
        ToolCallOutcome, TranscriptRewriteReason, transcript_prefix_fingerprint,
    },
    llm::{
        LlmContent, LlmMessage, LlmRole, TranscriptMessage, TranscriptMessageOrigin,
        provider_transcript_shared, turn_aborted_context_message,
    },
    types::{MessageId, ToolCallId},
};

use crate::ProjectionError;

/// 一次 compaction 的投影元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionView {
    pub trigger: String,
    pub pre_tokens: usize,
    pub post_tokens: usize,
    pub summary: String,
    pub transcript_path: Option<String>,
    pub seq: u64,
    pub source_seq: u64,
    pub strategy: CompactStrategy,
}

/// 会话读模型里带有 durable seq 的 provider 消息。
///
/// `message` 经 `Arc` 跨读模型快照与请求组装共享,构造后不可变;reducer 的
/// 原地改尾必须经 `Arc::make_mut` copy-on-write,避免写穿已发布的快照。
#[derive(Debug, Clone, PartialEq)]
pub struct SequencedLlmMessage {
    pub message: Arc<LlmMessage>,
    /// 对应 `UserMessage` / `AssistantMessage` 的稳定消息 ID；工具结果或合成上下文消息为空。
    pub message_id: Option<MessageId>,
    /// 普通消息记录最近更新它的事件 seq；rewrite 输出锚定到其 source seq。
    pub updated_seq: u64,
    /// provider 不可见的投影来源元数据。
    pub origin: Option<TranscriptMessageOrigin>,
}

impl SequencedLlmMessage {
    fn plain(message: LlmMessage, updated_seq: u64) -> Self {
        Self {
            message: Arc::new(message),
            message_id: None,
            updated_seq,
            origin: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnansweredToolCall {
    pub call_id: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSystemPrompt {
    pub prompt: RenderedSystemPrompt,
    pub extra: Option<String>,
    pub fingerprint: String,
    pub source: SystemPromptSource,
}

impl SessionSystemPrompt {
    pub fn combined_text(&self) -> String {
        self.prompt.combined_text()
    }
}

/// 当前发送给 provider 的有序上下文及其压缩、用量与缓存稳态元数据。
#[derive(Debug, Clone, Default)]
pub struct SessionModelContext {
    pub messages: Vec<SequencedLlmMessage>,
    pub usage: Option<ContextTokenAnchor>,
    pub compactions: Vec<CompactionView>,
    /// 会话内已激活的 deferred 工具名（按激活顺序单调追加，跨 turn/重启/fork 保持稳定）。
    pub activated_deferred_tools: Vec<String>,
    /// 最近一次 `usage` 锚点覆盖时已激活的 deferred 工具数量（超出部分为尚未被 provider
    /// 计量的增量）。
    pub usage_deferred_tool_count: usize,
    /// 当前会话已有已完成的模型响应且尚未因 compact/换模型/改工具边界重置；
    /// 为真时原生会话应冻结 `system_prompt` 以复用 provider KV cache。
    pub prompt_locked: bool,
    /// 是否可能存在不在 `execution.pending_tool_calls` 中的尾部未应答工具调用（仅由
    /// `SessionForked`、`TranscriptRewritten` 或带未结工具的 `TurnEnded` 引入），用于
    /// 在常规热路径跳过尾部回扫。
    pub(crate) has_external_unanswered_tail: bool,
}

impl PartialEq for SessionModelContext {
    fn eq(&self, other: &Self) -> bool {
        self.messages == other.messages
            && self.usage == other.usage
            && self.compactions == other.compactions
            && self.activated_deferred_tools == other.activated_deferred_tools
            && self.usage_deferred_tool_count == other.usage_deferred_tool_count
            && self.prompt_locked == other.prompt_locked
    }
}

pub(crate) struct ModelContextValidationState {
    system_prompt: RenderedSystemPrompt,
    messages: Vec<SequencedLlmMessage>,
}

impl ModelContextValidationState {
    pub(crate) fn new(system_prompt: &SessionSystemPrompt, context: &SessionModelContext) -> Self {
        Self {
            system_prompt: system_prompt.prompt.clone(),
            messages: context.messages.clone(),
        }
    }

    pub(crate) fn validate_and_apply(
        &mut self,
        event: &StoredEvent,
    ) -> Result<(), ProjectionError> {
        validate_rewrite_fingerprint_against(&event.event, &self.system_prompt, &self.messages)?;
        apply_provider_event(event, &mut self.system_prompt, &mut self.messages);
        Ok(())
    }

    pub(crate) fn tail_unanswered_call_ids(&self) -> impl Iterator<Item = &str> + '_ {
        tail_unanswered_tool_call_pairs_by(&self.messages, |message| message.message.as_ref())
            .map(|(call_id, _)| call_id)
    }

    pub(crate) fn tail_coalesces_tool_call(&self) -> bool {
        sequenced_tail_coalesces_tool_call(&self.messages)
    }
}

pub(crate) fn validate_rewrite_fingerprint(
    event: &DurableEvent,
    system_prompt: &SessionSystemPrompt,
    context: &SessionModelContext,
) -> Result<(), ProjectionError> {
    validate_rewrite_fingerprint_against(event, &system_prompt.prompt, &context.messages)
}

fn validate_rewrite_fingerprint_against(
    event: &DurableEvent,
    system_prompt: &RenderedSystemPrompt,
    messages: &[SequencedLlmMessage],
) -> Result<(), ProjectionError> {
    let DurableEventPayload::TranscriptRewritten {
        source_seq,
        source_fingerprint: expected,
        ..
    } = &event.payload
    else {
        return Ok(());
    };
    let prefix = provider_transcript_shared(
        messages
            .iter()
            .filter(|message| message.updated_seq <= *source_seq)
            .map(|message| Arc::clone(&message.message))
            .collect(),
    );
    let actual = transcript_prefix_fingerprint(system_prompt, &prefix)
        .map_err(|error| ProjectionError::TranscriptFingerprintSerialization(error.to_string()))?;
    if actual == *expected {
        return Ok(());
    }
    Err(
        ProjectionError::TranscriptRewriteSourceFingerprintMismatch {
            source_seq: *source_seq,
            expected: expected.clone(),
            actual,
        },
    )
}

pub(crate) fn apply_event(
    event: &StoredEvent,
    system_prompt: &mut Arc<SessionSystemPrompt>,
    context: &mut SessionModelContext,
) {
    if let DurableEventPayload::SystemPromptConfigured(PersistedSystemPrompt {
        prompt: configured_prompt,
        extra_system_prompt,
        source,
    }) = &event.payload
    {
        let prompt = Arc::make_mut(system_prompt);
        prompt.fingerprint = configured_prompt.fingerprint();
        prompt.prompt.clone_from(configured_prompt);
        prompt.extra.clone_from(extra_system_prompt);
        prompt.source = *source;
        context.usage = None;
        context.usage_deferred_tool_count = 0;
        return;
    }

    apply_provider_messages_event(event, &mut context.messages);

    match &event.payload {
        DurableEventPayload::ModelIdChanged { .. }
        | DurableEventPayload::SessionModelConfigured { .. }
        | DurableEventPayload::SessionToolsConfigured { .. } => {
            context.usage = None;
            context.usage_deferred_tool_count = 0;
            context.prompt_locked = false;
        },
        DurableEventPayload::DeferredToolsActivated { tool_names, .. } => {
            for name in tool_names {
                if !context
                    .activated_deferred_tools
                    .iter()
                    .any(|existing| existing == name)
                {
                    context.activated_deferred_tools.push(name.clone());
                }
            }
        },
        DurableEventPayload::SessionForked {
            messages,
            input_token_anchor,
            ..
        } => {
            context.usage = input_token_anchor.clone();
            context.usage_deferred_tool_count = if context.usage.is_some() {
                context.activated_deferred_tools.len()
            } else {
                0
            };
            context.prompt_locked = !messages.is_empty();
            context.has_external_unanswered_tail = context.has_tail_unanswered_tool_calls();
        },
        DurableEventPayload::TranscriptRewritten {
            source_seq, reason, ..
        } => {
            context.usage = None;
            context.usage_deferred_tool_count = 0;
            context.prompt_locked = false;
            context.has_external_unanswered_tail = context.has_tail_unanswered_tool_calls();
            match reason {
                TranscriptRewriteReason::Compaction(details) => {
                    context.compactions.push(CompactionView {
                        trigger: details.trigger.clone(),
                        pre_tokens: details.pre_tokens,
                        post_tokens: details.post_tokens,
                        summary: details.summary.clone(),
                        transcript_path: details.transcript_path.clone(),
                        seq: event.seq,
                        source_seq: *source_seq,
                        strategy: details.strategy,
                    });
                },
            }
        },
        DurableEventPayload::UserMessage { .. } | DurableEventPayload::TurnAbortedContext => {
            context.has_external_unanswered_tail = false;
        },
        DurableEventPayload::AssistantMessage { outcome, .. } => {
            context.has_external_unanswered_tail = false;
            if *outcome == AssistantAttemptOutcome::Completed {
                context.prompt_locked = true;
            }
        },
        DurableEventPayload::ToolCallSettled { .. } => {
            if context.has_external_unanswered_tail && !context.has_tail_unanswered_tool_calls() {
                context.has_external_unanswered_tail = false;
            }
        },
        DurableEventPayload::TokenUsageRecorded {
            usage,
            model_context_window,
        } => {
            context.prompt_locked = true;
            if let Some(context_tokens) = usage
                .context_tokens_after_response()
                .and_then(|tokens| usize::try_from(tokens).ok())
            {
                context.usage = Some(ContextTokenAnchor {
                    context_tokens,
                    model_context_window: *model_context_window,
                    covered_message_count: context.messages.len(),
                });
                context.usage_deferred_tool_count = context.activated_deferred_tools.len();
            }
        },
        _ => {},
    }
}

fn apply_provider_event(
    event: &StoredEvent,
    system_prompt: &mut RenderedSystemPrompt,
    messages: &mut Vec<SequencedLlmMessage>,
) {
    if let DurableEventPayload::SystemPromptConfigured(PersistedSystemPrompt { prompt, .. }) =
        &event.payload
    {
        prompt.clone_into(system_prompt);
        return;
    }
    apply_provider_messages_event(event, messages);
}

fn apply_provider_messages_event(event: &StoredEvent, messages: &mut Vec<SequencedLlmMessage>) {
    let event_seq = event.seq;
    match &event.payload {
        DurableEventPayload::UserMessage {
            message_id,
            text,
            attachments,
            ..
        } => messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::user_with_attachments(text, attachments)),
            message_id: Some(message_id.clone()),
            updated_seq: event_seq,
            origin: None,
        }),
        DurableEventPayload::TurnAbortedContext => messages.push(SequencedLlmMessage {
            message: Arc::new(turn_aborted_context_message()),
            message_id: None,
            updated_seq: event_seq,
            origin: Some(TranscriptMessageOrigin::TurnAborted),
        }),
        DurableEventPayload::AssistantMessage {
            message_id,
            text,
            reasoning_content,
            thinking_blocks,
            outcome,
        } => {
            let mut content = Vec::with_capacity(
                thinking_blocks.len() + usize::from(!text.is_empty() || thinking_blocks.is_empty()),
            );
            content.extend(thinking_blocks.iter().cloned().map(LlmContent::from));
            if !text.is_empty() || content.is_empty() {
                content.push(LlmContent::Text { text: text.clone() });
            }
            let message = LlmMessage {
                role: LlmRole::Assistant,
                content,
                name: None,
                reasoning_content: reasoning_content.clone(),
            };
            messages.push(SequencedLlmMessage {
                message: Arc::new(message),
                message_id: Some(message_id.clone()),
                updated_seq: event_seq,
                origin: match outcome {
                    AssistantAttemptOutcome::Completed => None,
                    AssistantAttemptOutcome::Failed { .. } => {
                        Some(TranscriptMessageOrigin::AssistantFailed)
                    },
                    AssistantAttemptOutcome::Cancelled => {
                        Some(TranscriptMessageOrigin::AssistantCancelled)
                    },
                },
            });
        },
        DurableEventPayload::ToolCallRequested {
            call_id,
            provider_call_id,
            tool_name,
            arguments,
        } => {
            let tool_call = LlmContent::ToolCall {
                provider_call_id: Some(provider_call_id.clone()),
                call_id: call_id.as_str().to_owned(),
                name: tool_name.clone(),
                arguments: astrcode_core::tool::parse_tool_arguments(arguments)
                    .unwrap_or_else(|_| serde_json::Value::String(arguments.clone())),
                raw_arguments: Some(arguments.clone()),
            };
            match messages.last_mut() {
                Some(last) if last.message.role == LlmRole::Assistant && last.origin.is_none() => {
                    Arc::make_mut(&mut last.message).content.push(tool_call);
                    last.updated_seq = event_seq;
                },
                _ => messages.push(SequencedLlmMessage::plain(
                    LlmMessage {
                        role: LlmRole::Assistant,
                        content: vec![tool_call],
                        name: None,
                        reasoning_content: None,
                    },
                    event_seq,
                )),
            }
        },
        DurableEventPayload::ToolCallSettled {
            call_id,
            result,
            outcome,
            ..
        } => apply_tool_terminal(
            messages,
            call_id,
            result.content.clone(),
            outcome.settled_call_failed(result),
            match outcome {
                ToolCallOutcome::Completed => None,
                ToolCallOutcome::Failed => Some(TranscriptMessageOrigin::ToolCallFailed),
                ToolCallOutcome::Interrupted => Some(TranscriptMessageOrigin::ToolCallInterrupted),
                ToolCallOutcome::Cancelled => Some(TranscriptMessageOrigin::ToolCallCancelled),
            },
            event_seq,
        ),
        DurableEventPayload::DeferredToolsActivated {
            call_id: Some(call_id),
            tool_names,
        } => {
            if let Some(entry) = messages.iter_mut().rev().find(|entry| {
                entry.message.role == LlmRole::Tool
                    && entry.message.content.iter().any(|content| {
                        matches!(
                            content,
                            LlmContent::ToolResult { tool_call_id, .. }
                                if tool_call_id == call_id.as_str()
                        )
                    })
            }) {
                let message = Arc::make_mut(&mut entry.message);
                for name in tool_names {
                    let already_present = message.content.iter().any(|content| {
                        matches!(content, LlmContent::ToolReference { tool_name } if tool_name == name)
                    });
                    if !already_present {
                        message.content.push(LlmContent::ToolReference {
                            tool_name: name.clone(),
                        });
                    }
                }
                // Invariant: preserve the original ToolResult updated_seq so TranscriptRewritten
                // cannot pull an older Tool message past compaction without its paired Assistant
                // ToolCall.
            }
        },
        DurableEventPayload::TranscriptRewritten {
            source_seq,
            messages: rewritten,
            ..
        } => apply_transcript_rewrite(messages, rewritten, *source_seq),
        DurableEventPayload::SessionForked {
            messages: forked, ..
        } => {
            *messages = forked
                .iter()
                .map(|entry| SequencedLlmMessage {
                    message: Arc::new(entry.message.clone()),
                    message_id: entry.message_id.clone(),
                    updated_seq: event_seq,
                    origin: entry.origin,
                })
                .collect();
        },
        _ => {},
    }
}

fn apply_transcript_rewrite(
    current: &mut Vec<SequencedLlmMessage>,
    rewritten: &[TranscriptMessage],
    source_seq: u64,
) {
    let tail = current
        .iter()
        .filter(|message| message.updated_seq > source_seq)
        .cloned();
    *current = rewritten
        .iter()
        .map(|entry| SequencedLlmMessage {
            message: Arc::new(entry.message.clone()),
            message_id: entry.message_id.clone(),
            updated_seq: source_seq,
            origin: entry.origin,
        })
        .chain(tail)
        .collect();
}

fn apply_tool_terminal(
    messages: &mut Vec<SequencedLlmMessage>,
    call_id: &ToolCallId,
    content: String,
    is_error: bool,
    origin: Option<TranscriptMessageOrigin>,
    event_seq: u64,
) {
    let tool_name = messages
        .iter()
        .rev()
        .filter(|entry| entry.message.role == LlmRole::Assistant)
        .flat_map(|entry| &entry.message.content)
        .find_map(|content| match content {
            LlmContent::ToolCall {
                call_id: declared,
                name,
                ..
            } if declared == call_id.as_str() => Some(name.clone()),
            _ => None,
        });
    messages.push(SequencedLlmMessage {
        message: Arc::new(LlmMessage {
            role: LlmRole::Tool,
            content: vec![LlmContent::ToolResult {
                tool_call_id: call_id.as_str().to_owned(),
                content,
                is_error,
            }],
            name: tool_name,
            reasoning_content: None,
        }),
        message_id: None,
        updated_seq: event_seq,
        origin,
    });
}

impl SessionModelContext {
    pub(crate) fn has_requested_tool_calls(&self, call_ids: &HashSet<ToolCallId>) -> bool {
        if call_ids.is_empty() {
            return false;
        }
        self.messages.iter().any(|message| {
            message.message.role == LlmRole::Assistant
                && message.message.content.iter().any(|content| {
                    matches!(
                        content,
                        LlmContent::ToolCall { call_id, .. } if call_ids.contains(call_id.as_str())
                    )
                })
        })
    }

    pub(crate) fn has_tail_unanswered_tool_calls(&self) -> bool {
        self.tail_unanswered_tool_call_pairs().next().is_some()
    }

    pub(crate) fn has_tail_unanswered_tool_call(&self, target_call_id: &str) -> bool {
        let Some((assistant_content, tail_tools)) = self.tail_tool_call_window() else {
            return false;
        };
        let declared = assistant_content.iter().any(|content| {
            matches!(content, LlmContent::ToolCall { call_id, .. } if call_id == target_call_id)
        });
        if !declared {
            return false;
        }
        !tail_tools
            .iter()
            .flat_map(|message| &message.message.content)
            .any(|content| {
                matches!(
                    content,
                    LlmContent::ToolResult { tool_call_id, .. } if tool_call_id == target_call_id
                )
            })
    }

    pub(crate) fn tail_unanswered_call_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.tail_unanswered_tool_call_pairs()
            .map(|(call_id, _)| call_id)
    }

    pub(crate) fn tail_coalesces_tool_call(&self) -> bool {
        sequenced_tail_coalesces_tool_call(&self.messages)
    }

    pub(crate) fn requested_tool_calls(
        &self,
        call_ids: &HashSet<ToolCallId>,
    ) -> Vec<UnansweredToolCall> {
        if call_ids.is_empty() {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut calls = Vec::new();
        for message in &self.messages {
            if message.message.role != LlmRole::Assistant {
                continue;
            }
            for content in &message.message.content {
                let LlmContent::ToolCall { call_id, name, .. } = content else {
                    continue;
                };
                if call_ids.contains(call_id.as_str()) && seen.insert(call_id.as_str()) {
                    calls.push(UnansweredToolCall {
                        call_id: call_id.clone(),
                        tool_name: name.clone(),
                    });
                }
            }
        }
        calls
    }

    pub(crate) fn tail_unanswered_tool_calls(&self) -> Vec<UnansweredToolCall> {
        self.tail_unanswered_tool_call_pairs()
            .map(|(call_id, name)| UnansweredToolCall {
                call_id: call_id.to_owned(),
                tool_name: name.to_owned(),
            })
            .collect()
    }

    fn tail_tool_call_window(&self) -> Option<(&[LlmContent], &[SequencedLlmMessage])> {
        tail_tool_call_window_by(&self.messages, |message| message.message.as_ref())
    }

    fn tail_unanswered_tool_call_pairs(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        tail_unanswered_tool_call_pairs_by(&self.messages, |message| message.message.as_ref())
    }
}

pub(crate) fn transcript_tail_unanswered_call_ids(
    messages: &[TranscriptMessage],
) -> impl Iterator<Item = &str> + '_ {
    tail_unanswered_tool_call_pairs_by(messages, |message| &message.message)
        .map(|(call_id, _)| call_id)
}

pub(crate) fn transcript_tail_coalesces_tool_call(messages: &[TranscriptMessage]) -> bool {
    messages
        .last()
        .is_some_and(|last| last.message.role == LlmRole::Assistant && last.origin.is_none())
}

fn sequenced_tail_coalesces_tool_call(messages: &[SequencedLlmMessage]) -> bool {
    messages
        .last()
        .is_some_and(|last| last.message.role == LlmRole::Assistant && last.origin.is_none())
}

fn tail_tool_call_window_by<T>(
    messages: &[T],
    as_llm: impl Fn(&T) -> &LlmMessage,
) -> Option<(&[LlmContent], &[T])> {
    // 合法的未结算尾窗要求最后一条非 Tool 消息之后全部是 Tool 结果，因此只需定位末尾第一个非
    // Tool 消息。
    let last_non_tool_index = messages
        .iter()
        .rposition(|message| as_llm(message).role != LlmRole::Tool)?;
    let candidate = as_llm(&messages[last_non_tool_index]);
    let has_tool_call = candidate.role == LlmRole::Assistant
        && candidate
            .content
            .iter()
            .any(|content| matches!(content, LlmContent::ToolCall { .. }));
    if !has_tool_call {
        return None;
    }
    Some((
        candidate.content.as_slice(),
        &messages[last_non_tool_index + 1..],
    ))
}

fn tail_unanswered_tool_call_pairs_by<'a, T>(
    messages: &'a [T],
    as_llm: impl Fn(&T) -> &LlmMessage,
) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    let (assistant_content, answered) = match tail_tool_call_window_by(messages, &as_llm) {
        Some((assistant_content, tail_tools)) => {
            let answered: HashSet<&str> = tail_tools
                .iter()
                .flat_map(|message| &as_llm(message).content)
                .filter_map(|content| match content {
                    LlmContent::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
                    _ => None,
                })
                .collect();
            (assistant_content, answered)
        },
        None => (&[][..], HashSet::new()),
    };
    let mut seen = HashSet::new();
    assistant_content
        .iter()
        .filter_map(move |content| match content {
            LlmContent::ToolCall { call_id, name, .. }
                if !answered.contains(call_id.as_str()) && seen.insert(call_id.as_str()) =>
            {
                Some((call_id.as_str(), name.as_str()))
            },
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, RenderedSystemPrompt, StoredEvent,
            SystemPromptSource,
        },
        llm::LlmTokenUsage,
        types::{SessionId, new_message_id},
    };

    use super::{SessionModelContext, SessionSystemPrompt, apply_event};

    #[test]
    fn usage_remains_anchored_to_covered_messages_until_context_identity_changes() {
        let session_id = SessionId::new("session-context-usage");
        let mut system_prompt = Arc::new(SessionSystemPrompt {
            prompt: RenderedSystemPrompt::dynamic_only("system"),
            extra: None,
            fingerprint: "fingerprint".into(),
            source: SystemPromptSource::Native,
        });
        let mut context = SessionModelContext::default();
        let stored = |seq, payload| {
            StoredEvent::new(seq, DurableEvent::session(session_id.clone(), payload))
        };

        apply_event(
            &stored(
                1,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "first".into(),
                    attachments: vec![],
                    accepted_seq: None,
                },
            ),
            &mut system_prompt,
            &mut context,
        );
        apply_event(
            &stored(
                2,
                DurableEventPayload::TokenUsageRecorded {
                    usage: LlmTokenUsage {
                        total_tokens: Some(655_859),
                        ..Default::default()
                    },
                    model_context_window: 1_000_000,
                },
            ),
            &mut system_prompt,
            &mut context,
        );
        assert_eq!(
            context.usage.as_ref().map(|usage| (
                usage.context_tokens,
                usage.model_context_window,
                usage.covered_message_count,
            )),
            Some((655_859, 1_000_000, 1))
        );

        apply_event(
            &stored(
                3,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "tail".into(),
                    attachments: vec![],
                    accepted_seq: None,
                },
            ),
            &mut system_prompt,
            &mut context,
        );
        assert_eq!(
            context
                .usage
                .as_ref()
                .map(|usage| usage.covered_message_count),
            Some(1)
        );

        apply_event(
            &stored(
                4,
                DurableEventPayload::ModelIdChanged {
                    model_id: "model-b".into(),
                },
            ),
            &mut system_prompt,
            &mut context,
        );
        assert!(context.usage.is_none());
    }

    #[test]
    fn projects_thinking_blocks_deferred_tools_and_prompt_lock_transitions() {
        use astrcode_core::{
            compaction::CompactStrategy,
            event::{AssistantAttemptOutcome, CompactionDetails, TranscriptRewriteReason},
            llm::{LlmContent, ThinkingBlock},
            tool::SessionToolSelection,
        };

        struct Harness {
            sid: SessionId,
            seq: u64,
            prompt: Arc<SessionSystemPrompt>,
            ctx: SessionModelContext,
        }
        impl Harness {
            fn apply(&mut self, payload: DurableEventPayload) {
                self.seq += 1;
                apply_event(
                    &StoredEvent::new(self.seq, DurableEvent::session(self.sid.clone(), payload)),
                    &mut self.prompt,
                    &mut self.ctx,
                );
            }
        }
        let mut h = Harness {
            sid: SessionId::new("session-cache-projection"),
            seq: 0,
            prompt: Arc::new(SessionSystemPrompt {
                prompt: RenderedSystemPrompt::dynamic_only("system"),
                extra: None,
                fingerprint: "fp-1".into(),
                source: SystemPromptSource::Native,
            }),
            ctx: SessionModelContext::default(),
        };

        assert!(!h.ctx.prompt_locked);
        h.apply(DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: String::new(),
            reasoning_content: Some("plan".into()),
            thinking_blocks: vec![
                ThinkingBlock::Thinking {
                    thinking: "plan".into(),
                    signature: "sig-1".into(),
                },
                ThinkingBlock::RedactedThinking {
                    data: "opaque".into(),
                },
            ],
            outcome: AssistantAttemptOutcome::Completed,
        });
        assert!(h.ctx.prompt_locked);
        assert_eq!(h.ctx.messages[0].message.content.len(), 2);

        h.apply(DurableEventPayload::ToolCallSettled {
            call_id: astrcode_core::types::ToolCallId::from("call_search"),
            outcome: astrcode_core::event::ToolCallOutcome::Completed,
            result: astrcode_core::tool::ToolResult::success("Loaded tools"),
        });
        h.apply(DurableEventPayload::DeferredToolsActivated {
            call_id: Some(astrcode_core::types::ToolCallId::from("call_search")),
            tool_names: vec!["mcp__b".into(), "mcp__a".into(), "mcp__b".into()],
        });
        h.apply(DurableEventPayload::DeferredToolsActivated {
            call_id: None,
            tool_names: vec!["mcp__a".into(), "mcp__c".into()],
        });
        assert_eq!(
            h.ctx.activated_deferred_tools,
            vec!["mcp__b", "mcp__a", "mcp__c"]
        );
        assert_eq!(
            h.ctx.messages[1].message.content,
            vec![
                LlmContent::ToolResult {
                    tool_call_id: "call_search".into(),
                    content: "Loaded tools".into(),
                    is_error: false,
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__b".into()
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__a".into()
                },
            ]
        );

        h.apply(DurableEventPayload::SessionToolsConfigured {
            selection: SessionToolSelection::All { except: vec![] },
        });
        assert!(!h.ctx.prompt_locked);

        h.apply(DurableEventPayload::TokenUsageRecorded {
            usage: LlmTokenUsage {
                input_tokens: Some(1_500),
                output_tokens: Some(100),
                ..Default::default()
            },
            model_context_window: 200_000,
        });
        assert!(h.ctx.prompt_locked);
        assert_eq!(h.ctx.usage_deferred_tool_count, 3);

        h.apply(DurableEventPayload::DeferredToolsActivated {
            call_id: None,
            tool_names: vec!["mcp__d".into()],
        });
        assert_eq!(h.ctx.activated_deferred_tools.len(), 4);
        assert_eq!(h.ctx.usage_deferred_tool_count, 3);

        let source_seq = h.seq;
        h.apply(DurableEventPayload::TranscriptRewritten {
            source_seq,
            source_fingerprint: "fp-1".into(),
            messages: vec![],
            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                trigger: "manual".into(),
                pre_tokens: 1_500,
                post_tokens: 200,
                summary: "compacted".into(),
                transcript_path: None,
                strategy: CompactStrategy::Manual {
                    keep_recent_turns: Some(1),
                },
            }),
        });
        assert!(!h.ctx.prompt_locked);
        assert_eq!(h.ctx.usage_deferred_tool_count, 0);
    }

    #[test]
    fn requested_and_tail_unanswered_tool_calls_handle_empty_and_settled_tails() {
        use std::collections::HashSet;

        use astrcode_core::llm::{LlmContent, LlmMessage, LlmRole};

        use crate::SequencedLlmMessage;

        let mut ctx = SessionModelContext::default();
        ctx.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "c1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "c2".into(),
                        name: "grep".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                ],
                name: None,
                reasoning_content: None,
            }),
            message_id: None,
            updated_seq: 1,
            origin: None,
        });
        assert!(ctx.requested_tool_calls(&HashSet::new()).is_empty());
        assert_eq!(ctx.tail_unanswered_tool_calls().len(), 2);

        ctx.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::tool("read", "c1", "ok", false)),
            message_id: None,
            updated_seq: 2,
            origin: None,
        });
        let remaining = ctx.tail_unanswered_tool_calls();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].call_id, "c2");

        // 非 Tool 消息（例如纯文本 assistant 回复）结束尾窗后，不再视为尾窗未结算调用。
        ctx.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::assistant("final answer")),
            message_id: None,
            updated_seq: 3,
            origin: None,
        });
        assert!(ctx.tail_unanswered_tool_calls().is_empty());

        // 中间夹杂纯文本 assistant 后又出现孤立 Tool 消息同样不构成合法尾窗。
        ctx.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::tool("grep", "c2", "late", false)),
            message_id: None,
            updated_seq: 4,
            origin: None,
        });
        assert!(ctx.tail_unanswered_tool_calls().is_empty());
    }

    #[test]
    fn deferred_tools_activated_preserves_updated_seq_across_transcript_rewrite() {
        use astrcode_core::{
            compaction::CompactStrategy,
            event::{CompactionDetails, ToolCallOutcome, TranscriptRewriteReason},
            llm::{LlmContent, LlmMessage, LlmRole, TranscriptMessage},
            tool::ToolResult,
            types::ToolCallId,
        };

        let session_id = SessionId::new("deferred-tools-seq");
        let mut system_prompt = Arc::new(SessionSystemPrompt {
            prompt: RenderedSystemPrompt::dynamic_only("system"),
            extra: None,
            fingerprint: "fp".into(),
            source: SystemPromptSource::Native,
        });
        let mut ctx = SessionModelContext::default();
        let stored = |seq, payload| {
            StoredEvent::new(seq, DurableEvent::session(session_id.clone(), payload))
        };

        apply_event(
            &stored(
                1,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "c1".into(),
                    call_id: ToolCallId::new("c1"),
                    tool_name: "tool_search".into(),
                    arguments: "{}".into(),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                2,
                DurableEventPayload::ToolCallSettled {
                    call_id: ToolCallId::new("c1"),
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success("found"),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                3,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "after compaction anchor".into(),
                    attachments: vec![],
                    accepted_seq: None,
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                4,
                DurableEventPayload::DeferredToolsActivated {
                    call_id: Some(ToolCallId::new("c1")),
                    tool_names: vec!["mcp__tool".into()],
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );

        assert_eq!(ctx.messages[1].message.role, LlmRole::Tool);
        assert_eq!(
            ctx.messages[1].updated_seq, 2,
            "DeferredToolsActivated must preserve the ToolResult's original updated_seq"
        );
        assert!(ctx.messages[1].message.content.iter().any(|content| {
            matches!(
                content,
                LlmContent::ToolReference { tool_name } if tool_name == "mcp__tool"
            )
        }));

        apply_event(
            &stored(
                5,
                DurableEventPayload::TranscriptRewritten {
                    source_seq: 2,
                    source_fingerprint: "fp".into(),
                    messages: vec![TranscriptMessage::plain(LlmMessage::user("summary"))],
                    reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                        trigger: "manual".into(),
                        pre_tokens: 100,
                        post_tokens: 10,
                        summary: "summary".into(),
                        transcript_path: None,
                        strategy: CompactStrategy::Manual {
                            keep_recent_turns: None,
                        },
                    }),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );

        let roles: Vec<LlmRole> = ctx
            .messages
            .iter()
            .map(|entry| entry.message.role)
            .collect();
        assert_eq!(roles, vec![LlmRole::User, LlmRole::User]);
        assert_eq!(
            ctx.messages[1].message.joined_display_text("\n"),
            "after compaction anchor"
        );
    }

    #[test]
    fn tool_call_requested_does_not_coalesce_into_failed_or_cancelled_assistant_message() {
        use astrcode_core::{
            event::AssistantAttemptOutcome,
            llm::{LlmContent, LlmRole, TranscriptMessageOrigin},
            types::ToolCallId,
        };

        let session_id = SessionId::new("tool-call-origin-guard");
        let mut system_prompt = Arc::new(SessionSystemPrompt {
            prompt: RenderedSystemPrompt::dynamic_only("system"),
            extra: None,
            fingerprint: "fp".into(),
            source: SystemPromptSource::Native,
        });
        let mut ctx = SessionModelContext::default();
        let stored = |seq, payload| {
            StoredEvent::new(seq, DurableEvent::session(session_id.clone(), payload))
        };

        apply_event(
            &stored(
                1,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: "partial before failure".into(),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: AssistantAttemptOutcome::Failed {
                        error: "stream reset".into(),
                    },
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                2,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "c1".into(),
                    call_id: ToolCallId::new("c1"),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        assert_eq!(ctx.messages.len(), 2);
        assert_eq!(
            ctx.messages[0].origin,
            Some(TranscriptMessageOrigin::AssistantFailed)
        );
        assert!(
            !ctx.messages[0]
                .message
                .content
                .iter()
                .any(|c| matches!(c, LlmContent::ToolCall { .. }))
        );
        assert_eq!(ctx.messages[1].message.role, LlmRole::Assistant);
        assert_eq!(ctx.messages[1].origin, None);
        assert!(matches!(
            ctx.messages[1].message.content.as_slice(),
            [LlmContent::ToolCall { call_id, .. }] if call_id == "c1"
        ));

        apply_event(
            &stored(
                3,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: "cancelled partial".into(),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: AssistantAttemptOutcome::Cancelled,
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                4,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "c2".into(),
                    call_id: ToolCallId::new("c2"),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        assert_eq!(ctx.messages.len(), 4);
        assert_eq!(
            ctx.messages[2].origin,
            Some(TranscriptMessageOrigin::AssistantCancelled)
        );
        assert_eq!(ctx.messages[3].origin, None);

        // Completed assistant message (`origin == None`) still coalesces subsequent
        // ToolCallRequested.
        apply_event(
            &stored(
                5,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: "calling tool".into(),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: AssistantAttemptOutcome::Completed,
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        apply_event(
            &stored(
                6,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "c3".into(),
                    call_id: ToolCallId::new("c3"),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            &mut system_prompt,
            &mut ctx,
        );
        assert_eq!(ctx.messages.len(), 5);
        assert_eq!(ctx.messages[4].origin, None);
        assert_eq!(ctx.messages[4].message.content.len(), 2);
    }
}
