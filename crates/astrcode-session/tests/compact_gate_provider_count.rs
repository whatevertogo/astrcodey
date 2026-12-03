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
async fn near_threshold_context_pays_for_provider_count() {
    // 阈值压到地板级,一条短消息的本地估算即可越过 gate。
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

    let result = session
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);
    assert!(
        count_calls.count_calls.load(Ordering::SeqCst) >= 1,
        "crossing the gate floor must consult the provider count"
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
