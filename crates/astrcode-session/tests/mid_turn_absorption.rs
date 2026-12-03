//! Mid-turn 输入的 accepted→absorbed 管线回归(写入侧协议合法性)。
//!
//! 事故场景:工具轮次未结算时用户插话,若 `UserMessage` 直接按到达顺序落盘,会把
//! transcript 切成「assistant tool_calls → user → tool results」的非法序列。接受与吸收
//! 分离后,`UserMessage` 只能在 step 边界(工具结果配对落盘之后)由被归属的 turn 提交。

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::ContextSettings,
    event::{DurableEventPayload, Event, EventPayload},
    llm::{LlmContent, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRole, ModelLimits},
    runtime_ports::{RuntimePortError, ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot},
    tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolOrigin, access::ToolPlan},
    types::{TurnId, new_turn_id},
    user_input::UserInput,
};
use astrcode_storage::EventReader;
use tokio::sync::{Notify, Semaphore, mpsc};

mod common;
use common::{TestSession, TestSessionBuilder};

struct SlowTool {
    release: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "slow_tool".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Extension,
        }
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &astrcode_core::tool::ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        Ok(ToolPlan::default())
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<astrcode_core::tool::ToolExecutionResult, ToolError> {
        self.release.acquire().await.unwrap().forget();
        Ok(astrcode_core::tool::ToolResult::success("slow result").into())
    }
}

struct SlowToolCatalog {
    release: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl ToolCatalogProvider for SlowToolCatalog {
    fn revision(&self) -> u64 {
        1
    }

    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(
            self.revision(),
            vec![Arc::new(SlowTool {
                release: Arc::clone(&self.release),
            })],
        ))
    }
}

/// 第一轮请求一个慢工具;后续轮记录 provider 可见请求消息后正常收尾。
struct ToolThenRecordLlm {
    calls: AtomicUsize,
    recorded_requests: Mutex<Vec<Vec<LlmMessage>>>,
}

#[async_trait::async_trait]
impl LlmProvider for ToolThenRecordLlm {
    async fn generate_request(
        &self,
        request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let round = self.calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_requests.lock().unwrap().push(
            request
                .messages
                .iter()
                .map(|message| (**message).clone())
                .collect(),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        if round == 0 {
            let _ = tx.send(LlmEvent::ToolCallStart {
                call_id: "call-slow".into(),
                name: "slow_tool".into(),
                arguments: "{}".into(),
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            });
        } else {
            let _ = tx.send(LlmEvent::ContentDelta {
                delta: "final answer".into(),
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            });
        }
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

/// 首次调用挂起直到放行,用于让 turn 在注入窗口内保持活跃。
struct GatedStopLlm {
    calls: AtomicUsize,
    entered: Notify,
    release: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl LlmProvider for GatedStopLlm {
    async fn generate_request(
        &self,
        _request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(LlmEvent::ContentDelta {
            delta: "done".into(),
        });
        let _ = tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        });
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

async fn spawn_test_session(
    llm: Arc<dyn LlmProvider>,
    tool_catalog: Arc<dyn ToolCatalogProvider>,
) -> TestSession {
    // 禁用 auto-compact:本测试断言精确的 provider 请求轮次,压缩会重写 transcript。
    TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .tool_catalog(tool_catalog)
        .with_event_channel()
        .build()
        .await
}

async fn wait_for_durable_event(
    events_rx: &mut mpsc::UnboundedReceiver<Arc<Event>>,
    matches: impl Fn(&DurableEventPayload) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events_rx.recv().await {
            if let EventPayload::Durable(payload) = &event.payload
                && matches(payload)
            {
                return;
            }
        }
        panic!("event channel closed before matching durable event arrived");
    })
    .await
    .expect("timed out waiting for durable event");
}

#[tokio::test]
async fn mid_turn_input_is_absorbed_after_tool_round_settles() {
    let tool_release = Arc::new(Semaphore::new(0));
    let llm = Arc::new(ToolThenRecordLlm {
        calls: AtomicUsize::new(0),
        recorded_requests: Mutex::new(Vec::new()),
    });
    let provider: Arc<dyn LlmProvider> = llm.clone();
    let mut harness = spawn_test_session(
        provider,
        Arc::new(SlowToolCatalog {
            release: Arc::clone(&tool_release),
        }),
    )
    .await;
    let mut events_rx = harness.events_rx.take().unwrap();
    let sid = harness.id().clone();

    let turn_id = new_turn_id();
    let handle = harness
        .submit("run the slow tool".into(), turn_id.clone(), None)
        .await
        .unwrap();

    // 工具执行中(轮次未结算)注入:只落 UserInputAccepted,不进 transcript。
    wait_for_durable_event(&mut events_rx, |payload| {
        matches!(payload, DurableEventPayload::ToolCallRequested { .. })
    })
    .await;
    let accepted = harness
        .emit_durable(
            Some(&turn_id),
            DurableEventPayload::UserInputAccepted {
                input: UserInput::text_only("steer note"),
            },
        )
        .await
        .unwrap();
    let model = harness.read_model().await.unwrap();
    assert!(
        !model.model_context.messages.iter().any(|message| {
            message.message.role == LlmRole::User
                && message.message.joined_display_text("\n") == "steer note"
        }),
        "accepted input must not enter the transcript before absorption"
    );
    let pending = &model.execution.pending_inputs;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].turn_id.as_ref(), Some(&turn_id));
    assert_eq!(pending[0].accepted_seq, accepted.seq);

    tool_release.add_permits(1);
    let result = handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let events = harness.store.replay_events(&sid).await.unwrap();
    let seq_of = |matches: &dyn Fn(&DurableEventPayload) -> bool| {
        events
            .iter()
            .find(|event| matches(&event.payload))
            .map(|event| event.seq)
            .unwrap()
    };
    let tool_completed_seq =
        seq_of(&|payload| matches!(payload, DurableEventPayload::ToolCallSettled { .. }));
    let absorbed = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. } if text == "steer note"
            )
        })
        .expect("absorbed UserMessage must be durable");
    assert!(
        absorbed.seq > tool_completed_seq,
        "UserMessage must land after the tool round settled"
    );
    assert_eq!(absorbed.turn_id.as_ref(), Some(&turn_id));
    let DurableEventPayload::UserMessage { accepted_seq, .. } = &absorbed.payload else {
        unreachable!()
    };
    assert_eq!(
        *accepted_seq,
        Some(accepted.seq),
        "absorption must link back to the accepted seq"
    );
    assert!(
        harness
            .read_model()
            .await
            .unwrap()
            .execution
            .pending_inputs
            .is_empty(),
        "absorption must consume the pending input"
    );

    // 第二轮 provider 请求必须看到完整且协议合法的上下文:
    // assistant tool_calls 与其 tool results 之间不得插入 user 消息。
    let requests = llm.recorded_requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "tool round then final answer");
    let messages = &requests[1];
    let assistant_pos = messages
        .iter()
        .position(|message| {
            message.role == LlmRole::Assistant
                && message.content.iter().any(|content| {
                    matches!(
                        content,
                        LlmContent::ToolCall {
                            call_id,
                            provider_call_id,
                            ..
                        } if provider_call_id.as_deref() == Some("call-slow")
                            || call_id == "call-slow"
                    )
                })
        })
        .expect("assistant tool call must be visible to the provider");
    assert!(
        matches!(
            messages.get(assistant_pos + 1),
            Some(message) if message.role == LlmRole::Tool
        ),
        "tool result must immediately follow the assistant tool call: {messages:?}"
    );
    let note_pos = messages
        .iter()
        .position(|message| {
            message.role == LlmRole::User && message.joined_display_text("\n") == "steer note"
        })
        .expect("absorbed input must be visible to the provider");
    assert!(
        note_pos > assistant_pos + 1,
        "user message must appear after the tool result, never inside the tool round"
    );
}

#[tokio::test]
async fn accepted_input_attributed_to_another_turn_is_not_absorbed() {
    let llm_release = Arc::new(Semaphore::new(0));
    let llm = Arc::new(GatedStopLlm {
        calls: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Arc::clone(&llm_release),
    });
    let provider: Arc<dyn LlmProvider> = llm.clone();
    let harness = spawn_test_session(
        provider,
        Arc::new(SlowToolCatalog {
            release: Arc::new(Semaphore::new(0)),
        }),
    )
    .await;
    let sid = harness.id().clone();

    let entered = llm.entered.notified();
    let turn_id = new_turn_id();
    let handle = harness
        .submit("start turn a".into(), turn_id.clone(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("turn a must reach the provider");

    // 归属给其它(已结束)turn 的 accepted 输入:turn A 不得吸收。
    let foreign_turn: TurnId = new_turn_id();
    harness
        .emit_durable(
            Some(&foreign_turn),
            DurableEventPayload::UserInputAccepted {
                input: UserInput::text_only("attributed to a finished turn"),
            },
        )
        .await
        .unwrap();

    llm_release.add_permits(1);
    let result = handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let events = harness.store.replay_events(&sid).await.unwrap();
    assert!(
        !events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::UserMessage { text, .. }
                if text == "attributed to a finished turn"
        )),
        "turn A must not absorb an input attributed to another turn"
    );
    assert_eq!(
        llm.calls.load(Ordering::SeqCst),
        1,
        "no extra step should run for foreign-attributed input"
    );
    let pending = &harness.read_model().await.unwrap().execution.pending_inputs;
    assert_eq!(
        pending.len(),
        1,
        "foreign input stays queued for FIFO start"
    );
    assert_eq!(pending[0].turn_id.as_ref(), Some(&foreign_turn));
}
