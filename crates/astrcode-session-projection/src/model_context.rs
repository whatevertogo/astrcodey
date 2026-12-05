//! Provider 可见上下文、system prompt、usage 与 compact rewrite 投影。

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    compaction::CompactStrategy,
    event::{
        AssistantAttemptOutcome, ContextTokenAnchor, DurableEvent, DurableEventPayload,
        PersistedSystemPrompt, StoredEvent, SystemPromptSource, ToolCallOutcome,
        TranscriptRewriteReason, transcript_prefix_fingerprint,
    },
    llm::{
        LlmContent, LlmMessage, LlmRole, TranscriptMessage, TranscriptMessageOrigin,
        provider_transcript_shared, turn_aborted_context_message,
    },
    types::ToolCallId,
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
    /// 普通消息记录最近更新它的事件 seq；rewrite 输出锚定到其 source seq。
    pub updated_seq: u64,
    /// provider 不可见的投影来源元数据。
    pub origin: Option<TranscriptMessageOrigin>,
}

impl SequencedLlmMessage {
    fn plain(message: LlmMessage, updated_seq: u64) -> Self {
        Self {
            message: Arc::new(message),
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
    pub text: String,
    pub extra: Option<String>,
    pub fingerprint: String,
    pub source: SystemPromptSource,
}

/// 当前发送给 provider 的有序上下文及其压缩、用量与缓存稳态元数据。
#[derive(Debug, Clone, Default, PartialEq)]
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
}

pub(crate) struct ModelContextValidationState {
    system_prompt: String,
    messages: Vec<SequencedLlmMessage>,
}

impl ModelContextValidationState {
    pub(crate) fn new(system_prompt: &SessionSystemPrompt, context: &SessionModelContext) -> Self {
        Self {
            system_prompt: system_prompt.text.clone(),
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
}

pub(crate) fn validate_rewrite_fingerprint(
    event: &DurableEvent,
    system_prompt: &SessionSystemPrompt,
    context: &SessionModelContext,
) -> Result<(), ProjectionError> {
    validate_rewrite_fingerprint_against(event, &system_prompt.text, &context.messages)
}

fn validate_rewrite_fingerprint_against(
    event: &DurableEvent,
    system_prompt: &str,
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
    system_prompt: &mut SessionSystemPrompt,
    context: &mut SessionModelContext,
) {
    apply_provider_event(event, &mut system_prompt.text, &mut context.messages);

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
        },
        DurableEventPayload::SystemPromptConfigured(PersistedSystemPrompt {
            fingerprint,
            extra_system_prompt,
            source,
            ..
        }) => {
            system_prompt.extra = extra_system_prompt.clone();
            system_prompt.fingerprint = fingerprint.clone();
            system_prompt.source = *source;
            context.usage = None;
            context.usage_deferred_tool_count = 0;
        },
        DurableEventPayload::TranscriptRewritten {
            source_seq, reason, ..
        } => {
            context.usage = None;
            context.usage_deferred_tool_count = 0;
            context.prompt_locked = false;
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
        DurableEventPayload::AssistantMessage { outcome, .. }
            if *outcome == AssistantAttemptOutcome::Completed =>
        {
            context.prompt_locked = true;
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
    system_prompt: &mut String,
    messages: &mut Vec<SequencedLlmMessage>,
) {
    let event_seq = event.seq;
    match &event.payload {
        DurableEventPayload::SystemPromptConfigured(PersistedSystemPrompt { text, .. }) => {
            text.clone_into(system_prompt);
        },
        DurableEventPayload::UserMessage {
            text, attachments, ..
        } => messages.push(SequencedLlmMessage::plain(
            LlmMessage::user_with_attachments(text, attachments),
            event_seq,
        )),
        DurableEventPayload::TurnAbortedContext => messages.push(SequencedLlmMessage {
            message: Arc::new(turn_aborted_context_message()),
            updated_seq: event_seq,
            origin: Some(TranscriptMessageOrigin::TurnAborted),
        }),
        DurableEventPayload::AssistantMessage {
            text,
            reasoning_content,
            thinking_blocks,
            outcome,
            ..
        } => {
            let mut content =
                Vec::with_capacity(thinking_blocks.len() + usize::from(!text.is_empty()));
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
                call_id: call_id.to_string(),
                name: tool_name.clone(),
                arguments: astrcode_core::tool::parse_tool_arguments(arguments)
                    .unwrap_or_else(|_| serde_json::Value::String(arguments.clone())),
                raw_arguments: Some(arguments.clone()),
            };
            match messages.last_mut() {
                Some(last) if last.message.role == LlmRole::Assistant => {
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
                entry.updated_seq = event_seq;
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
                tool_call_id: call_id.to_string(),
                content,
                is_error,
            }],
            name: tool_name,
            reasoning_content: None,
        }),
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
        self.tail_unanswered_tool_call_iter().next().is_some()
    }

    pub(crate) fn requested_tool_calls(
        &self,
        call_ids: &HashSet<ToolCallId>,
    ) -> Vec<UnansweredToolCall> {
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
        self.tail_unanswered_tool_call_iter().collect()
    }

    fn tail_unanswered_tool_call_iter(&self) -> impl Iterator<Item = UnansweredToolCall> + '_ {
        let tail_split = self.messages.iter().rposition(|message| {
            message.message.role == LlmRole::Assistant
                && message
                    .message
                    .content
                    .iter()
                    .any(|content| matches!(content, LlmContent::ToolCall { .. }))
        });
        let (assistant_content, answered) = match tail_split {
            Some(last_assistant_index)
                if self.messages[last_assistant_index + 1..]
                    .iter()
                    .all(|message| message.message.role == LlmRole::Tool) =>
            {
                let answered: HashSet<&str> = self.messages[last_assistant_index + 1..]
                    .iter()
                    .flat_map(|message| &message.message.content)
                    .filter_map(|content| match content {
                        LlmContent::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
                        _ => None,
                    })
                    .collect();
                (
                    self.messages[last_assistant_index]
                        .message
                        .content
                        .as_slice(),
                    answered,
                )
            },
            _ => (&[][..], HashSet::new()),
        };
        let mut seen = HashSet::new();
        assistant_content
            .iter()
            .filter_map(move |content| match content {
                LlmContent::ToolCall { call_id, name, .. }
                    if !answered.contains(call_id.as_str()) && seen.insert(call_id.as_str()) =>
                {
                    Some(UnansweredToolCall {
                        call_id: call_id.clone(),
                        tool_name: name.clone(),
                    })
                },
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{DurableEvent, DurableEventPayload, StoredEvent, SystemPromptSource},
        llm::LlmTokenUsage,
        types::{SessionId, new_message_id},
    };

    use super::{SessionModelContext, SessionSystemPrompt, apply_event};

    #[test]
    fn usage_remains_anchored_to_covered_messages_until_context_identity_changes() {
        let session_id = SessionId::new("session-context-usage");
        let mut system_prompt = SessionSystemPrompt {
            text: "system".into(),
            extra: None,
            fingerprint: "fingerprint".into(),
            source: SystemPromptSource::Native,
        };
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

        let sid = SessionId::new("session-cache-projection");
        let mut system_prompt = SessionSystemPrompt {
            text: "system".into(),
            extra: None,
            fingerprint: "fp-1".into(),
            source: SystemPromptSource::Native,
        };
        let mut context = SessionModelContext::default();
        let mut seq = 0u64;
        let apply = |seq: &mut u64,
                     system_prompt: &mut SessionSystemPrompt,
                     context: &mut SessionModelContext,
                     payload| {
            *seq += 1;
            apply_event(
                &StoredEvent::new(*seq, DurableEvent::session(sid.clone(), payload)),
                system_prompt,
                context,
            );
        };

        assert!(!context.prompt_locked);
        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::AssistantMessage {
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
            },
        );
        assert!(context.prompt_locked);
        assert_eq!(
            context.messages[0].message.content,
            vec![
                LlmContent::Thinking {
                    thinking: "plan".into(),
                    signature: "sig-1".into(),
                },
                LlmContent::RedactedThinking {
                    data: "opaque".into(),
                },
            ]
        );

        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::ToolCallSettled {
                call_id: astrcode_core::types::ToolCallId::from("call_search"),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
                result: astrcode_core::tool::ToolResult::success("Loaded tools"),
            },
        );
        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::DeferredToolsActivated {
                call_id: Some(astrcode_core::types::ToolCallId::from("call_search")),
                tool_names: vec!["mcp__b".into(), "mcp__a".into(), "mcp__b".into()],
            },
        );
        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::DeferredToolsActivated {
                call_id: None,
                tool_names: vec!["mcp__a".into(), "mcp__c".into()],
            },
        );
        assert_eq!(
            context.activated_deferred_tools,
            vec!["mcp__b", "mcp__a", "mcp__c"]
        );
        assert_eq!(
            context.messages[1].message.content,
            vec![
                LlmContent::ToolResult {
                    tool_call_id: "call_search".into(),
                    content: "Loaded tools".into(),
                    is_error: false,
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__b".into(),
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__a".into(),
                },
            ]
        );

        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::SessionToolsConfigured {
                selection: SessionToolSelection::All { except: vec![] },
            },
        );
        assert!(!context.prompt_locked);

        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(1_500),
                    output_tokens: Some(100),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        );
        assert!(context.prompt_locked);
        assert_eq!(context.usage_deferred_tool_count, 3);

        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::DeferredToolsActivated {
                call_id: None,
                tool_names: vec!["mcp__d".into()],
            },
        );
        assert_eq!(context.activated_deferred_tools.len(), 4);
        assert_eq!(context.usage_deferred_tool_count, 3);

        let rewrite_seq = seq;
        apply(
            &mut seq,
            &mut system_prompt,
            &mut context,
            DurableEventPayload::TranscriptRewritten {
                source_seq: rewrite_seq,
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
            },
        );
        assert!(!context.prompt_locked);
        assert_eq!(context.usage_deferred_tool_count, 0);
    }
}
