//! Session / Turn 行为矩阵回归测试（Phase 0）。

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::{
        EffectiveConfig, ExtensionSettings, LlmSettings, ProviderAuthScheme, ProviderWireFormat,
    },
    event::{DurableEvent, DurableEventPayload, StoredEvent},
    llm::{
        LlmContent, LlmError, LlmEvent, LlmProvider, LlmRole, ModelLimits,
        testing::{PendingLlm, ScriptedLlm},
    },
    types::{SessionId, ToolCallId, new_message_id, new_session_id, new_turn_id},
};
use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCapability, ExtensionError, ExtensionManifest, Registrar,
        UserMessageEnvelopeContext, UserMessageEnvelopeHandler, UserMessageEnvelopeResult,
    },
};
use astrcode_extensions::{runner::ExtensionRunner, testing::extension_runner_with_extensions};
use astrcode_runtime::test_support::{
    DeliveryOutcome, InputDelivery, MAX_PENDING_INPUTS_PER_SESSION, MAX_PROMPT_TEXT_BYTES,
    SessionManager, TurnScheduleError, TurnScheduler, session_started_event_for_test,
};
use astrcode_storage::{
    EventReader, SessionBlobStore, SessionEventJournal, SessionPathResolver, SessionReader,
    SessionStore, StorageError, ToolResultArtifactInput, ToolResultArtifactRef,
    ToolResultArtifactStore, in_memory::InMemoryEventStore,
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot};

/// 在 `sync_durable_events` 上插入一次性暂停点，不侵入生产代码即可在 `TurnOwner`
/// 的 `Settling` 阶段做确定性并发测试。
struct SyncBarrierStore {
    inner: InMemoryEventStore,
    pause_next: AsyncMutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl SyncBarrierStore {
    fn new() -> Self {
        Self {
            inner: InMemoryEventStore::new(),
            pause_next: AsyncMutex::new(None),
        }
    }

    async fn arm_sync_pause(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.pause_next.lock().await = Some((reached_tx, release_rx));
        (reached_rx, release_tx)
    }
}

#[async_trait::async_trait]
impl EventReader for SyncBarrierStore {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.replay_events(session_id).await
    }

    async fn latest_cursor(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<astrcode_core::types::Cursor>, StorageError> {
        self.inner.latest_cursor(session_id).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        self.inner.list_sessions().await
    }
}

#[async_trait::async_trait]
impl SessionReader for SyncBarrierStore {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<astrcode_session_projection::SessionReadModel>, StorageError> {
        self.inner.session_read_model(session_id).await
    }

    async fn list_session_summaries(
        &self,
    ) -> Result<Vec<astrcode_session_projection::SessionSummary>, StorageError> {
        self.inner.list_session_summaries().await
    }
}

#[async_trait::async_trait]
impl SessionPathResolver for SyncBarrierStore {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<std::path::PathBuf>, StorageError> {
        self.inner.session_store_dir(session_id).await
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<Option<std::path::PathBuf>, StorageError> {
        self.inner
            .planned_session_store_dir(session_id, working_dir, parent_session_id, source_extension)
            .await
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactStore for SyncBarrierStore {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<astrcode_core::tool::ToolResultArtifactSlice, StorageError> {
        self.inner
            .read_tool_result_artifact(session_id, artifact_id, byte_offset, max_bytes)
            .await
    }

    async fn write_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, StorageError> {
        self.inner
            .write_tool_result_artifact(session_id, artifact)
            .await
    }
}

#[async_trait::async_trait]
impl SessionEventJournal for SyncBarrierStore {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.inner.create_session(event).await
    }

    async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.inner.append_event(event).await
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.append_events(events).await
    }

    async fn append_events_and_sync(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.append_events_and_sync(events).await
    }

    async fn sync_durable_events(&self, session_id: &SessionId) -> Result<(), StorageError> {
        let pause = self.pause_next.lock().await.take();
        if let Some((reached, release)) = pause {
            let _ = reached.send(());
            let _ = release.await;
        }
        self.inner.sync_durable_events(session_id).await
    }

    async fn retry_uncertain_sync(
        &self,
        session_id: &SessionId,
        expected_through_seq: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner
            .retry_uncertain_sync(session_id, expected_through_seq)
            .await
    }

    async fn ensure_no_uncertain_durability(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        self.inner.ensure_no_uncertain_durability(session_id).await
    }
}

#[async_trait::async_trait]
impl SessionBlobStore for SyncBarrierStore {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<astrcode_core::blob::SessionBlobRef, StorageError> {
        self.inner.write_session_blob(session_id, bytes).await
    }

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError> {
        self.inner.read_session_blob(session_id, blob_id).await
    }
}

#[async_trait::async_trait]
impl SessionStore for SyncBarrierStore {
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.inner.delete_session(session_id).await
    }
}

struct GateFirstLlm {
    calls: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
}
struct FailSecondEnvelope {
    calls: Arc<AtomicUsize>,
}
struct FailSecondEnvelopeHandler {
    calls: Arc<AtomicUsize>,
}

fn static_text_llm() -> ScriptedLlm {
    ScriptedLlm::always(vec![
        LlmEvent::ContentDelta { delta: "ok".into() },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ])
}

#[async_trait::async_trait]
impl LlmProvider for GateFirstLlm {
    async fn generate_request(
        &self,
        _request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            self.release.acquire().await.unwrap().forget();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        });
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits {
            max_input_tokens: 200000,
            max_output_tokens: 1024,
        }
    }
}

#[async_trait::async_trait]
impl Extension for FailSecondEnvelope {
    fn manifest(&self) -> ExtensionManifest {
        manifest("fail-second-envelope")
            .version("test")
            .description("Turn scheduler envelope failure test extension")
            .capability(ExtensionCapability::ProviderRequest)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.on_user_message_envelope(
            0,
            Arc::new(FailSecondEnvelopeHandler {
                calls: Arc::clone(&self.calls),
            }),
        );
    }
}

#[async_trait::async_trait]
impl UserMessageEnvelopeHandler for FailSecondEnvelopeHandler {
    async fn handle(
        &self,
        ctx: UserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, ExtensionError> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        if ctx.text() == "rejected" {
            return Ok(UserMessageEnvelopeResult::Block {
                reason: "input rejected by test hook".into(),
            });
        }
        if call == 2 {
            return Err(ExtensionError::Timeout(1));
        }
        Ok(UserMessageEnvelopeResult::Allow)
    }
}

async fn seed_session(store: &Arc<dyn SessionStore>) -> SessionId {
    let sid = new_session_id();
    store
        .create_session(session_started_event_for_test(sid.clone(), ".", "mock"))
        .await
        .unwrap();
    sid
}

fn build_scheduler(store: Arc<dyn SessionStore>) -> TurnScheduler {
    build_scheduler_with_llm(store, Arc::new(static_text_llm()))
}

fn build_scheduler_with_llm(
    store: Arc<dyn SessionStore>,
    llm: Arc<dyn LlmProvider>,
) -> TurnScheduler {
    let extension_runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
    build_scheduler_with_runtime(store, llm, extension_runner)
}

fn build_scheduler_with_runtime(
    store: Arc<dyn SessionStore>,
    llm: Arc<dyn LlmProvider>,
    extension_runner: Arc<ExtensionRunner>,
) -> TurnScheduler {
    let effective = EffectiveConfig {
        llm: LlmSettings {
            provider_kind: "mock".into(),
            base_url: String::new(),
            api_key: String::new(),
            wire_format: ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: ProviderAuthScheme::Bearer,
            model_id: "mock".into(),
            max_tokens: 1024,
            context_limit: 1024,
            connect_timeout_secs: 1,
            read_timeout_secs: 1,
            max_retries: 0,
            retry_base_delay_ms: 0,
            supports_prompt_cache_key: false,
            supports_stream_usage: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking: Default::default(),
            thinking_capability: None,
            thinking_configured: false,
        },
        context: Default::default(),
        agent: Default::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
        extensions: ExtensionSettings::default(),
    };
    let capabilities = astrcode_runtime::test_support::assemble_session_runtime_services_for_test(
        llm,
        effective,
        extension_runner.clone(),
    );
    let session_manager = Arc::new(SessionManager::new(
        Arc::clone(&store),
        capabilities,
        vec![],
    ));
    let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
    scheduler.as_ref().clone()
}

#[tokio::test]
async fn concurrent_start_accepts_only_one_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    let first_scheduler = scheduler.clone();
    let first_sid = sid.clone();
    let first = tokio::spawn(async move {
        first_scheduler
            .deliver_input(first_sid, "first".into(), InputDelivery::StartNew)
            .await
    });
    let second_scheduler = scheduler.clone();
    let second_sid = sid.clone();
    let second = tokio::spawn(async move {
        second_scheduler
            .deliver_input(second_sid, "second".into(), InputDelivery::StartNew)
            .await
    });

    let outcomes = [first.await.unwrap(), second.await.unwrap()];
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| {
                matches!(result.as_ref(), Err(TurnScheduleError::TurnAlreadyRunning))
            })
            .count(),
        1
    );

    let events = store.replay_events(&sid).await.unwrap();
    let user_messages = events
        .iter()
        .filter(|event| matches!(event.payload, DurableEventPayload::UserMessage { .. }))
        .count();
    assert_eq!(user_messages, 1);

    scheduler.abort(&sid).await.unwrap();
}

#[tokio::test]
async fn running_inject_is_accepted_for_the_active_turn_then_absorbed() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let release = Arc::new(Semaphore::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let scheduler = build_scheduler_with_llm(
        Arc::clone(&store),
        Arc::new(GateFirstLlm {
            calls: Arc::clone(&calls),
            release: Arc::clone(&release),
        }),
    );
    let sid = seed_session(&store).await;

    let DeliveryOutcome::Started { turn_id } = scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap()
    else {
        panic!("expected Started");
    };
    // 等 turn 进入首个 provider 调用：step 0 的吸收点已过，inject 必然落在 step 内部。
    for _ in 0..100 {
        if calls.load(Ordering::Acquire) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(calls.load(Ordering::Acquire) > 0, "turn must be active");

    let outcome = scheduler
        .deliver_input(
            sid.clone(),
            "inject me".into(),
            InputDelivery::InjectIfRunningElseStart,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        DeliveryOutcome::Injected {
            turn_id: turn_id.clone()
        }
    );

    // 接受 ≠ 进入 transcript：只落归属活跃 turn 的 UserInputAccepted。
    let events = store.replay_events(&sid).await.unwrap();
    let accepted = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserInputAccepted { input } if input.text == "inject me"
            )
        })
        .expect("inject must durably accept the input");
    assert_eq!(accepted.turn_id.as_ref(), Some(&turn_id));
    assert!(
        !events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::UserMessage { text, .. } if text == "inject me"
        )),
        "accepted input must not enter the transcript before the next step boundary"
    );

    release.add_permits(1);
    for _ in 0..100 {
        if !scheduler.has_active_turn(&sid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!scheduler.has_active_turn(&sid));

    // step 边界吸收：UserMessage 归属同一 turn 并按 accepted_seq 回链。
    let events = store.replay_events(&sid).await.unwrap();
    let absorbed = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. } if text == "inject me"
            )
        })
        .expect("absorbed UserMessage must be durable after the turn continues");
    assert_eq!(absorbed.turn_id.as_ref(), Some(&turn_id));
    let DurableEventPayload::UserMessage { accepted_seq, .. } = &absorbed.payload else {
        unreachable!()
    };
    assert_eq!(*accepted_seq, Some(accepted.seq));
    assert!(
        store
            .session_read_model(&sid)
            .await
            .unwrap()
            .execution
            .pending_inputs
            .is_empty()
    );
}

#[tokio::test]
async fn running_queue_does_not_start_second_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    let outcome = scheduler
        .deliver_input(
            sid.clone(),
            "queued".into(),
            InputDelivery::QueueIfRunningElseStart,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, DeliveryOutcome::Queued { queue_len: 1 }));
    assert!(scheduler.has_active_turn(&sid));
    scheduler.abort(&sid).await.unwrap();
}

#[tokio::test]
async fn durable_queue_recovers_fifo_after_scheduler_restart() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    let DeliveryOutcome::Started {
        turn_id: first_turn_id,
    } = scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap()
    else {
        panic!("expected Started");
    };
    for _ in 0..100 {
        let events = store.replay_events(&sid).await.unwrap();
        if events.iter().any(|event| {
            matches!(
                event.payload,
                DurableEventPayload::StepStarted {
                    step_index: 0,
                    attempt: 1
                }
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for text in ["queued one", "queued two"] {
        scheduler
            .deliver_input(
                sid.clone(),
                text.into(),
                InputDelivery::QueueIfRunningElseStart,
            )
            .await
            .unwrap();
    }

    let queued = store.session_read_model(&sid).await.unwrap();
    assert_eq!(queued.execution.pending_inputs.len(), 2);
    assert_eq!(queued.model_context.messages.len(), 1);

    // 模拟进程突然中断（不调用 shutdown，直接丢弃旧调度器，PendingLlm 永不返回）。
    drop(scheduler);

    let restarted = build_scheduler(Arc::clone(&store));
    restarted.repair_stale(&sid).await.unwrap();
    for _ in 0..100 {
        let state = store.session_read_model(&sid).await.unwrap();
        if !restarted.has_active_turn(&sid) && state.execution.pending_inputs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let state = store.session_read_model(&sid).await.unwrap();
    assert!(state.execution.pending_inputs.is_empty());
    let events = store.replay_events(&sid).await.unwrap();
    let user_messages = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(user_messages, ["first", "queued one", "queued two"]);

    let first_turn_attempts = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::StepStarted {
                step_index,
                attempt,
            } if event.turn_id.as_ref() == Some(&first_turn_id) => Some((*step_index, *attempt)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(first_turn_attempts, [(0, 1), (0, 2)]);
    assert!(events.iter().any(|event| {
        event.turn_id.as_ref() == Some(&first_turn_id)
            && matches!(
                            &event.payload,
                            DurableEventPayload::TurnEnded {
            reason: astrcode_core::event::TurnEndReason::Completed { finish_reason },
            } if finish_reason.as_str() == "stop"
                        )
    }));

    let final_sid = seed_session(&store).await;
    let final_turn_id = new_turn_id();
    for payload in [
        DurableEventPayload::TurnStarted,
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "already answered".into(),
            attachments: Vec::new(),
            accepted_seq: None,
        },
        DurableEventPayload::StepStarted {
            step_index: 0,
            attempt: 1,
        },
        DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: "done".into(),
            reasoning_content: None,
            thinking_blocks: Vec::new(),
            outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
        },
        DurableEventPayload::StepEnded {
            step_index: 0,
            attempt: 1,
            reason: astrcode_core::event::StepEndReason::Completed {
                finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
            },
        },
    ] {
        store
            .append_event(DurableEvent::new(
                final_sid.clone(),
                Some(final_turn_id.clone()),
                payload,
            ))
            .await
            .unwrap();
    }
    restarted.repair_stale(&final_sid).await.unwrap();
    let final_events = store.replay_events(&final_sid).await.unwrap();
    assert_eq!(
        final_events
            .iter()
            .filter(|event| matches!(event.payload, DurableEventPayload::StepStarted { .. }))
            .count(),
        1,
        "a completed final step must not call the provider again"
    );
    assert!(final_events.iter().any(|event| {
        matches!(
                    &event.payload,
                    DurableEventPayload::TurnEnded {
        reason: astrcode_core::event::TurnEndReason::Completed { finish_reason },
        } if finish_reason.as_str() == "stop"
                )
    }));
}

#[tokio::test]
async fn stale_repair_does_not_resume_a_step_after_a_durable_error() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler(Arc::clone(&store));
    let sid = seed_session(&store).await;
    let turn_id = new_turn_id();

    for payload in [
        DurableEventPayload::TurnStarted,
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "fail".into(),
            attachments: Vec::new(),
            accepted_seq: None,
        },
        DurableEventPayload::StepStarted {
            step_index: 0,
            attempt: 1,
        },
        DurableEventPayload::ErrorOccurred {
            code: 500,
            message: "durable failure".into(),
            recoverable: false,
        },
    ] {
        store
            .append_event(DurableEvent::new(
                sid.clone(),
                Some(turn_id.clone()),
                payload,
            ))
            .await
            .unwrap();
    }

    scheduler.repair_stale(&sid).await.unwrap();

    assert!(!scheduler.has_active_turn(&sid));
    let events = store.replay_events(&sid).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.payload, DurableEventPayload::StepStarted { .. }))
            .count(),
        1,
        "a durable error is terminal for stale-step resumption"
    );
}

#[tokio::test]
async fn queued_input_discards_a_rejection_and_retries_a_transient_failure() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let release = Arc::new(Semaphore::new(0));
    let envelope_calls = Arc::new(AtomicUsize::new(0));
    let extension_runner = extension_runner_with_extensions(
        Duration::from_secs(1),
        None,
        vec![Arc::new(FailSecondEnvelope {
            calls: Arc::clone(&envelope_calls),
        })],
    )
    .await
    .unwrap();
    let scheduler = build_scheduler_with_runtime(
        Arc::clone(&store),
        Arc::new(GateFirstLlm {
            calls: Arc::new(AtomicUsize::new(0)),
            release: Arc::clone(&release),
        }),
        extension_runner,
    );
    let sid = seed_session(&store).await;

    scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    for text in ["rejected", "queued"] {
        scheduler
            .deliver_input(
                sid.clone(),
                text.into(),
                InputDelivery::QueueIfRunningElseStart,
            )
            .await
            .unwrap();
    }
    release.add_permits(1);

    for _ in 0..100 {
        let state = store.session_read_model(&sid).await.unwrap();
        if !scheduler.has_active_turn(&sid) && state.execution.pending_inputs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let state = store.session_read_model(&sid).await.unwrap();
    assert!(state.execution.pending_inputs.is_empty());
    assert_eq!(
        state
            .model_context
            .messages
            .iter()
            .filter(|message| message.message.role == astrcode_core::llm::LlmRole::User)
            .filter_map(|message| match message.message.content.as_slice() {
                [astrcode_core::llm::LlmContent::Text { text }] => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["first", "queued"]
    );
    assert_eq!(envelope_calls.load(Ordering::Acquire), 4);
    let events = store.replay_events(&sid).await.unwrap();
    let accepted = events.iter().find(|event| {
        matches!(&event.payload, DurableEventPayload::UserInputAccepted { input } if input.text == "rejected")
    }).unwrap();
    let discarded = events
        .iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::UserInputDiscarded {
                accepted_seq,
                reason,
            } => Some((*accepted_seq, reason.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(discarded, [(accepted.seq, "input rejected by test hook")]);
}

#[tokio::test]
async fn completion_handoff_never_overtakes_an_older_queued_input() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let release = Arc::new(Semaphore::new(0));
    let scheduler = build_scheduler_with_llm(
        Arc::clone(&store),
        Arc::new(GateFirstLlm {
            calls: Arc::new(AtomicUsize::new(0)),
            release: Arc::clone(&release),
        }),
    );
    let sid = seed_session(&store).await;

    scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    scheduler
        .deliver_input(
            sid.clone(),
            "older queued".into(),
            InputDelivery::QueueIfRunningElseStart,
        )
        .await
        .unwrap();

    release.add_permits(1);
    scheduler
        .deliver_input(
            sid.clone(),
            "new arrival".into(),
            InputDelivery::QueueIfRunningElseStart,
        )
        .await
        .unwrap();

    for _ in 0..100 {
        let state = store.session_read_model(&sid).await.unwrap();
        if !scheduler.has_active_turn(&sid) && state.execution.pending_inputs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let user_messages = store
        .replay_events(&sid)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match &event.payload {
            DurableEventPayload::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(user_messages, ["first", "older queued", "new arrival"]);
}

#[tokio::test]
async fn running_queue_rejects_when_pending_limit_is_reached() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    for index in 0..MAX_PENDING_INPUTS_PER_SESSION {
        let outcome = scheduler
            .deliver_input(
                sid.clone(),
                format!("queued {index}").into(),
                InputDelivery::QueueIfRunningElseStart,
            )
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            DeliveryOutcome::Queued { queue_len } if queue_len == index + 1
        ));
    }

    let err = scheduler
        .deliver_input(
            sid.clone(),
            "too many".into(),
            InputDelivery::QueueIfRunningElseStart,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        TurnScheduleError::QueueFull {
            max: MAX_PENDING_INPUTS_PER_SESSION
        }
    ));
    scheduler.abort(&sid).await.unwrap();
}

#[tokio::test]
async fn oversized_prompt_is_rejected_before_turn_starts() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler(Arc::clone(&store));
    let sid = seed_session(&store).await;

    let text = "x".repeat(MAX_PROMPT_TEXT_BYTES + 1);
    let err = scheduler
        .deliver_input(sid.clone(), text.into(), InputDelivery::StartNew)
        .await
        .expect_err("oversized prompt should be rejected");
    assert!(matches!(
        err,
        TurnScheduleError::InputTooLarge {
            actual,
            max: MAX_PROMPT_TEXT_BYTES
        } if actual == MAX_PROMPT_TEXT_BYTES + 1
    ));

    let events = store.replay_events(&sid).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, DurableEventPayload::TurnStarted))
    );
}

fn turn_completed_reasons(events: &[StoredEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.payload {
            DurableEventPayload::TurnEnded { reason } => Some(match reason {
                astrcode_core::event::TurnEndReason::Completed { finish_reason } => {
                    finish_reason.to_string()
                },
                astrcode_core::event::TurnEndReason::Failed { .. } => "error".into(),
                astrcode_core::event::TurnEndReason::Cancelled { .. } => "aborted".into(),
                astrcode_core::event::TurnEndReason::Interrupted { .. } => "interrupted".into(),
            }),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn abort_during_settling_does_not_emit_duplicate_terminal() {
    let barrier_store = Arc::new(SyncBarrierStore::new());
    let store: Arc<dyn SessionStore> = barrier_store.clone();
    let scheduler = build_scheduler(Arc::clone(&store));
    let sid = seed_session(&store).await;

    let (settling_reached, release_settling) = barrier_store.arm_sync_pause().await;
    scheduler
        .deliver_input(sid.clone(), "done".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    settling_reached.await.unwrap();
    assert!(scheduler.has_active_turn(&sid));

    let abort_scheduler = scheduler.clone();
    let abort_sid = sid.clone();
    let abort = tokio::spawn(async move { abort_scheduler.abort(&abort_sid).await });
    tokio::task::yield_now().await;
    let _ = release_settling.send(());
    abort.await.unwrap().unwrap();

    let reasons = turn_completed_reasons(&store.replay_events(&sid).await.unwrap());
    assert_eq!(
        reasons,
        vec!["stop"],
        "aborting a settling turn must not append a second terminal event"
    );
}

#[tokio::test]
async fn abort_requests_cooperative_cancel_and_registry_waits_for_runner_finish() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    scheduler
        .deliver_input(sid.clone(), "run".into(), InputDelivery::StartNew)
        .await
        .unwrap();

    assert!(scheduler.abort(&sid).await.unwrap());
    assert!(
        !scheduler.has_active_turn(&sid),
        "abort must not return before durable finalization releases ownership"
    );

    let reasons = turn_completed_reasons(&store.replay_events(&sid).await.unwrap());
    assert_eq!(reasons, vec!["aborted"]);
    assert!(!scheduler.abort(&sid).await.unwrap());
}

#[tokio::test]
async fn shutdown_rejects_new_turns_and_durably_settles_active_owners() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = Arc::new(build_scheduler_with_llm(
        Arc::clone(&store),
        Arc::new(PendingLlm),
    ));
    let active_session = seed_session(&store).await;
    let rejected_session = seed_session(&store).await;

    scheduler
        .deliver_input(
            active_session.clone(),
            "active".into(),
            InputDelivery::StartNew,
        )
        .await
        .unwrap();

    let shutdown_scheduler = Arc::clone(&scheduler);
    let shutdown = tokio::spawn(async move {
        shutdown_scheduler.shutdown_background_tasks().await;
    });
    tokio::task::yield_now().await;

    let mut rejected = false;
    for _ in 0..50 {
        match scheduler
            .deliver_input(
                rejected_session.clone(),
                "too late".into(),
                InputDelivery::StartNew,
            )
            .await
        {
            Err(TurnScheduleError::BackgroundTasksClosed) => {
                rejected = true;
                break;
            },
            _ => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    assert!(rejected, "shutdown must reject new turns");
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown should force and settle the pending turn")
        .unwrap();

    assert!(!scheduler.has_active_turn(&active_session));
    assert_eq!(
        turn_completed_reasons(&store.replay_events(&active_session).await.unwrap()),
        vec!["aborted"]
    );
}

#[tokio::test]
async fn idle_shutdown_completes_without_waiting_full_force_kill_grace() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    tokio::time::timeout(
        Duration::from_millis(500),
        scheduler.shutdown_background_tasks(),
    )
    .await
    .expect("idle shutdown should not stall on FORCE_KILL_GRACE_MS");
}

#[tokio::test]
async fn interrupt_and_start_replaces_active_turn_under_delivery_gate() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler_with_llm(Arc::clone(&store), Arc::new(PendingLlm));
    let sid = seed_session(&store).await;

    let first = scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    let DeliveryOutcome::Started {
        turn_id: first_turn,
    } = first
    else {
        panic!("first input must start a turn");
    };

    let replacement = tokio::time::timeout(
        Duration::from_secs(3),
        scheduler.deliver_input(
            sid.clone(),
            "replacement".into(),
            InputDelivery::InterruptAndStart,
        ),
    )
    .await
    .expect("interrupt must not deadlock")
    .unwrap();
    let DeliveryOutcome::Started {
        turn_id: replacement_turn,
    } = replacement
    else {
        panic!("replacement input must start a turn");
    };
    assert_ne!(first_turn, replacement_turn);
    assert!(scheduler.has_active_turn(&sid));
    let events = store.replay_events(&sid).await.unwrap();
    assert!(events.iter().any(|event| {
        event.turn_id.as_ref() == Some(&replacement_turn)
            && matches!(event.payload, DurableEventPayload::TurnStarted)
    }));

    scheduler.abort(&sid).await.unwrap();
}

#[tokio::test]
async fn queue_drains_turn_in_settling_phase() {
    let barrier_store = Arc::new(SyncBarrierStore::new());
    let store: Arc<dyn SessionStore> = barrier_store.clone();
    let scheduler = build_scheduler(Arc::clone(&store));
    let sid = seed_session(&store).await;

    // 暂停在 TurnOwner 的 durable sync：复现“TurnLoop 已结束、正在持久收口”窗口。
    let (settling_reached, release_settling) = barrier_store.arm_sync_pause().await;
    scheduler
        .deliver_input(sid.clone(), "first".into(), InputDelivery::StartNew)
        .await
        .unwrap();
    settling_reached.await.unwrap();
    assert!(scheduler.has_active_turn(&sid));

    // Settling 期间排队：写入 durable pending input 与 TurnOwner 的 sync 共享同一
    // SessionEventLane，因此并发投递后放行 sync，验证 TurnOwner 收口 handoff 立即拉起队首。
    let deliver_scheduler = scheduler.clone();
    let deliver_sid = sid.clone();
    let deliver = tokio::spawn(async move {
        deliver_scheduler
            .deliver_input(
                deliver_sid,
                "second".into(),
                InputDelivery::QueueIfRunningElseStart,
            )
            .await
    });
    tokio::task::yield_now().await;
    let _ = release_settling.send(());

    let outcome = deliver
        .await
        .expect("deliver task panicked")
        .expect("deliver must not fail");
    assert_eq!(outcome, DeliveryOutcome::Queued { queue_len: 1 });

    for _ in 0..100 {
        if !scheduler.has_active_turn(&sid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !scheduler.has_active_turn(&sid),
        "second turn must be started and settled, not stuck in queue"
    );
    let model = store.session_read_model(&sid).await.unwrap();
    assert!(
        model.execution.pending_inputs.is_empty(),
        "queued input must be drained into a new turn"
    );
    let events = store.replay_events(&sid).await.unwrap();
    let user_messages = events
        .iter()
        .filter(|e| matches!(e.payload, DurableEventPayload::UserMessage { .. }))
        .count();
    assert_eq!(
        user_messages, 2,
        "second input must be consumed into a new turn"
    );
}

#[tokio::test]
async fn repair_stale_repairs_trailing_unanswered_tool_call() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let scheduler = build_scheduler(Arc::clone(&store));
    let sid = seed_session(&store).await;
    let turn_id = new_turn_id();

    // 崩溃尾部:tool call 已请求但终结事件未落盘,turn 已被终态事件收口(phase 回到 Idle)。
    for payload in [
        DurableEventPayload::TurnStarted,
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "do something".into(),
            attachments: Vec::new(),
            accepted_seq: None,
        },
        DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: String::new(),
            reasoning_content: None,
            thinking_blocks: Vec::new(),
            outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
        },
        DurableEventPayload::ToolCallRequested {
            provider_call_id: "call-orphan".to_owned(),
            call_id: ToolCallId::new("call-orphan"),
            tool_name: "read".into(),
            arguments: (serde_json::json!({})).to_string(),
        },
        DurableEventPayload::TurnEnded {
            reason: astrcode_core::event::TurnEndReason::Interrupted {
                reason: "process interrupted".into(),
            },
        },
    ] {
        store
            .append_event(DurableEvent::new(
                sid.clone(),
                Some(turn_id.clone()),
                payload,
            ))
            .await
            .unwrap();
    }

    scheduler.repair_stale(&sid).await.unwrap();

    let events = store.replay_events(&sid).await.unwrap();
    assert!(
        events.iter().any(|event| matches!(
                            &event.payload,
                            DurableEventPayload::ToolCallSettled {
        call_id,
        ..
        } if call_id.as_str() == "call-orphan"
                        )),
        "repair must settle the trailing unanswered call as interrupted"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, DurableEventPayload::TurnAbortedContext)),
        "repair must append TurnAbortedContext alongside the failure"
    );

    // provider 可见上下文恢复合法:assistant tool_calls 后紧跟其 tool 结果。
    let model = store.session_read_model(&sid).await.unwrap();
    let messages = astrcode_core::llm::provider_visible_messages(
        model
            .model_context
            .messages
            .iter()
            .map(|message| (*message.message).clone())
            .collect(),
    );
    let assistant_pos = messages
        .iter()
        .position(|message| {
            message.role == LlmRole::Assistant
                && message.content.iter().any(|content| {
                    matches!(content, LlmContent::ToolCall { call_id, .. } if call_id == "call-orphan")
                })
        })
        .expect("assistant tool call must remain visible");
    assert!(
        matches!(
            messages.get(assistant_pos + 1),
            Some(message) if message.role == LlmRole::Tool
                && message.content.iter().any(|content| matches!(
                    content,
                    LlmContent::ToolResult { tool_call_id, .. } if tool_call_id == "call-orphan"
                ))
        ),
        "tool result must immediately follow the assistant tool call after repair: {messages:?}"
    );
}
