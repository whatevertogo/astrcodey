//! Auto-compact 门控的 provider count_tokens 调用纪律。
//!
//! 门控必须在「auto-compact 关闭」或「本地估算远低于阈值」时不打 provider
//! count API;只有逼近阈值才为精确性付费。

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use astrcode_context::ContextSettings;
use astrcode_core::{
    event::{DurableEvent, DurableEventPayload},
    llm::{
        LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest, LlmTokenUsage,
        LlmTokenUsageSource, ModelLimits, ProviderInputTokenCount,
    },
    tool::ToolDefinition,
    types::new_turn_id,
};
use astrcode_storage::{SessionEventJournal, SessionReader};
use tokio::sync::mpsc;

mod common;
use common::TestSessionBuilder;

struct CountingLlm {
    count_calls: AtomicUsize,
    request_calls: AtomicUsize,
    /// `count_input_tokens` 的返回值;`None` 模拟不支持精确计数。
    provider_count: Option<u64>,
    exhaust_second_request: bool,
}

#[async_trait::async_trait]
impl LlmProvider for CountingLlm {
    async fn generate_request(
        &self,
        _request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        if self.exhaust_second_request && self.request_calls.fetch_add(1, Ordering::SeqCst) == 1 {
            let _ = tx.send(LlmEvent::ThinkingDelta {
                delta: "unfinished reasoning".into(),
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "length".into(),
            });
            return Ok(rx);
        }
        let _ = tx.send(LlmEvent::ContentDelta { delta: "ok".into() });
        // 携带 usage,避免 turn 在流末走 provider count 的 usage 兜底,
        // 让计数器只反映 compact 门控自身的调用。
        let _ = tx.send(LlmEvent::Usage {
            usage: LlmTokenUsage {
                input_tokens: Some(64),
                output_tokens: Some(2),
                total_tokens: Some(66),
                source: Some(LlmTokenUsageSource::ProviderUsage),
                ..Default::default()
            },
        });
        let _ = tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        });
        Ok(rx)
    }

    async fn count_input_tokens(
        &self,
        _messages: Vec<Arc<LlmMessage>>,
        _tools: Vec<ToolDefinition>,
    ) -> Result<ProviderInputTokenCount, LlmError> {
        self.count_calls.fetch_add(1, Ordering::SeqCst);
        self.provider_count
            .map(ProviderInputTokenCount::provider_count)
            .ok_or_else(|| LlmError::Unsupported {
                message: "count_input_tokens unavailable".into(),
            })
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(1024)
    }
}

fn counting_llm(provider_count: Option<u64>) -> Arc<CountingLlm> {
    Arc::new(CountingLlm {
        count_calls: AtomicUsize::new(0),
        request_calls: AtomicUsize::new(0),
        provider_count,
        exhaust_second_request: false,
    })
}

#[tokio::test]
async fn disabled_auto_compact_never_calls_provider_count() {
    let llm = counting_llm(Some(10));
    let count_calls = Arc::clone(&llm);
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .build()
        .await;

    let result = session
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);
    assert_eq!(count_calls.count_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn small_context_stays_below_the_provider_count_gate() {
    let llm = counting_llm(Some(190_000));
    let count_calls = Arc::clone(&llm);
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: true,
            ..Default::default()
        })
        .build()
        .await;

    let result = session
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);
    assert_eq!(
        count_calls.count_calls.load(Ordering::SeqCst),
        0,
        "far below the threshold, the local anchored estimate must skip provider counting"
    );
}

#[tokio::test]
async fn uncompactable_history_skips_provider_count_while_compactable_pays_for_it() {
    // 阈值压到地板级：首轮没有可压缩前缀时不应打 provider count_tokens；
    // 第二轮具备可压缩历史且越过 gate 时必须咨询 provider count_tokens。
    let llm = counting_llm(Some(190_000));
    let count_calls = Arc::clone(&llm);
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: true,
            compact_threshold_percent: 0.01,
            predictive_compact_enabled: false,
            ..Default::default()
        })
        .build()
        .await;

    let first = session
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(first.output.is_ok(), "{:?}", first.output);
    assert_eq!(
        count_calls.count_calls.load(Ordering::SeqCst),
        0,
        "non-compactable single-message history must not waste provider count_tokens calls"
    );

    let second = session
        .submit("second turn".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(second.output.is_ok(), "{:?}", second.output);
    assert!(
        count_calls.count_calls.load(Ordering::SeqCst) >= 1,
        "crossing the gate floor with compactable history must consult the provider count"
    );
}

#[tokio::test]
async fn reasoning_only_length_retries_after_compaction() {
    let llm = Arc::new(CountingLlm {
        count_calls: AtomicUsize::new(0),
        request_calls: AtomicUsize::new(0),
        provider_count: None,
        exhaust_second_request: true,
    });
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            compact_keep_recent_turns: Some(0),
            ..Default::default()
        })
        .build()
        .await;

    for prompt in ["first", "second"] {
        let result = session
            .submit(prompt.into(), new_turn_id(), None)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        assert_eq!(result.output.unwrap().text, "ok");
    }

    let model = session
        .store
        .session_read_model(session.id())
        .await
        .unwrap();
    assert_eq!(model.model_context.compactions.len(), 1);
}

#[tokio::test]
async fn auto_compact_keeps_usage_anchor_when_provider_count_is_unavailable() {
    let llm = counting_llm(None);
    let session = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: true,
            predictive_compact_enabled: false,
            ..Default::default()
        })
        .build()
        .await;
    session
        .submit("old request".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    session
        .store
        .append_events(vec![DurableEvent::session(
            session.id().clone(),
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(180_000),
                    output_tokens: Some(2),
                    source: Some(LlmTokenUsageSource::ProviderUsage),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        )])
        .await
        .unwrap();

    let result = session
        .submit("continue".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);
    let model = session
        .store
        .session_read_model(session.id())
        .await
        .unwrap();
    assert!(matches!(
        model.model_context.compactions.as_slice(),
        [compact] if compact.strategy == astrcode_core::compaction::CompactStrategy::Auto
    ));
}

#[tokio::test]
async fn single_turn_multi_step_reactive_compaction_recovers_twice_without_deadlock() {
    use astrcode_core::{
        compaction::CompactStrategy,
        runtime_ports::{
            RuntimePortError, ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot,
        },
        tool::{
            Tool, ToolError, ToolExecutionContext, ToolExecutionResult, ToolOrigin,
            ToolPlanningContext, ToolResult, access::ToolPlan,
        },
    };

    struct StaticCatalog(Vec<Arc<dyn Tool>>);

    #[async_trait::async_trait]
    impl ToolCatalogProvider for StaticCatalog {
        fn revision(&self) -> u64 {
            1
        }

        async fn tool_catalog(
            &self,
            _scope: &ToolCatalogScope,
        ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
            Ok(ToolCatalogSnapshot::complete(1, self.0.clone()))
        }
    }

    struct EchoTool;

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "echo_probe".into(),
                description: "echo".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "step": { "type": "string" } },
                    "required": ["step"]
                }),
                strict: false,
                origin: ToolOrigin::Bundled,
            }
        }

        async fn plan(
            &self,
            _arguments: &serde_json::Value,
            _ctx: &ToolPlanningContext,
        ) -> Result<ToolPlan, ToolError> {
            Ok(ToolPlan::default())
        }

        async fn execute(
            &self,
            arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolExecutionResult, ToolError> {
            Ok(ToolResult::success(format!("result for {arguments}")).into())
        }
    }

    struct MultiOverflowSingleTurnLlm {
        main_calls: AtomicUsize,
    }

    fn is_compact_request(messages: &[Arc<LlmMessage>]) -> bool {
        messages.last().is_some_and(|message| {
            message
                .joined_display_text("\n")
                .contains("You are compacting the conversation above")
        })
    }

    fn valid_summary() -> &'static str {
        "<analysis>ok</analysis>\n<summary>\n1. Primary Request and Intent:\n   solve\n2. Key \
         Technical Concepts:\n   - compact\n3. Files and Code Sections:\n   - none\n4. Errors and \
         fixes:\n   - none\n5. Problem Solving:\n   progress\n6. All user messages:\n   - solve \
         long task\n7. Pending Tasks:\n   - finish\n8. Current Work:\n   stepping\n9. Optional \
         Next Step:\n   - continue\n</summary>"
    }

    #[async_trait::async_trait]
    impl LlmProvider for MultiOverflowSingleTurnLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let (tx, rx) = mpsc::unbounded_channel();
            if is_compact_request(&request.messages) {
                let _ = tx.send(LlmEvent::ContentDelta {
                    delta: valid_summary().into(),
                });
                let _ = tx.send(LlmEvent::Done {
                    finish_reason: "stop".into(),
                });
                return Ok(rx);
            }

            let call = self.main_calls.fetch_add(1, Ordering::SeqCst);
            match call {
                0 | 1 | 3 | 4 => {
                    let call_id = format!("call-{call}");
                    let _ = tx.send(LlmEvent::ToolCallStart {
                        call_id,
                        name: "echo_probe".into(),
                        arguments: format!(r#"{{"step":"s{call}"}}"#),
                    });
                    let _ = tx.send(LlmEvent::Done {
                        finish_reason: "tool_calls".into(),
                    });
                },
                // 第 3 次与第 6 次主请求均模拟上下文窗口溢出，验证单 turn 内多次 reactive compact
                // 均可恢复。
                2 | 5 => {
                    return Err(LlmError::ContextWindowExceeded {
                        message: "prompt too long".into(),
                    });
                },
                _ => {
                    let _ = tx.send(LlmEvent::ContentDelta {
                        delta: "all steps finished".into(),
                    });
                    let _ = tx.send(LlmEvent::Done {
                        finish_reason: "stop".into(),
                    });
                },
            }
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(100_000)
        }
    }

    let llm = Arc::new(MultiOverflowSingleTurnLlm {
        main_calls: AtomicUsize::new(0),
    });
    let session = TestSessionBuilder::new(llm)
        .tool_catalog(Arc::new(StaticCatalog(vec![Arc::new(EchoTool)])))
        .context(ContextSettings {
            auto_compact_enabled: false,
            compact_keep_recent_turns: Some(1),
            ..Default::default()
        })
        .build()
        .await;

    let result = session
        .submit("solve long task".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(result.output.unwrap().text, "all steps finished");

    let model = session
        .store
        .session_read_model(session.id())
        .await
        .unwrap();
    assert_eq!(model.model_context.compactions.len(), 2);
    assert!(
        model
            .model_context
            .compactions
            .iter()
            .all(|compact| compact.strategy == CompactStrategy::ReactivePromptTooLong)
    );
}
