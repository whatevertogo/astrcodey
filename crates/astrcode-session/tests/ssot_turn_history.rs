//! SSOT Route A 行为回归：turn 历史仅来自 EventLog projection。

use std::sync::Arc;

use astrcode_core::{
    config::ContextSettings,
    event::DurableEventPayload,
    llm::{
        LlmContent, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRole, LlmTokenUsage,
        LlmTokenUsageSource, ModelLimits, ProviderInputTokenCount, testing::ScriptedLlm,
    },
    tool::ToolDefinition,
    types::new_turn_id,
};
use astrcode_session_projection::SessionReadModel;
use astrcode_storage::EventReader;
use tokio::sync::mpsc;

mod common;
use common::TestSessionBuilder;

trait ProviderMessages {
    fn provider_messages(&self) -> Vec<LlmMessage>;
}

impl ProviderMessages for SessionReadModel {
    fn provider_messages(&self) -> Vec<LlmMessage> {
        astrcode_core::llm::provider_visible_messages(
            self.model_context
                .messages
                .iter()
                .map(|message| (*message.message).clone())
                .collect(),
        )
    }
}

/// 第一轮请求两个工具,第二轮给出最终回答。
fn tool_loop_llm() -> ScriptedLlm {
    ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "call-a".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "call-b".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "final answer".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ])
}

#[tokio::test]
async fn ssot_tool_loop_projection_matches_provider_messages() {
    let llm = Arc::new(tool_loop_llm());
    let session = TestSessionBuilder::new(llm).build().await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("run tools".into(), turn_id, None)
        .await
        .unwrap();
    let result = handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let events = session.store.replay_events(session.id()).await.unwrap();
    let assistant_index = events
        .iter()
        .position(|event| matches!(event.payload, DurableEventPayload::AssistantMessage { .. }))
        .expect("tool-only turn must persist assistant shell");
    let first_tool_index = events
        .iter()
        .position(|event| matches!(event.payload, DurableEventPayload::ToolCallRequested { .. }))
        .expect("tool requests must be persisted");
    assert!(
        assistant_index < first_tool_index,
        "tool-only turn must persist assistant shell before ToolCallRequested"
    );

    let model = session.read_model().await.unwrap();
    let messages = model.provider_messages();
    let user_count = messages.iter().filter(|m| m.role == LlmRole::User).count();
    assert!(user_count >= 1);
    let assistant_with_tools = messages.iter().any(|message| {
        message.role == LlmRole::Assistant
            && message.content.iter().any(|c| {
                matches!(
                    c,
                    LlmContent::ToolCall { provider_call_id: Some(id), .. } if id == "call-a"
                )
            })
            && message.content.iter().any(|c| {
                matches!(
                    c,
                    LlmContent::ToolCall { provider_call_id: Some(id), .. } if id == "call-b"
                )
            })
    });
    assert!(assistant_with_tools, "expected merged assistant+tool_calls");
    let tool_results = messages.iter().filter(|m| m.role == LlmRole::Tool).count();
    assert_eq!(tool_results, 2, "expected two tool result messages");
    assert!(
        messages.iter().any(|m| m.role == LlmRole::Assistant
            && m.joined_display_text("\n").contains("final answer")),
        "expected final assistant text in projection"
    );
}


#[tokio::test]
async fn repeated_provider_ids_have_distinct_runtime_calls_and_one_settlement_each() {
    let call = || {
        vec![
            LlmEvent::ToolCallStart {
                call_id: "0".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ]
    };
    let reply = || {
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ]
    };
    let llm = Arc::new(ScriptedLlm::new(vec![
        call(),
        call(),
        reply(),
        call(),
        call(),
        reply(),
    ]));
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .build()
        .await;
    for _ in 0..2 {
        let result = session
            .submit("run".into(), new_turn_id(), None)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        assert!(result.output.is_ok(), "{:?}", result.output);
    }
    let events = session.store.replay_events(session.id()).await.unwrap();
    let calls = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::ToolCallRequested {
                call_id,
                provider_call_id,
                ..
            } => {
                assert_eq!(provider_call_id, "0");
                Some(call_id.clone())
            },
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        calls.len(),
        4,
        "two calls in each turn have distinct runtime identities"
    );
    let turns = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::ToolCallRequested { .. } => event.turn_id.clone(),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(turns.len(), 2, "provider IDs repeat across turns too");
    for call_id in calls {
        assert_eq!(events.iter().filter(|event| matches!(&event.payload, DurableEventPayload::ToolCallSettled { call_id: settled, .. } if settled == &call_id)).count(), 1);
    }
}

struct FailingGenerateLlm;

#[async_trait::async_trait]
impl LlmProvider for FailingGenerateLlm {
    async fn generate_request(
        &self,
        _request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        Err(LlmError::ClientError {
            status: 429,
            message: "Too Many Requests".into(),
        })
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

#[tokio::test]
async fn provider_start_error_is_persisted_as_durable_error() {
    let session = TestSessionBuilder::new(Arc::new(FailingGenerateLlm))
        .build()
        .await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("trigger provider error".into(), turn_id, None)
        .await
        .unwrap();

    let result = handle.wait().await.unwrap();
    assert!(result.output.is_err(), "{:?}", result.output);

    let events = session.store.replay_events(session.id()).await.unwrap();
    let errors = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::ErrorOccurred { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "expected one durable ErrorOccurred");
    assert!(errors[0].contains("Too Many Requests"));
    assert_eq!(events.iter().filter(|event| matches!(&event.payload,
        DurableEventPayload::AssistantAttemptSettled { outcome: astrcode_core::event::AssistantAttemptOutcome::Failed { error }, .. } if error.contains("Too Many Requests"))).count(), 1);
}

/// 携带完整 token usage;上下文窗口 12345 与断言耦合。
fn usage_llm() -> ScriptedLlm {
    ScriptedLlm::always(vec![
        LlmEvent::Usage {
            usage: LlmTokenUsage {
                input_tokens: Some(100),
                cached_input_tokens: Some(64),
                cache_creation_input_tokens: None,
                input_accounting: Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive),
                output_tokens: Some(20),
                reasoning_output_tokens: Some(5),
                total_tokens: Some(120),
                source: None,
            },
        },
        LlmEvent::ContentDelta { delta: "ok".into() },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ])
    .with_limits(ModelLimits {
        max_input_tokens: 12345,
        max_output_tokens: 4096,
    })
}

#[tokio::test]
async fn top_level_turn_persists_the_current_main_model_before_running() {
    let session = TestSessionBuilder::new(Arc::new(usage_llm())).build().await;
    let mut effective = session.services.read_effective().as_ref().clone();
    effective.llm.model_id = "new-main-model".into();
    // 默认 extension ports 无真实 runner,extension epoch 恒为 0。
    session
        .services
        .publish_runtime_generation_for_extension(effective, session.services.llm(), 0);

    let handle = session
        .submit("use current model".into(), new_turn_id(), None)
        .await
        .unwrap();
    assert!(handle.wait().await.unwrap().output.is_ok());

    assert_eq!(
        session.read_model().await.unwrap().identity.model_id,
        "new-main-model"
    );
    let model_changes = session
        .store
        .replay_events(session.id())
        .await
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.payload, DurableEventPayload::ModelIdChanged { .. }))
        .count();
    assert_eq!(model_changes, 1);
}

#[tokio::test]
async fn token_usage_is_persisted_as_durable_event() {
    let session = TestSessionBuilder::new(Arc::new(usage_llm())).build().await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("record usage".into(), turn_id, None)
        .await
        .unwrap();
    let result = handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let events = session.store.replay_events(session.id()).await.unwrap();
    let assistant_completed_index = events
        .iter()
        .position(|event| matches!(event.payload, DurableEventPayload::AssistantMessage { .. }))
        .expect("expected AssistantMessageCompleted event");
    let token_usage_index = events
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                DurableEventPayload::TokenUsageRecorded { .. }
            )
        })
        .expect("expected TokenUsageRecorded event");
    assert!(
        token_usage_index > assistant_completed_index,
        "TokenUsageRecorded should be written after AssistantMessageCompleted"
    );

    let token_usage = match &events[token_usage_index].payload {
        DurableEventPayload::TokenUsageRecorded {
            usage,
            model_context_window,
        } => Some((usage, model_context_window)),
        _ => None,
    };

    let Some((usage, model_context_window)) = token_usage else {
        panic!("expected TokenUsageRecorded event");
    };
    assert_eq!(*model_context_window, 12345);
    assert_eq!(usage.input_tokens, Some(100));
    assert_eq!(usage.cached_input_tokens, Some(64));
    assert_eq!(usage.output_tokens, Some(20));
    assert_eq!(usage.reasoning_output_tokens, Some(5));
    assert_eq!(usage.total_tokens, Some(120));
}

struct NoUsageCountingLlm;

#[async_trait::async_trait]
impl LlmProvider for NoUsageCountingLlm {
    async fn generate_request(
        &self,
        _request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(LlmEvent::ContentDelta { delta: "ok".into() });
        let _ = tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        });
        Ok(rx)
    }

    async fn count_input_tokens(
        &self,
        _messages: Vec<Arc<LlmMessage>>,
        _tools: Arc<[ToolDefinition]>,
    ) -> Result<ProviderInputTokenCount, LlmError> {
        Ok(ProviderInputTokenCount::provider_count(321))
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits {
            max_input_tokens: 12345,
            max_output_tokens: 4096,
        }
    }
}

#[tokio::test]
async fn token_usage_missing_stream_usage_records_provider_count_fallback() {
    let session = TestSessionBuilder::new(Arc::new(NoUsageCountingLlm))
        .build()
        .await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("record fallback usage".into(), turn_id, None)
        .await
        .unwrap();
    let result = handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let events = session.store.replay_events(session.id()).await.unwrap();
    let usage = events
        .iter()
        .find_map(|event| match &event.payload {
            DurableEventPayload::TokenUsageRecorded { usage, .. } => Some(usage),
            _ => None,
        })
        .expect("expected fallback TokenUsageRecorded event");

    assert_eq!(usage.input_tokens, Some(321));
    assert_eq!(usage.cached_input_tokens, None);
    assert_eq!(usage.cache_creation_input_tokens, None);
    assert_eq!(usage.output_tokens, None);
    assert_eq!(
        usage.source,
        Some(LlmTokenUsageSource::ProviderCountFallback)
    );
}

/// 第一轮思维链 + 工具调用,第二轮完成。
fn thinking_tools_llm() -> ScriptedLlm {
    ScriptedLlm::new(vec![
        vec![
            LlmEvent::ThinkingDelta {
                delta: "private reasoning".into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "call-1".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ])
    .with_limits(ModelLimits::testing(4096))
}

#[tokio::test]
async fn ssot_thinking_and_tools_merge_in_projection() {
    let session = TestSessionBuilder::new(Arc::new(thinking_tools_llm()))
        .build()
        .await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("think then tool".into(), turn_id, None)
        .await
        .unwrap();
    let _ = handle.wait().await.unwrap();

    let messages = session.read_model().await.unwrap().provider_messages();
    let merged = messages.iter().find(|message| {
        message.role == LlmRole::Assistant
            && message.reasoning_content.as_deref() == Some("private reasoning")
            && message
                .content
                .iter()
                .any(|c| matches!(c, LlmContent::ToolCall { .. }))
    });
    assert!(
        merged.is_some(),
        "expected reasoning_content merged with tool_calls on one assistant message"
    );
}

/// 第一轮结束工具参数生成,第二轮完成回复。
fn completed_tool_call_llm() -> ScriptedLlm {
    ScriptedLlm::new(vec![
        vec![
            LlmEvent::ContentDelta {
                delta: "checking".into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "call-early".into(),
                name: "unknown_tool".into(),
                arguments: "{}".into(),
            },
            LlmEvent::ToolCallArgumentsCompleted {
                call_id: "call-early".into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ])
    .with_limits(ModelLimits::testing(4096))
}

#[tokio::test]
async fn ssot_tool_request_is_durable_after_assistant_message() {
    let session = TestSessionBuilder::new(Arc::new(completed_tool_call_llm()))
        .build()
        .await;
    let turn_id = new_turn_id();
    let handle = session
        .submit("trigger tool".into(), turn_id, None)
        .await
        .unwrap();
    let _ = handle.wait().await.unwrap();

    let events = session.store.replay_events(session.id()).await.unwrap();
    let assistant_completed_index = events
        .iter()
        .position(|event| matches!(event.payload, DurableEventPayload::AssistantMessage { .. }))
        .expect("assistant message should be durable before tool request");
    let tool_requested_index = events
        .iter()
        .position(|event| matches!(event.payload, DurableEventPayload::ToolCallRequested { .. }))
        .expect("tool request should be durable");
    assert!(
        assistant_completed_index < tool_requested_index,
        "ToolCallRequested must not be persisted before assistant_message_completed"
    );

    let provider_messages = session.read_model().await.unwrap().provider_messages();
    let runtime_id = events
        .iter()
        .find_map(|event| match &event.payload {
            DurableEventPayload::ToolCallRequested {
                call_id,
                provider_call_id,
                ..
            } if provider_call_id == "call-early" => Some(call_id.to_string()),
            _ => None,
        })
        .unwrap();
    assert!(
        provider_messages.iter().any(|message| {
            message.role == LlmRole::Assistant && message.content.iter().any(|content| {
                matches!(
                    content,
                    LlmContent::ToolCall { provider_call_id: Some(id), .. } if id == "call-early"
                )
            })
        }),
        "provider history should retain assistant tool call"
    );
    assert!(
        provider_messages.iter().any(|message| {
            message.role == LlmRole::Tool
                && message.content.iter().any(|content| {
                    matches!(
                        content,
                        LlmContent::ToolResult { tool_call_id, .. } if tool_call_id == &runtime_id
                    )
                })
        }),
        "provider history should retain tool result"
    );
}
