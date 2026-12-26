//! 集成测试：ServerSessionOperations 的 submit_turn 同步/异步路径。

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::{
        EffectiveConfig, ExtensionSettings, LlmSettings, ModelSelection, ProviderAuthScheme,
        ProviderWireFormat, SessionModelOverride, SessionModelTarget,
    },
    event::{
        AgentSessionOutcome, DurableEvent, DurableEventPayload, StoredEvent, SystemPromptSource,
    },
    llm::{
        LlmError, LlmEvent, LlmProvider, ModelLimits, ModelProviderResolver, testing::ScriptedLlm,
    },
    tool::{
        CreateRootSessionRequest, CreateSessionRequest, ForkSessionRequest, SessionAccess,
        SessionAccessPair, SessionApiError, SessionDeliveryOutcome, SessionHandle,
        SessionLifecycleState, SessionOperations, SessionToolSelection, SubmitTurnRequest,
        SubmitTurnResult,
    },
    types::{Cursor, SessionId, new_session_id, new_turn_id},
};
use astrcode_extensions::runner::ExtensionRunner;
use astrcode_runtime::test_support::{
    ServerSessionOperations, SessionManager, TurnScheduleError, TurnScheduler,
    session_started_event_for_test,
};
use astrcode_session_projection::{
    AgentSessionLinkView, AgentSessionStatus, SessionReadModel, SessionSummary, replay,
};
use astrcode_storage::{
    EventReader, SessionEventJournal, SessionPathResolver, SessionReader, SessionStore,
    StorageError, ToolResultArtifactInput, ToolResultArtifactRef, ToolResultArtifactStore,
    in_memory::InMemoryEventStore,
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot};

/// 在发送 Done 前阻塞，便于在活跃 turn 期间调用 `inject_message`。
struct GateLlm {
    gate: Arc<GateLlmControl>,
}

struct GateLlmControl {
    started: Semaphore,
    release: tokio::sync::Notify,
}

impl GateLlmControl {
    async fn wait_until_started(&self) {
        self.started.acquire().await.unwrap().forget();
    }

    fn notify_one(&self) {
        self.release.notify_one();
    }

    fn notify_waiters(&self) {
        self.release.notify_waiters();
    }
}

impl GateLlm {
    fn new_pair() -> (Self, Arc<GateLlmControl>) {
        let gate = Arc::new(GateLlmControl {
            started: Semaphore::new(0),
            release: tokio::sync::Notify::new(),
        });
        (
            Self {
                gate: Arc::clone(&gate),
            },
            gate,
        )
    }
}

#[async_trait::async_trait]
impl LlmProvider for GateLlm {
    async fn generate_request(
        &self,
        _request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let gate = Arc::clone(&self.gate);
        gate.started.add_permits(1);
        tokio::spawn(async move {
            let _ = tx.send(LlmEvent::ContentDelta {
                delta: "partial".into(),
            });
            gate.release.notified().await;
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            });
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

fn static_text_llm(text: &'static str) -> ScriptedLlm {
    ScriptedLlm::always(vec![
        LlmEvent::ContentDelta { delta: text.into() },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ])
}

struct OperationBarrier {
    armed: AtomicBool,
    started: Semaphore,
    release: Semaphore,
}

impl OperationBarrier {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            started: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    async fn wait_started(&self) {
        self.started.acquire().await.unwrap().forget();
    }

    fn release(&self) {
        self.release.add_permits(1);
    }

    async fn pause_if_armed(&self) -> bool {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return false;
        }
        self.started.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        true
    }
}

struct BlockingChildCreateStore {
    inner: InMemoryEventStore,
    child_create: OperationBarrier,
    delete: OperationBarrier,
    recycle: OperationBarrier,
    sync_pause: OperationBarrier,
    fail_next_delete: AtomicBool,
    fail_next_deleted_event: AtomicBool,
    fail_next_recycled_event: AtomicBool,
    recycled: AsyncMutex<HashMap<SessionId, Vec<StoredEvent>>>,
    pause_sync_session: AsyncMutex<Option<SessionId>>,
    fail_sync_session: AsyncMutex<Option<SessionId>>,
}

impl BlockingChildCreateStore {
    fn new() -> Self {
        Self {
            inner: InMemoryEventStore::new(),
            child_create: OperationBarrier::new(),
            delete: OperationBarrier::new(),
            recycle: OperationBarrier::new(),
            sync_pause: OperationBarrier::new(),
            fail_next_delete: AtomicBool::new(false),
            fail_next_deleted_event: AtomicBool::new(false),
            fail_next_recycled_event: AtomicBool::new(false),
            recycled: AsyncMutex::new(HashMap::new()),
            pause_sync_session: AsyncMutex::new(None),
            fail_sync_session: AsyncMutex::new(None),
        }
    }

    async fn pause_next_sync_for(&self, session_id: SessionId) {
        self.sync_pause.arm();
        *self.pause_sync_session.lock().await = Some(session_id);
    }

    fn fail_next_recycled_event(&self) {
        self.fail_next_recycled_event.store(true, Ordering::Release);
    }

    fn fail_next_delete(&self) {
        self.fail_next_delete.store(true, Ordering::Release);
    }

    fn fail_next_deleted_event(&self) {
        self.fail_next_deleted_event.store(true, Ordering::Release);
    }

    async fn fail_next_sync_for(&self, session_id: SessionId) {
        *self.fail_sync_session.lock().await = Some(session_id);
    }

    fn check_append_fault(&self, event: &DurableEvent) -> Result<(), StorageError> {
        if matches!(
            &event.payload,
            DurableEventPayload::AgentSessionSettled {
                outcome: AgentSessionOutcome::Failed { error },
                ..
            } if error == "deleted"
        ) && self.fail_next_deleted_event.swap(false, Ordering::AcqRel)
        {
            return Err(StorageError::Unsupported(
                "injected deleted relation failure".into(),
            ));
        }
        if matches!(
            &event.payload,
            DurableEventPayload::AgentSessionRecycled { .. }
        ) && self.fail_next_recycled_event.swap(false, Ordering::AcqRel)
        {
            return Err(StorageError::Unsupported(
                "injected recycled relation failure".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl EventReader for BlockingChildCreateStore {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.replay_events(session_id).await
    }

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError> {
        self.inner.latest_cursor(session_id).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        self.inner.list_sessions().await
    }
}

#[async_trait::async_trait]
impl SessionReader for BlockingChildCreateStore {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        self.inner.session_read_model(session_id).await
    }

    async fn recycled_session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        let events = self
            .recycled
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        replay(session_id.clone(), &events)
            .map(Arc::new)
            .map_err(|error| StorageError::CorruptLog(error.to_string()))
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        self.inner.list_session_summaries().await
    }
}

#[async_trait::async_trait]
impl SessionPathResolver for BlockingChildCreateStore {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError> {
        self.inner.session_store_dir(session_id).await
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError> {
        self.inner
            .planned_session_store_dir(session_id, working_dir, parent_session_id, source_extension)
            .await
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactStore for BlockingChildCreateStore {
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
impl SessionEventJournal for BlockingChildCreateStore {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        let is_child = matches!(
            &event.payload,
            DurableEventPayload::SessionStarted(started) if started.parent.is_some()
        );
        if is_child {
            self.child_create.pause_if_armed().await;
        }
        self.inner.create_session(event).await
    }

    async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.check_append_fault(&event)?;
        self.inner.append_event(event).await
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        for event in &events {
            self.check_append_fault(event)?;
        }
        self.inner.append_events(events).await
    }

    async fn append_events_and_sync(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.append_events_and_sync(events).await
    }

    async fn sync_durable_events(&self, session_id: &SessionId) -> Result<(), StorageError> {
        let should_pause = {
            let mut pause_sync_session = self.pause_sync_session.lock().await;
            if pause_sync_session.as_ref() == Some(session_id) {
                pause_sync_session.take();
                true
            } else {
                false
            }
        };
        if should_pause {
            self.sync_pause.pause_if_armed().await;
        }
        let mut fail_sync_session = self.fail_sync_session.lock().await;
        if fail_sync_session.as_ref() == Some(session_id) {
            fail_sync_session.take();
            return Err(StorageError::Unsupported(
                "injected durable sync failure".into(),
            ));
        }
        drop(fail_sync_session);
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
impl astrcode_storage::SessionBlobStore for BlockingChildCreateStore {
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
impl SessionStore for BlockingChildCreateStore {
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.delete.pause_if_armed().await;
        if self.fail_next_delete.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Unsupported(
                "injected session delete failure".into(),
            ));
        }
        self.inner.delete_session(session_id).await
    }

    async fn recycle_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.recycle.pause_if_armed().await;
        let events = self.inner.replay_events(session_id).await?;
        self.inner.delete_session(session_id).await?;
        self.recycled
            .lock()
            .await
            .insert(session_id.clone(), events);
        Ok(())
    }

    async fn restore_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        let events = self
            .recycled
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        let mut events = events.into_iter();
        let first = events
            .next()
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        self.inner.create_session(first.event).await?;
        for event in events {
            self.inner.append_event(event.event).await?;
        }
        self.recycled.lock().await.remove(session_id);
        Ok(())
    }
}

fn build_test_ops_with_llm(
    store: Arc<dyn SessionStore>,
    llm_provider: Arc<dyn LlmProvider>,
) -> Arc<ServerSessionOperations> {
    assemble_test_ops(store, llm_provider, mock_effective_config(), None)
}

fn mock_llm_settings(model_id: &str) -> LlmSettings {
    LlmSettings {
        provider_kind: "mock".into(),
        base_url: String::new(),
        api_key: String::new(),
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        model_id: model_id.into(),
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
    }
}

fn mock_effective_config() -> EffectiveConfig {
    EffectiveConfig {
        llm: mock_llm_settings("mock"),
        context: Default::default(),
        agent: Default::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
        extensions: ExtensionSettings::default(),
    }
}

fn assemble_test_ops(
    store: Arc<dyn SessionStore>,
    llm_provider: Arc<dyn LlmProvider>,
    effective: EffectiveConfig,
    resolver: Option<Arc<dyn ModelProviderResolver>>,
) -> Arc<ServerSessionOperations> {
    let extension_runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
    let capabilities = match resolver {
        Some(resolver) => Arc::new(astrcode_session::SessionRuntimeServices::new_with_resolver(
            llm_provider,
            effective,
            astrcode_session::SessionExtensionPorts::from_adapter(extension_runner),
            resolver,
        )),
        None => astrcode_runtime::test_support::assemble_session_runtime_services_for_test(
            llm_provider,
            effective,
            extension_runner,
        ),
    };
    let session_manager = Arc::new(SessionManager::new(
        Arc::clone(&store),
        capabilities,
        vec![],
    ));
    let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
    Arc::new(ServerSessionOperations {
        session_manager,
        scheduler,
    })
}

fn build_test_ops(
    store: Arc<dyn SessionStore>,
    llm_text: &'static str,
) -> Arc<ServerSessionOperations> {
    build_test_ops_with_llm(store, Arc::new(static_text_llm(llm_text)))
}

async fn seed_root_session(store: &Arc<dyn SessionStore>) -> SessionId {
    let root_id = new_session_id();
    store
        .create_session(session_started_event_for_test(root_id.clone(), ".", "mock"))
        .await
        .unwrap();
    root_id
}

fn setup_ops(llm_text: &'static str) -> (Arc<dyn SessionStore>, Arc<ServerSessionOperations>) {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), llm_text);
    (store, ops)
}

async fn setup_root_ops(
    llm_text: &'static str,
) -> (
    Arc<dyn SessionStore>,
    SessionId,
    Arc<ServerSessionOperations>,
) {
    let (store, ops) = setup_ops(llm_text);
    let root_id = seed_root_session(&store).await;
    (store, root_id, ops)
}

async fn setup_gated_root_ops() -> (
    Arc<dyn SessionStore>,
    SessionId,
    Arc<ServerSessionOperations>,
    Arc<GateLlmControl>,
) {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let root_id = seed_root_session(&store).await;
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));
    (store, root_id, ops, release)
}

async fn setup_blocking_root_ops(
    llm_text: &'static str,
) -> (
    Arc<BlockingChildCreateStore>,
    Arc<dyn SessionStore>,
    SessionId,
    Arc<ServerSessionOperations>,
) {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let root_id = seed_root_session(&store).await;
    let ops = build_test_ops(Arc::clone(&store), llm_text);
    (blocking_store, store, root_id, ops)
}

async fn setup_blocking_gated_root_ops() -> (
    Arc<BlockingChildCreateStore>,
    Arc<dyn SessionStore>,
    SessionId,
    Arc<ServerSessionOperations>,
    Arc<GateLlmControl>,
) {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let root_id = seed_root_session(&store).await;
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));
    (blocking_store, store, root_id, ops, release)
}

async fn create_root(
    ops: &dyn SessionOperations,
    working_dir: &str,
    source_extension: Option<&str>,
) -> SessionId {
    let handle = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: working_dir.into(),
            source_extension: source_extension.map(Into::into),
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create root session");
    SessionId::new(handle.session_id)
}

fn fork_req(
    source_session_id: &str,
    at_cursor: Option<&str>,
    source_extension: Option<&str>,
) -> ForkSessionRequest {
    ForkSessionRequest {
        source_session_id: source_session_id.into(),
        at_cursor: at_cursor.map(Into::into),
        source_extension: source_extension.map(Into::into),
    }
}

fn test_child_request(name: &str) -> CreateSessionRequest {
    CreateSessionRequest {
        name: name.into(),
        source_extension: Some("test".into()),
        ..Default::default()
    }
}

async fn spawn_test_child(
    ops: &ServerSessionOperations,
    parent_id: &SessionId,
    name: &str,
) -> SessionId {
    let handle = ops
        .create_session(parent_id.as_str(), test_child_request(name))
        .await
        .unwrap();
    SessionId::from(handle.session_id)
}

fn spawn_create_child(
    ops: &Arc<ServerSessionOperations>,
    parent_id: &SessionId,
    name: &'static str,
) -> tokio::task::JoinHandle<Result<SessionHandle, SessionApiError>> {
    let ops = Arc::clone(ops);
    let parent_id = parent_id.clone();
    tokio::spawn(async move {
        ops.create_session(parent_id.as_str(), test_child_request(name))
            .await
    })
}

fn spawn_delete(
    scheduler: &Arc<TurnScheduler>,
    id: &SessionId,
) -> tokio::task::JoinHandle<Result<(), TurnScheduleError>> {
    let scheduler = Arc::clone(scheduler);
    let id = id.clone();
    tokio::spawn(async move { scheduler.delete_session(&id).await })
}

fn spawn_abort(
    scheduler: &Arc<TurnScheduler>,
    id: &SessionId,
) -> tokio::task::JoinHandle<Result<bool, TurnScheduleError>> {
    let scheduler = Arc::clone(scheduler);
    let id = id.clone();
    tokio::spawn(async move { scheduler.abort(&id).await })
}

fn spawn_submit_child(
    ops: &Arc<ServerSessionOperations>,
    parent_id: &SessionId,
    child_id: &SessionId,
    prompt: &'static str,
    wait_for_result: bool,
) -> tokio::task::JoinHandle<Result<SubmitTurnResult, SessionApiError>> {
    let ops = Arc::clone(ops);
    let parent_id = parent_id.clone();
    let child_id = child_id.clone();
    tokio::spawn(async move {
        ops.submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), prompt)
                .wait_for_result(wait_for_result),
        )
        .await
    })
}

async fn submit_child_bg(
    ops: &ServerSessionOperations,
    parent_id: &SessionId,
    child_id: &SessionId,
    prompt: &str,
) -> SubmitTurnResult {
    ops.submit_turn(
        SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), prompt)
            .wait_for_result(false),
    )
    .await
    .unwrap()
}

async fn read_model(store: &dyn SessionStore, id: &SessionId) -> Arc<SessionReadModel> {
    store.session_read_model(id).await.unwrap()
}

async fn replay_all(store: &dyn SessionStore, id: &SessionId) -> Vec<StoredEvent> {
    store.replay_events(id).await.unwrap()
}

fn find_child_link<'a>(
    model: &'a SessionReadModel,
    child_id: &SessionId,
) -> Option<&'a AgentSessionLinkView> {
    model
        .agent_sessions
        .iter()
        .find(|link| link.child_session_id == *child_id)
}

async fn cancel_task<T>(handle: tokio::task::JoinHandle<T>) {
    handle.abort();
    assert!(matches!(handle.await, Err(error) if error.is_cancelled()));
}

async fn assert_still_pending<T>(handle: &tokio::task::JoinHandle<T>, msg: &str) {
    tokio::task::yield_now().await;
    assert!(!handle.is_finished(), "{msg}");
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_until_async<F, Fut>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_active(ops: &ServerSessionOperations, id: &SessionId) -> bool {
    wait_until(Duration::from_secs(2), || ops.scheduler.has_active_turn(id)).await
}

async fn wait_for_idle(ops: &ServerSessionOperations, id: &SessionId) -> bool {
    wait_until(Duration::from_secs(2), || {
        !ops.scheduler.has_active_turn(id)
    })
    .await
}

fn count_settled(events: &[StoredEvent], child_id: &SessionId) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::AgentSessionSettled {
                    child_session_id,
                    ..
                } if child_session_id == child_id
            )
        })
        .count()
}

fn has_settled_completed(events: &[StoredEvent], child_id: &SessionId) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.payload,
            DurableEventPayload::AgentSessionSettled {
                child_session_id,
                outcome: AgentSessionOutcome::Completed { .. },
                ..
            } if child_session_id == child_id
        )
    })
}

fn has_settled_failed(events: &[StoredEvent], child_id: &SessionId) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.payload,
            DurableEventPayload::AgentSessionSettled {
                child_session_id,
                outcome: AgentSessionOutcome::Failed { .. },
                ..
            } if child_session_id == child_id
        )
    })
}

fn count_recycled(events: &[StoredEvent], child_id: &SessionId) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::AgentSessionRecycled { child_session_id }
                    if child_session_id == child_id
            )
        })
        .count()
}

fn find_accepted_input<'a>(events: &'a [StoredEvent], text: &str) -> Option<&'a StoredEvent> {
    events.iter().find(|event| {
        matches!(
            &event.payload,
            DurableEventPayload::UserInputAccepted { input } if input.text == text
        )
    })
}

fn find_user_message<'a>(events: &'a [StoredEvent], needle: &str) -> Option<&'a StoredEvent> {
    events.iter().find(|event| {
        matches!(
            &event.payload,
            DurableEventPayload::UserMessage { text, .. } if text.contains(needle)
        )
    })
}

struct StaticCustomModelResolver {
    llm: Arc<dyn LlmProvider>,
}

impl ModelProviderResolver for StaticCustomModelResolver {
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        let profile_name = if profile_name.is_empty() {
            "alt-profile"
        } else {
            profile_name
        };
        Ok((
            Arc::clone(&self.llm),
            ModelSelection {
                profile_name: profile_name.to_owned(),
                model: model_id.to_owned(),
                provider_kind: "mock".into(),
            },
        ))
    }

    fn resolve_preference(&self, raw_preference: &str) -> Result<SessionModelOverride, String> {
        match raw_preference.trim() {
            "mock-custom" | "alt-profile/mock-custom" => Ok(SessionModelOverride {
                profile_name: "alt-profile".into(),
                model_id: "mock-custom".into(),
            }),
            other => Err(format!("unknown model {other:?}")),
        }
    }

    fn default_selection(&self) -> Option<ModelSelection> {
        Some(ModelSelection {
            profile_name: "default".into(),
            model: "mock".into(),
            provider_kind: "mock".into(),
        })
    }
}

#[tokio::test]
async fn create_root_session_applies_extension_customization() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let llm: Arc<dyn LlmProvider> = Arc::new(static_text_llm("unused"));
    let ops = assemble_test_ops(
        Arc::clone(&store),
        Arc::clone(&llm),
        mock_effective_config(),
        Some(Arc::new(StaticCustomModelResolver { llm })),
    );

    let created = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: Some("nightly reviewer mode".into()),
            model_preference: Some("mock-custom".into()),
            tool_selection: Some(SessionToolSelection::Only {
                names: vec!["read".into()],
            }),
        })
        .await
        .expect("create customized root session");
    let model = read_model(store.as_ref(), &SessionId::new(created.session_id.clone())).await;

    assert!(model.identity.parent.is_none());
    assert_eq!(
        model.identity.source_extension.as_deref(),
        Some("channel-a")
    );
    assert_eq!(model.identity.model_id, "mock-custom");
    assert_eq!(
        model.identity.model_override,
        Some(SessionModelOverride {
            profile_name: "alt-profile".into(),
            model_id: "mock-custom".into(),
        })
    );
    assert_eq!(
        model.system_prompt.extra.as_deref(),
        Some("nightly reviewer mode")
    );
    assert_eq!(
        model.identity.tool_selection,
        SessionToolSelection::Only {
            names: vec!["read".into()]
        }
    );

    // 动态切回全局默认，再切回显式模型。
    let (reverted, is_override) = ops
        .configure_session_model(
            SessionAccess::same(&created.session_id),
            SessionModelTarget::InheritDefault,
        )
        .await
        .expect("revert session model to global default");
    assert!(!is_override);
    assert_eq!(reverted.model, "mock");
    let updated = read_model(store.as_ref(), &SessionId::new(created.session_id)).await;
    assert_eq!(updated.identity.model_override, None);

    // "inherit" 回退 effective 默认模型(与子会话 spawn_child 语义一致)。
    let inherited = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: Some("inherit".into()),
            tool_selection: None,
        })
        .await
        .expect("create inherit root session");
    let inherited_model = read_model(store.as_ref(), &SessionId::new(inherited.session_id)).await;
    assert_eq!(inherited_model.identity.model_id, "mock");
    assert_eq!(inherited_model.identity.model_override, None);
    assert_eq!(inherited_model.system_prompt.extra, None);
}

#[tokio::test]
async fn create_root_session_rejects_unknown_model_preference() {
    let (_store, ops) = setup_ops("unused");

    let error = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: Some("gpt-9-turbo".into()),
            tool_selection: None,
        })
        .await
        .expect_err("unknown model must be rejected at the creation boundary");
    match error {
        SessionApiError::InvalidInput(message) => {
            assert!(message.contains("gpt-9-turbo"), "message: {message}");
            assert!(message.contains("mock"), "message: {message}");
        },
        error => panic!("expected InvalidInput, got: {error}"),
    }
}

#[tokio::test]
async fn fork_session_attributes_the_new_root_to_the_requesting_extension() {
    let (store, ops) = setup_ops("unused");
    let source_id = create_root(ops.as_ref(), ".", Some("channel-a")).await;

    let forked = ops
        .fork_session(fork_req(source_id.as_str(), None, Some("channel-b")))
        .await
        .expect("fork owned root");
    let fork_id = SessionId::new(forked.session_id);
    assert_ne!(fork_id, source_id);

    let source_model = read_model(store.as_ref(), &source_id).await;
    let fork_model = read_model(store.as_ref(), &fork_id).await;
    assert!(fork_model.identity.parent.is_none());
    assert_eq!(
        fork_model.identity.source_extension.as_deref(),
        Some("channel-b")
    );
    assert_eq!(fork_model.identity.model_id, source_model.identity.model_id);
    assert_eq!(
        fork_model.identity.working_dir,
        source_model.identity.working_dir
    );
    // fork 的意义:继承的 prompt 前缀(text + fingerprint)保证 KV cache 命中。
    assert_eq!(
        fork_model.system_prompt.prompt,
        source_model.system_prompt.prompt
    );
    assert_eq!(
        fork_model.system_prompt.fingerprint,
        source_model.system_prompt.fingerprint
    );
    assert_eq!(fork_model.system_prompt.source, SystemPromptSource::Native);
}

#[tokio::test]
async fn fork_session_truncates_at_cursor_and_rejects_bad_input() {
    let (store, ops) = setup_ops("truncated reply");
    let source_id = create_root(ops.as_ref(), ".", Some("channel-a")).await;
    ops.submit_turn(SubmitTurnRequest::for_session(source_id.as_str(), "hello"))
        .await
        .expect("submit source turn");
    let usage_event = |input_tokens: u64| {
        DurableEvent::session(
            source_id.clone(),
            DurableEventPayload::TokenUsageRecorded {
                usage: astrcode_core::llm::LlmTokenUsage {
                    input_tokens: Some(input_tokens),
                    output_tokens: Some(100),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        )
    };
    store
        .append_events(vec![usage_event(180_000)])
        .await
        .expect("record source usage");
    let source_model = read_model(store.as_ref(), &source_id).await;
    assert!(
        !source_model.model_context.messages.is_empty(),
        "source must carry messages before the truncation assertions"
    );

    let head = ops
        .fork_session(fork_req(source_id.as_str(), None, Some("channel-a")))
        .await
        .expect("fork at head");
    let head_model = read_model(store.as_ref(), &SessionId::new(head.session_id)).await;
    assert_eq!(
        head_model.model_context.messages.len(),
        source_model.model_context.messages.len()
    );
    assert_eq!(
        head_model.system_prompt.source,
        SystemPromptSource::Inherited
    );

    assert!(source_model.model_context.usage.is_some());
    assert_eq!(
        head_model.model_context.usage,
        source_model.model_context.usage
    );

    let fork_events = replay_all(store.as_ref(), &head_model.identity.session_id).await;
    let decoded =
        serde_json::from_slice::<Vec<StoredEvent>>(&serde_json::to_vec(&fork_events).unwrap())
            .unwrap();
    assert_eq!(
        replay(head_model.identity.session_id.clone(), &decoded)
            .unwrap()
            .model_context
            .usage,
        source_model.model_context.usage
    );

    store
        .append_events(vec![usage_event(190_000)])
        .await
        .unwrap();
    let current_model = read_model(store.as_ref(), &source_id).await;
    assert_eq!(
        current_model
            .model_context
            .usage
            .as_ref()
            .unwrap()
            .context_tokens,
        190_100
    );
    assert_ne!(
        current_model.model_context.usage,
        source_model.model_context.usage
    );
    let source_cursor = source_model.cursor();
    let historical = ops
        .fork_session(fork_req(source_id.as_str(), Some(&source_cursor), None))
        .await
        .unwrap();
    let historical_model = read_model(store.as_ref(), &SessionId::new(historical.session_id)).await;
    assert_eq!(
        historical_model.model_context.usage,
        source_model.model_context.usage
    );

    ops.submit_turn(SubmitTurnRequest::for_session(
        head_model.identity.session_id.as_str(),
        "continue after fork",
    ))
    .await
    .expect("submit fork turn");
    let continued = read_model(store.as_ref(), &head_model.identity.session_id).await;
    assert!(matches!(
        continued.model_context.compactions.as_slice(),
        [compact] if compact.strategy == astrcode_core::compaction::CompactStrategy::Auto
    ));

    // cursor 指到首个事件之前:transcript 为空但会话仍合法创建。
    let truncated = ops
        .fork_session(fork_req(source_id.as_str(), Some("0"), Some("channel-a")))
        .await
        .expect("fork at cursor 0");
    let truncated_model = read_model(store.as_ref(), &SessionId::new(truncated.session_id)).await;
    assert!(truncated_model.model_context.messages.is_empty());
    assert!(truncated_model.model_context.usage.is_none());
    assert_eq!(
        truncated_model.system_prompt.source,
        SystemPromptSource::Native
    );

    let bad_cursor = ops
        .fork_session(fork_req(source_id.as_str(), Some("not-a-seq"), None))
        .await
        .expect_err("non-decimal cursor must be rejected");
    assert!(matches!(bad_cursor, SessionApiError::InvalidInput(_)));

    let missing = ops
        .fork_session(fork_req("does-not-exist", None, None))
        .await
        .expect_err("missing source must be rejected");
    assert!(matches!(missing, SessionApiError::NotFound(_)));
}

/// 开放点固化:`dispose_root` 依赖自指访问对(caller == target)能通过
/// `verify_access` 的 recycle 校验,server 侧无需额外放宽。
#[tokio::test]
async fn recycle_session_accepts_self_referential_access_on_a_root_session() {
    let (store, ops) = setup_ops("unused");
    let session_id = create_root(ops.as_ref(), ".", Some("channel-a")).await;

    let access = SessionAccessPair::same(session_id.as_str());
    ops.recycle_session(access.as_access())
        .await
        .expect("self-referential recycle must pass access verification");

    assert!(
        store.session_read_model(&session_id).await.is_err(),
        "recycled session leaves the active projection"
    );
}

#[tokio::test]
async fn reactivate_restores_runtime_parent_relation_and_is_idempotent() {
    let (blocking_store, store, root_id, ops) = setup_blocking_root_ops("unused").await;
    let child_id = spawn_test_child(&ops, &root_id, "reactivated-child").await;
    let access = || SessionAccess::new(root_id.as_str(), child_id.as_str());

    assert_eq!(
        ops.session_state(access()).await.unwrap().lifecycle,
        SessionLifecycleState::Active
    );
    ops.recycle_session(access()).await.unwrap();
    assert_eq!(
        ops.session_state(access()).await.unwrap().lifecycle,
        SessionLifecycleState::Recycled
    );
    assert!(
        read_model(store.as_ref(), &root_id)
            .await
            .agent_sessions
            .is_empty(),
        "recycling must remove the active child relation"
    );

    let reactivated = ops.reactivate_session(access()).await.unwrap();
    assert!(reactivated.reactivated);
    assert_eq!(
        ops.session_state(access()).await.unwrap().lifecycle,
        SessionLifecycleState::Active
    );
    assert!(
        find_child_link(
            read_model(store.as_ref(), &root_id).await.as_ref(),
            &child_id
        )
        .is_some(),
        "reactivation must restore the parent projection link"
    );

    let repeated = ops.reactivate_session(access()).await.unwrap();
    assert!(!repeated.reactivated, "repeat activation should be a no-op");
    assert_eq!(
        read_model(store.as_ref(), &root_id)
            .await
            .agent_sessions
            .iter()
            .filter(|link| link.child_session_id == child_id)
            .count(),
        1,
        "idempotent activation must not duplicate the parent link"
    );

    ops.recycle_session(access()).await.unwrap();
    blocking_store.fail_next_sync_for(root_id.clone()).await;
    let failed = ops.reactivate_session(access()).await.unwrap_err();
    assert!(
        failed.to_string().contains("injected durable sync failure"),
        "reactivation must report the parent relation sync failure: {failed}"
    );
    assert_eq!(
        ops.session_state(access()).await.unwrap().lifecycle,
        SessionLifecycleState::Recycled,
        "a failed relation sync must return the child to recycled storage"
    );
    assert!(
        read_model(store.as_ref(), &root_id)
            .await
            .agent_sessions
            .is_empty(),
        "reactivation rollback must remove the partially restored parent link"
    );
}

#[tokio::test]
async fn same_session_submit_uses_scheduler_without_child_relations() {
    let (store, session_id, ops) = setup_root_ops("same-session output").await;

    let unsupported = ops
        .submit_turn(
            SubmitTurnRequest::for_session(session_id.as_str(), "invalid root cleanup")
                .wait_for_result(false)
                .notify_parent_on_complete(Some("notify".into()))
                .recycle_on_complete(true),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(unsupported, SessionApiError::Unsupported(_)),
        "same-session child-only completion options should be rejected"
    );

    let sync_result = ops
        .submit_turn(SubmitTurnRequest::for_session(
            session_id.as_str(),
            "synchronous root turn",
        ))
        .await
        .unwrap();
    assert!(
        matches!(
            sync_result,
            SubmitTurnResult::Completed {
                ref content,
                user_message_id: Some(_),
                assistant_message_id: Some(_),
            } if content == "same-session output"
        ),
        "same-session sync should return the turn output with message IDs"
    );

    let async_result = ops
        .submit_turn(
            SubmitTurnRequest::for_session(session_id.as_str(), "background root turn")
                .wait_for_result(false),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            async_result,
            SubmitTurnResult::Backgrounded {
                ref task_id,
                session_id: ref returned_session_id,
            } if !task_id.is_empty() && returned_session_id == session_id.as_str()
        ),
        "same-session async should be owned by the scheduler"
    );

    assert!(
        wait_for_idle(&ops, &session_id).await,
        "the scheduler watcher should settle the background root turn"
    );

    let follow_up = ops
        .submit_turn(SubmitTurnRequest::for_session(
            session_id.as_str(),
            "follow-up root turn",
        ))
        .await
        .unwrap();
    assert!(matches!(follow_up, SubmitTurnResult::Completed { .. }));
    assert!(
        read_model(store.as_ref(), &session_id)
            .await
            .agent_sessions
            .is_empty(),
        "same-session turns must not create child relation events"
    );
}

#[tokio::test]
async fn cancelled_sync_request_keeps_independent_completion_owner() {
    let (store, parent_id, ops, release) = setup_gated_root_ops().await;

    let root_ops = Arc::clone(&ops);
    let root_id = parent_id.clone();
    let root_request = tokio::spawn(async move {
        root_ops
            .submit_turn(SubmitTurnRequest::for_session(
                root_id.as_str(),
                "cancel root request",
            ))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), release.wait_until_started())
        .await
        .expect("root provider did not start");
    assert!(ops.scheduler.has_active_turn(&parent_id));
    cancel_task(root_request).await;
    release.notify_one();
    assert!(
        wait_for_idle(&ops, &parent_id).await,
        "cancelling a same-session request must not cancel its completion owner"
    );
    assert!(
        read_model(store.as_ref(), &parent_id)
            .await
            .agent_sessions
            .is_empty()
    );

    let child_id = spawn_test_child(&ops, &parent_id, "cancelled-request-child").await;
    let mut child_request =
        spawn_submit_child(&ops, &parent_id, &child_id, "cancel child request", true);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = release.wait_until_started() => {},
            result = &mut child_request => {
                panic!("child request completed before provider start: {result:?}");
            },
        }
    })
    .await
    .expect("child provider did not start");
    assert!(ops.scheduler.has_active_turn(&child_id));
    cancel_task(child_request).await;
    release.notify_one();
    let child_completed = || async {
        let model = read_model(store.as_ref(), &parent_id).await;
        find_child_link(&model, &child_id)
            .is_some_and(|link| link.status == AgentSessionStatus::Completed)
    };
    wait_until_async(Duration::from_secs(2), || async {
        !ops.scheduler.has_active_turn(&child_id) && child_completed().await
    })
    .await;
    assert!(
        !ops.scheduler.has_active_turn(&child_id),
        "cancelling a child request must not cancel its completion owner"
    );
    assert!(
        child_completed().await,
        "the independent child owner must persist the parent terminal"
    );
}

#[tokio::test]
async fn cancelled_child_create_keeps_parent_gate_until_creation_settles() {
    let (blocking_store, store, parent_id, ops) = setup_blocking_root_ops("unused").await;

    blocking_store.child_create.arm();
    let child_caller = spawn_create_child(&ops, &parent_id, "cancelled-caller-child");
    blocking_store.child_create.wait_started().await;
    cancel_task(child_caller).await;

    let delete_parent = spawn_delete(&ops.scheduler, &parent_id);
    assert_still_pending(
        &delete_parent,
        "the detached child owner must retain the parent operation gate",
    )
    .await;

    blocking_store.child_create.release();
    delete_parent.await.unwrap().unwrap();
    assert!(
        store.session_read_model(&parent_id).await.is_err(),
        "parent deletion must finish after the child creation transaction settles"
    );
}

#[tokio::test]
async fn session_tree_close_serializes_child_creation_and_parent_links() {
    let (blocking_store, store, parent_id, ops) = setup_blocking_root_ops("unused").await;

    let recycled_child_id = spawn_test_child(&ops, &parent_id, "recycled-child").await;
    blocking_store.fail_next_recycled_event();
    let recycle_error = ops
        .recycle_session(SessionAccess::new(
            parent_id.as_str(),
            recycled_child_id.as_str(),
        ))
        .await
        .unwrap_err();
    assert!(
        recycle_error.to_string().contains("event emit failed"),
        "relation append failure should be returned: {recycle_error}"
    );
    assert!(
        store.session_read_model(&recycled_child_id).await.is_ok(),
        "failed relation append should restore the recycled child for retry"
    );
    assert!(
        find_child_link(
            read_model(store.as_ref(), &parent_id).await.as_ref(),
            &recycled_child_id
        )
        .is_some(),
        "rollback should preserve the parent relation"
    );

    ops.recycle_session(SessionAccess::new(
        parent_id.as_str(),
        recycled_child_id.as_str(),
    ))
    .await
    .unwrap();
    let parent_after_child_recycle = read_model(store.as_ref(), &parent_id).await;
    assert!(
        find_child_link(&parent_after_child_recycle, &recycled_child_id).is_none(),
        "recycle should remove the child link from its real parent"
    );
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert_eq!(
        count_recycled(&parent_events, &recycled_child_id),
        1,
        "tree close should write the recycled relation exactly once"
    );

    let deleted_child_id = spawn_test_child(&ops, &parent_id, "deleted-child").await;
    ops.scheduler
        .delete_session(&deleted_child_id)
        .await
        .unwrap();
    let parent_after_child_delete = read_model(store.as_ref(), &parent_id).await;
    let deleted_link = find_child_link(&parent_after_child_delete, &deleted_child_id)
        .expect("deleted child should retain an auditable terminal link");
    assert_eq!(deleted_link.status, AgentSessionStatus::Failed);
    assert_eq!(deleted_link.error.as_deref(), Some("deleted"));

    let partially_deleted_child_id =
        spawn_test_child(&ops, &parent_id, "partially-deleted-child").await;
    blocking_store.fail_next_deleted_event();
    let delete_error = ops
        .scheduler
        .delete_session(&partially_deleted_child_id)
        .await
        .unwrap_err();
    assert!(
        delete_error
            .to_string()
            .contains("was deleted, but updating its parent"),
        "irreversible delete should report the partial relation failure: {delete_error}"
    );
    assert!(
        store
            .session_read_model(&partially_deleted_child_id)
            .await
            .is_err(),
        "the partial failure must not imply that deleted child storage was restored"
    );
    let parent_after_partial_delete = read_model(store.as_ref(), &parent_id).await;
    let partial_link = find_child_link(&parent_after_partial_delete, &partially_deleted_child_id)
        .expect("failed relation write should leave the existing parent link intact");
    assert_eq!(partial_link.status, AgentSessionStatus::Running);

    let cancelled_delete_id = spawn_test_child(&ops, &parent_id, "cancelled-delete-owner").await;
    blocking_store.delete.arm();
    let delete_request = spawn_delete(&ops.scheduler, &cancelled_delete_id);
    blocking_store.delete.wait_started().await;
    cancel_task(delete_request).await;
    blocking_store.delete.release();
    assert!(
        wait_until_async(Duration::from_secs(2), || async {
            store
                .session_read_model(&cancelled_delete_id)
                .await
                .is_err()
        })
        .await,
        "the admitted delete owner must survive request cancellation"
    );

    let cancelled_recycle_id = spawn_test_child(&ops, &parent_id, "cancelled-recycle-owner").await;
    blocking_store.recycle.arm();
    let recycle_scheduler = Arc::clone(&ops.scheduler);
    let recycle_id = cancelled_recycle_id.clone();
    let recycle_request =
        tokio::spawn(async move { recycle_scheduler.recycle_session(&recycle_id).await });
    blocking_store.recycle.wait_started().await;
    cancel_task(recycle_request).await;
    blocking_store.recycle.release();
    assert!(
        wait_until_async(Duration::from_secs(2), || async {
            store
                .session_read_model(&cancelled_recycle_id)
                .await
                .is_err()
        })
        .await,
        "the admitted recycle owner must survive request cancellation"
    );

    let settling_child_id = spawn_test_child(&ops, &parent_id, "settling-child").await;
    blocking_store
        .pause_next_sync_for(settling_child_id.clone())
        .await;
    submit_child_bg(&ops, &parent_id, &settling_child_id, "finish before close").await;
    blocking_store.sync_pause.wait_started().await;

    let close_during_settle = spawn_delete(&ops.scheduler, &settling_child_id);
    assert_still_pending(
        &close_during_settle,
        "tree close must wait until active TurnOwner settles",
    )
    .await;
    blocking_store.sync_pause.release();
    close_during_settle.await.unwrap().unwrap();

    blocking_store.child_create.arm();
    let first_child = spawn_create_child(&ops, &parent_id, "inflight-child");
    blocking_store.child_create.wait_started().await;

    let delete_scheduler = Arc::clone(&ops.scheduler);
    let delete_parent_id = parent_id.clone();
    let (delete_started_tx, delete_started_rx) = oneshot::channel();
    let delete_parent = tokio::spawn(async move {
        let _ = delete_started_tx.send(());
        delete_scheduler.delete_session(&delete_parent_id).await
    });
    delete_started_rx.await.unwrap();
    tokio::task::yield_now().await;

    let late_child = spawn_create_child(&ops, &parent_id, "late-child");

    blocking_store.fail_next_delete();
    blocking_store.child_create.release();
    let first_child = first_child.await.unwrap().unwrap();
    let delete_error = delete_parent.await.unwrap().unwrap_err();
    let late_error = late_child.await.unwrap().unwrap_err();

    assert!(
        delete_error
            .to_string()
            .contains("injected session delete failure"),
        "the descendant storage failure should be returned: {delete_error}"
    );
    assert!(
        late_error.to_string().contains("session is closing"),
        "late child creation should be rejected by the parent gate: {late_error}"
    );
    let first_child_id = SessionId::from(first_child.session_id);
    assert!(
        store.session_read_model(&parent_id).await.is_ok(),
        "a descendant delete failure must leave its ancestors retryable"
    );
    assert!(
        store.session_read_model(&first_child_id).await.is_ok(),
        "the failed descendant must remain available for retry"
    );

    ops.scheduler.delete_session(&parent_id).await.unwrap();
    assert!(
        store.session_read_model(&parent_id).await.is_err(),
        "retry should remove the parent"
    );
    assert!(
        store.session_read_model(&first_child_id).await.is_err(),
        "retry should remove the child persisted before the gate closed"
    );
}

#[tokio::test]
async fn recycle_repairs_stale_durable_turn_without_registry_ownership() {
    let (blocking_store, store, session_id, ops) = setup_blocking_root_ops("unused").await;
    let stale_turn_id = new_turn_id();
    store
        .append_event(DurableEvent::new(
            session_id.clone(),
            Some(stale_turn_id),
            DurableEventPayload::TurnStarted,
        ))
        .await
        .unwrap();

    ops.scheduler.recycle_session(&session_id).await.unwrap();
    blocking_store.restore_session(&session_id).await.unwrap();

    let restored = read_model(store.as_ref(), &session_id).await;
    assert_eq!(restored.execution.phase, astrcode_core::event::Phase::Idle);
    assert!(
        replay_all(store.as_ref(), &session_id)
            .await
            .iter()
            .any(|event| {
                matches!(
                    &event.payload,
                    DurableEventPayload::TurnEnded {
                        reason: astrcode_core::event::TurnEndReason::Interrupted { .. },
                    }
                )
            }),
        "destructive close must persist a stale-turn terminal before recycling"
    );
}

#[tokio::test]
async fn settling_owner_serializes_tree_close_and_parent_abort() {
    let (blocking_store, store, parent_id, ops) =
        setup_blocking_root_ops("completed before close").await;

    let close_child_id = spawn_test_child(&ops, &parent_id, "close-settling-child").await;
    blocking_store
        .pause_next_sync_for(close_child_id.clone())
        .await;
    let close_submit = spawn_submit_child(
        &ops,
        &parent_id,
        &close_child_id,
        "finish immediately",
        false,
    );
    blocking_store.sync_pause.wait_started().await;

    let close_delete = spawn_delete(&ops.scheduler, &close_child_id);
    assert_still_pending(
        &close_delete,
        "tree close must wait while TurnOwner is settling",
    )
    .await;
    blocking_store.sync_pause.release();
    close_submit.await.unwrap().unwrap();
    close_delete.await.unwrap().unwrap();

    let abort_child_id = spawn_test_child(&ops, &parent_id, "abort-race-child").await;
    blocking_store
        .pause_next_sync_for(abort_child_id.clone())
        .await;
    let abort_submit = spawn_submit_child(
        &ops,
        &parent_id,
        &abort_child_id,
        "finish before parent abort",
        false,
    );
    blocking_store.sync_pause.wait_started().await;
    let parent_abort = spawn_abort(&ops.scheduler, &parent_id);
    assert_still_pending(
        &parent_abort,
        "parent abort must wait for settling TurnOwner to finish",
    )
    .await;
    blocking_store.sync_pause.release();
    abort_submit.await.unwrap().unwrap();
    assert!(
        !parent_abort.await.unwrap().unwrap(),
        "draining an already-settling child is not a cancellation"
    );

    let sync_child_id = spawn_test_child(&ops, &parent_id, "sync-race-child").await;
    blocking_store
        .pause_next_sync_for(sync_child_id.clone())
        .await;
    let sync_submit = spawn_submit_child(
        &ops,
        &parent_id,
        &sync_child_id,
        "finish synchronously",
        true,
    );
    blocking_store.sync_pause.wait_started().await;
    let sync_delete = spawn_delete(&ops.scheduler, &sync_child_id);
    assert_still_pending(
        &sync_delete,
        "tree close must wait for sync child parent terminal settlement",
    )
    .await;
    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    blocking_store.sync_pause.release();
    let sync_error = sync_submit.await.unwrap().unwrap_err();
    assert!(
        sync_error
            .to_string()
            .contains("injected durable sync failure"),
        "sync completion should surface the required parent fsync failure: {sync_error}"
    );
    sync_delete.await.unwrap().unwrap();

    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    for child_id in [&close_child_id, &abort_child_id, &sync_child_id] {
        assert_eq!(
            count_settled(&parent_events, child_id),
            1,
            "TurnOwner ownership must write exactly one parent terminal for {child_id}"
        );
    }
    for child_id in [&abort_child_id, &sync_child_id] {
        assert!(
            has_settled_completed(&parent_events, child_id),
            "the winning TurnOwner should keep {child_id} completed"
        );
    }
}

#[tokio::test]
async fn transient_parent_sync_failure_retries_settlement_automatically() {
    let (blocking_store, store, parent_id, ops, release) = setup_blocking_gated_root_ops().await;

    let child_id = spawn_test_child(&ops, &parent_id, "retry-settle-child").await;
    blocking_store.pause_next_sync_for(child_id.clone()).await;
    submit_child_bg(&ops, &parent_id, &child_id, "complete later").await;
    release.wait_until_started().await;
    release.notify_one();
    blocking_store.sync_pause.wait_started().await;
    assert!(ops.scheduler.has_active_turn(&child_id));

    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    blocking_store.sync_pause.release();

    assert!(
        wait_for_idle(&ops, &child_id).await,
        "TurnOwner must automatically retry and clear registry after transient parent sync failure"
    );
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert_eq!(count_settled(&parent_events, &child_id), 1);
    assert!(has_settled_completed(&parent_events, &child_id));
}

#[tokio::test]
async fn cascade_terminal_failure_reconciles_all_children_on_retry() {
    let (blocking_store, store, parent_id, ops, _release) = setup_blocking_gated_root_ops().await;

    let mut child_ids = Vec::new();
    for name in ["first-guarded-child", "second-guarded-child"] {
        let child_id = spawn_test_child(&ops, &parent_id, name).await;
        submit_child_bg(&ops, &parent_id, &child_id, "wait for abort").await;
        child_ids.push(child_id);
    }
    for child_id in &child_ids {
        assert!(wait_for_active(&ops, child_id).await);
    }

    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    let abort_error = ops.scheduler.abort(&parent_id).await.unwrap_err();
    assert!(
        abort_error
            .to_string()
            .contains("injected durable sync failure"),
        "cascade should surface the required terminal sync failure: {abort_error}"
    );
    assert!(
        !read_model(store.as_ref(), &parent_id)
            .await
            .agent_sessions
            .is_empty(),
        "terminal failure must not lose the unsettled child owner"
    );

    ops.scheduler.abort(&parent_id).await.unwrap();
    assert!(
        wait_until_async(Duration::from_secs(2), || async {
            read_model(store.as_ref(), &parent_id)
                .await
                .agent_sessions
                .is_empty()
        })
        .await,
        "retry should reconcile the uncertain terminal and recycle every child"
    );
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    for child_id in &child_ids {
        assert!(has_settled_failed(&parent_events, child_id));
        assert_eq!(count_recycled(&parent_events, child_id), 1);
    }
}

#[tokio::test]
async fn inject_message_during_active_turn_binds_turn_id() {
    let (store, parent_id, ops, release) = setup_gated_root_ops().await;
    let child_id = spawn_test_child(&ops, &parent_id, "inject-child").await;
    submit_child_bg(&ops, &parent_id, &child_id, "start turn").await;

    assert!(
        wait_for_active(&ops, &child_id).await,
        "child turn should be active before inject"
    );
    // 等 turn 进入首个 provider 调用：step 0 的吸收点已过，inject 必然落在 step 内部。
    release.wait_until_started().await;

    let outcome = ops
        .inject_message(
            SessionAccess::new(parent_id.as_str(), child_id.as_str()),
            "mid-turn inject".into(),
        )
        .await
        .unwrap();

    // 接受 ≠ 进入 transcript：只落归属活跃 turn 的 UserInputAccepted。
    let events = replay_all(store.as_ref(), &child_id).await;
    let accepted = find_accepted_input(&events, "mid-turn inject")
        .expect("inject must durably accept the input");
    let injected_turn_id = accepted
        .turn_id
        .as_ref()
        .expect("active-turn inject must bind turn_id")
        .clone();
    assert_eq!(
        outcome,
        SessionDeliveryOutcome::Injected {
            turn_id: injected_turn_id.to_string(),
        }
    );
    assert!(
        find_user_message(&events, "mid-turn inject").is_none(),
        "accepted input must not enter the transcript before the next step boundary"
    );

    // step 边界吸收：放行首个 provider 响应后,turn 为吸收再跑一个 step。
    release.notify_one();
    wait_until_async(Duration::from_secs(2), || async {
        let events = replay_all(store.as_ref(), &child_id).await;
        find_user_message(&events, "mid-turn inject").is_some()
    })
    .await;
    let events = replay_all(store.as_ref(), &child_id).await;
    let absorbed = find_user_message(&events, "mid-turn inject")
        .expect("absorbed UserMessage must be durable");
    assert_eq!(absorbed.turn_id.as_ref(), Some(&injected_turn_id));
    let DurableEventPayload::UserMessage { accepted_seq, .. } = &absorbed.payload else {
        unreachable!()
    };
    assert_eq!(*accepted_seq, Some(accepted.seq));

    release.notify_one();
    wait_for_idle(&ops, &child_id).await;
}

#[tokio::test]
async fn inject_message_when_idle_starts_turn() {
    let (_store, session_id, ops, release) = setup_gated_root_ops().await;

    assert!(
        !ops.scheduler.has_active_turn(&session_id),
        "session should start idle"
    );

    let outcome = ops
        .inject_message(
            SessionAccess::same(session_id.as_str()),
            "mid-turn injected user message".into(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SessionDeliveryOutcome::Started { .. }));

    assert!(
        wait_for_active(&ops, &session_id).await,
        "idle inject must start a turn"
    );

    release.notify_one();
    wait_for_idle(&ops, &session_id).await;
}

#[tokio::test]
async fn inject_message_after_turn_enters_settling_starts_new_turn() {
    let (blocking_store, store, session_id, ops, release) = setup_blocking_gated_root_ops().await;

    let SessionDeliveryOutcome::Started {
        turn_id: first_turn_id,
    } = ops
        .inject_message(SessionAccess::same(session_id.as_str()), "initial".into())
        .await
        .unwrap()
    else {
        panic!("expected Started");
    };
    release.wait_until_started().await;
    blocking_store.pause_next_sync_for(session_id.clone()).await;
    release.notify_one();
    blocking_store.sync_pause.wait_started().await;
    assert!(ops.scheduler.has_active_turn(&session_id));

    let inject_ops = Arc::clone(&ops);
    let inject_sid = session_id.clone();
    let late_inject = tokio::spawn(async move {
        inject_ops
            .inject_message(
                SessionAccess::same(inject_sid.as_str()),
                "late injected user message".into(),
            )
            .await
    });
    tokio::task::yield_now().await;
    blocking_store.sync_pause.release();

    let outcome = late_inject.await.unwrap().unwrap();
    assert!(
        matches!(
            outcome,
            SessionDeliveryOutcome::Started { ref turn_id } if turn_id != &first_turn_id
        ),
        "injecting during Settling must wait for settlement and start a fresh turn, got \
         {outcome:?}"
    );
    release.notify_waiters();

    wait_until_async(Duration::from_secs(2), || async {
        let events = replay_all(store.as_ref(), &session_id).await;
        find_user_message(&events, "late injected user message").is_some_and(|event| {
            event.turn_id.as_ref().map(|id| id.as_str()) != Some(first_turn_id.as_str())
        })
    })
    .await;

    let events = replay_all(store.as_ref(), &session_id).await;
    let injected = find_user_message(&events, "late injected user message")
        .expect("late injected user message should be written");
    assert_ne!(
        injected.turn_id.as_ref().map(|id| id.as_str()),
        Some(first_turn_id.as_str()),
        "late injected user message must start a fresh turn, not attach to the completed one"
    );
    wait_for_idle(&ops, &session_id).await;
}

#[tokio::test]
async fn queue_or_start_during_active_turn_queues_fifo() {
    let (store, session_id, ops, release) = setup_gated_root_ops().await;

    let outcome = ops
        .queue_or_start(
            SessionAccess::same(session_id.as_str()),
            "first user message".into(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SessionDeliveryOutcome::Started { .. }));
    release.wait_until_started().await;

    let outcome = ops
        .queue_or_start(
            SessionAccess::same(session_id.as_str()),
            "queued follow-up".into(),
        )
        .await
        .unwrap();
    assert_eq!(outcome, SessionDeliveryOutcome::Queued { queue_len: 1 });

    // 排队 ≠ 注入：pending 输入不归属当前活跃 turn。
    let events = replay_all(store.as_ref(), &session_id).await;
    let accepted = find_accepted_input(&events, "queued follow-up")
        .expect("queued input must be durably accepted");
    assert!(
        accepted.turn_id.is_none(),
        "queued input must not bind the active turn"
    );

    // 当前 turn 结束后,队列自动开新 turn 并吸收该输入。
    release.notify_one();
    assert!(
        wait_until_async(Duration::from_secs(2), || async {
            let events = replay_all(store.as_ref(), &session_id).await;
            find_user_message(&events, "queued follow-up").is_some()
        })
        .await,
        "queued input must start a follow-up turn"
    );

    release.notify_waiters();
    wait_for_idle(&ops, &session_id).await;
}

#[tokio::test]
async fn defer_context_during_active_turn_binds_turn_id() {
    let (store, session_id, ops, release) = setup_gated_root_ops().await;

    let idle_error = ops
        .defer_context(
            SessionAccess::same(session_id.as_str()),
            "deferred context while idle".into(),
        )
        .await
        .expect_err("idle defer_context must fail instead of starting a turn");
    assert!(
        matches!(idle_error, SessionApiError::NoActiveTurn(_)),
        "idle defer_context must return a typed no-active-turn error, got {idle_error:?}"
    );
    assert!(!ops.scheduler.has_active_turn(&session_id));

    let SessionDeliveryOutcome::Started {
        turn_id: active_turn_id,
    } = ops
        .queue_or_start(
            SessionAccess::same(session_id.as_str()),
            "first user message".into(),
        )
        .await
        .unwrap()
    else {
        panic!("expected Started");
    };
    release.wait_until_started().await;

    let outcome = ops
        .defer_context(
            SessionAccess::same(session_id.as_str()),
            "deferred context".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SessionDeliveryOutcome::Injected {
            turn_id: active_turn_id.clone(),
        }
    );

    let events = replay_all(store.as_ref(), &session_id).await;
    let accepted = find_accepted_input(&events, "deferred context")
        .expect("defer_context must durably accept the input");
    assert_eq!(
        accepted.turn_id.as_ref().map(|id| id.as_str()),
        Some(active_turn_id.as_str())
    );

    release.notify_waiters();
    wait_for_idle(&ops, &session_id).await;
}

#[tokio::test]
async fn submit_turn_sync_returns_llm_output() {
    let (store, parent_id, ops) = setup_root_ops("hello from child").await;

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                system_prompt: Some("be helpful".into()),
                ..test_child_request("test-child")
            },
        )
        .await
        .unwrap();

    let result = ops
        .submit_turn(SubmitTurnRequest::for_child(
            parent_id.as_str(),
            &handle.session_id,
            "say hello",
        ))
        .await
        .unwrap();

    match result {
        SubmitTurnResult::Completed {
            content,
            user_message_id,
            assistant_message_id,
        } => {
            assert_eq!(content, "hello from child");
            assert!(user_message_id.is_some());
            assert!(assistant_message_id.is_some());
        },
        SubmitTurnResult::Backgrounded { .. } => {
            panic!("expected Completed, got Backgrounded");
        },
    }

    // 父 session 应有 AgentSessionCompleted 事件
    let parent_model = read_model(store.as_ref(), &parent_id).await;
    assert_eq!(parent_model.agent_sessions.len(), 1);
    assert_eq!(
        parent_model.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );
}

#[tokio::test]
async fn submit_turn_sync_respects_recycle_on_complete() {
    let (store, parent_id, ops) = setup_root_ops("ephemeral sync output").await;
    let child_id = spawn_test_child(&ops, &parent_id, "ephemeral-sync-child").await;

    let result = ops
        .submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), "work once")
                .recycle_on_complete(true),
        )
        .await
        .unwrap();

    match result {
        SubmitTurnResult::Completed { content, .. } => {
            assert_eq!(content, "ephemeral sync output");
        },
        SubmitTurnResult::Backgrounded { .. } => {
            panic!("expected Completed, got Backgrounded");
        },
    }

    assert!(!ops.scheduler.has_active_turn(&child_id));
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert!(has_settled_completed(&parent_events, &child_id));
    assert_eq!(count_recycled(&parent_events, &child_id), 1);
    assert!(
        read_model(store.as_ref(), &parent_id)
            .await
            .agent_sessions
            .is_empty()
    );
}

#[tokio::test]
async fn submit_turn_async_returns_backgrounded_and_completes() {
    let (store, parent_id, ops) = setup_root_ops("async result").await;
    let child_id = spawn_test_child(&ops, &parent_id, "async-child").await;

    let result = ops
        .submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), "do async work")
                .wait_for_result(false)
                .notify_parent_on_complete(Some("[done]".into())),
        )
        .await
        .unwrap();

    match &result {
        SubmitTurnResult::Backgrounded {
            task_id,
            session_id,
        } => {
            assert!(!task_id.is_empty());
            assert_eq!(session_id, child_id.as_str());
        },
        SubmitTurnResult::Completed { .. } => {
            panic!("expected Backgrounded, got Completed");
        },
    }

    // 给后台任务完成；completion watcher 会自动 drain，无需手动调用
    wait_until_async(Duration::from_secs(5), || async {
        let parent_model = read_model(store.as_ref(), &parent_id).await;
        parent_model.agent_sessions.len() == 1
            && parent_model.agent_sessions[0].status == AgentSessionStatus::Completed
    })
    .await;

    // 父 session 应有 AgentSessionCompleted
    let parent_model = read_model(store.as_ref(), &parent_id).await;
    assert_eq!(parent_model.agent_sessions.len(), 1);
    assert_eq!(
        parent_model.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );

    // notify_parent_on_complete 消息应存在，且包含子 agent 输出
    let has_notify = parent_model.model_context.messages.iter().any(|m| {
        m.message.content.iter().any(|c| {
            matches!(
                c,
                astrcode_core::llm::LlmContent::Text { text }
                    if text.contains("<background-agent-notification>")
                        && text.contains("async result")
            )
        })
    });
    assert!(
        has_notify,
        "notify_parent_on_complete should inject agent output in notification"
    );
}

#[tokio::test]
async fn submit_turn_async_recycle_on_complete_drains_without_manual_call() {
    let (store, parent_id, ops) = setup_root_ops("recycled child output").await;
    let child_id = spawn_test_child(&ops, &parent_id, "recycle-child").await;

    let result = ops
        .submit_turn(
            SubmitTurnRequest::for_child(
                parent_id.as_str(),
                child_id.as_str(),
                "work then recycle",
            )
            .wait_for_result(false)
            .recycle_on_complete(true),
        )
        .await
        .unwrap();

    assert!(
        matches!(result, SubmitTurnResult::Backgrounded { .. }),
        "expected Backgrounded"
    );

    wait_until_async(Duration::from_secs(5), || async {
        let parent_events = replay_all(store.as_ref(), &parent_id).await;
        has_settled_completed(&parent_events, &child_id)
            && count_recycled(&parent_events, &child_id) > 0
    })
    .await;

    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert!(
        has_settled_completed(&parent_events, &child_id),
        "completion watcher should write AgentSessionCompleted"
    );
    assert_eq!(
        count_recycled(&parent_events, &child_id),
        1,
        "completion watcher should recycle child session exactly once"
    );
    assert!(
        !ops.scheduler.has_active_turn(&child_id),
        "recycle must release registry without leaving a stale active entry"
    );
}

#[tokio::test]
async fn closing_running_background_child_does_not_notify_parent() {
    let (store, parent_id, ops, release) = setup_gated_root_ops().await;

    // 1. delete_session on a running background child must not wake parent with aborted notice.
    let deleted_child = spawn_test_child(&ops, &parent_id, "deleted-bg-child").await;
    ops.submit_turn(
        SubmitTurnRequest::for_child(
            parent_id.as_str(),
            deleted_child.as_str(),
            "work cancelled by delete",
        )
        .wait_for_result(false)
        .notify_parent_on_complete(Some("must not notify on delete".into())),
    )
    .await
    .unwrap();
    release.wait_until_started().await;
    assert!(wait_for_active(&ops, &deleted_child).await);

    ops.scheduler.delete_session(&deleted_child).await.unwrap();
    assert!(!ops.scheduler.has_active_turn(&deleted_child));
    assert!(store.session_read_model(&deleted_child).await.is_err());

    // 2. recycle_session on a running background child must also suppress parent notification.
    let recycled_child = spawn_test_child(&ops, &parent_id, "recycled-bg-child").await;
    ops.submit_turn(
        SubmitTurnRequest::for_child(
            parent_id.as_str(),
            recycled_child.as_str(),
            "work cancelled by recycle",
        )
        .wait_for_result(false)
        .notify_parent_on_complete(Some("must not notify on recycle".into())),
    )
    .await
    .unwrap();
    release.wait_until_started().await;
    assert!(wait_for_active(&ops, &recycled_child).await);

    ops.scheduler
        .recycle_session(&recycled_child)
        .await
        .unwrap();
    assert!(!ops.scheduler.has_active_turn(&recycled_child));

    // Give any stray spawned notification task a chance to run if the suppression were broken.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !ops.scheduler.has_active_turn(&parent_id),
        "closing a running background child must not start a turn on parent"
    );
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert!(
        find_user_message(&parent_events, "<background-agent-notification>").is_none(),
        "closing a running background child must not emit a parent notification; events: \
         {parent_events:?}"
    );
    assert_eq!(count_recycled(&parent_events, &recycled_child), 1);
}

#[tokio::test]
async fn parent_abort_classifies_child_by_state_before_settling() {
    let (blocking_store, store, parent_id, ops, release) = setup_blocking_gated_root_ops().await;
    let child_id = spawn_test_child(&ops, &parent_id, "completed-settling").await;

    blocking_store.pause_next_sync_for(child_id.clone()).await;
    ops.submit_turn(
        SubmitTurnRequest::for_child(
            parent_id.as_str(),
            child_id.as_str(),
            "complete before parent abort",
        )
        .wait_for_result(false)
        .notify_parent_on_complete(Some("cascade completion".into())),
    )
    .await
    .unwrap();
    release.wait_until_started().await;
    release.notify_one();
    blocking_store.sync_pause.wait_started().await;
    assert!(ops.scheduler.has_active_turn(&child_id));

    let abort = spawn_abort(&ops.scheduler, &parent_id);
    assert_still_pending(
        &abort,
        "parent abort should wait while already-completed child finishes settling",
    )
    .await;
    blocking_store.sync_pause.release();
    assert!(
        !abort.await.unwrap().unwrap(),
        "draining an already-settling descendant is not a cancellation"
    );

    let parent_model = read_model(store.as_ref(), &parent_id).await;
    assert_eq!(parent_model.agent_sessions.len(), 1);
    assert_eq!(
        parent_model.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );
    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert!(has_settled_completed(&parent_events, &child_id));
    assert!(!has_settled_failed(&parent_events, &child_id));

    wait_until_async(Duration::from_secs(2), || async {
        let events = replay_all(store.as_ref(), &parent_id).await;
        find_user_message(&events, "<background-agent-notification>").is_some()
    })
    .await;
    let observed_parent_events = replay_all(store.as_ref(), &parent_id).await;
    let notification =
        find_user_message(&observed_parent_events, "<background-agent-notification>").map(
            |event| match &event.payload {
                DurableEventPayload::UserMessage { text, .. } => text.clone(),
                _ => unreachable!(),
            },
        );
    release.notify_one();
    let notification = notification.unwrap_or_else(|| {
        panic!(
            "deferred completion notification should be accepted; parent events: \
             {observed_parent_events:?}"
        )
    });
    assert!(notification.contains("<status>completed</status>"));
    assert!(notification.contains("<summary>cascade completion</summary>"));
    assert!(
        wait_for_idle(&ops, &parent_id).await,
        "the deferred parent notification turn should settle after release"
    );

    let cancelled_parent_id = seed_root_session(&store).await;
    let cancelled_child_id =
        spawn_test_child(&ops, &cancelled_parent_id, "shutdown-while-running").await;
    submit_child_bg(
        &ops,
        &cancelled_parent_id,
        &cancelled_child_id,
        "complete after cascade shutdown",
    )
    .await;
    release.wait_until_started().await;
    assert!(wait_for_active(&ops, &cancelled_child_id).await);

    blocking_store
        .pause_next_sync_for(cancelled_child_id.clone())
        .await;
    let abort = spawn_abort(&ops.scheduler, &cancelled_parent_id);
    blocking_store.sync_pause.wait_started().await;
    release.notify_one();
    blocking_store.sync_pause.release();
    assert!(
        abort.await.unwrap().unwrap(),
        "a child first observed running must count as cancelled"
    );

    let cancelled_parent_events = replay_all(store.as_ref(), &cancelled_parent_id).await;
    assert!(has_settled_failed(
        &cancelled_parent_events,
        &cancelled_child_id
    ));
}

#[tokio::test]
async fn parent_abort_reports_cancel_when_child_finishes_during_shutdown() {
    let (_store, parent_id, ops, release) = setup_gated_root_ops().await;
    let child_id = spawn_test_child(&ops, &parent_id, "finishes-on-shutdown").await;
    submit_child_bg(&ops, &parent_id, &child_id, "finish while aborting").await;
    release.wait_until_started().await;
    assert!(wait_for_active(&ops, &child_id).await);

    let abort = spawn_abort(&ops.scheduler, &parent_id);
    release.notify_one();
    assert!(
        abort.await.unwrap().unwrap(),
        "cascade must report cancellation when child was running at abort classification"
    );
    assert!(wait_for_idle(&ops, &child_id).await);
}

#[tokio::test]
async fn parent_abort_stops_sync_child_and_recycles() {
    let (store, parent_id, ops, release) = setup_gated_root_ops().await;
    let child_id = spawn_test_child(&ops, &parent_id, "sync-child").await;
    let sync_turn = spawn_submit_child(&ops, &parent_id, &child_id, "sync work", true);

    assert!(
        wait_for_active(&ops, &child_id).await,
        "sync child turn should be active in registry"
    );

    assert!(
        ops.scheduler.abort(&parent_id).await.unwrap(),
        "cancelling an idle parent must report its active descendant"
    );
    release.notify_one();

    let sync_result = sync_turn.await.expect("sync turn task panicked");
    assert!(
        sync_result.is_err(),
        "sync child turn should fail after parent cascade abort"
    );

    assert!(
        wait_for_idle(&ops, &child_id).await,
        "child registry entry must be cleared after cascade abort"
    );

    let parent_events = replay_all(store.as_ref(), &parent_id).await;
    assert!(
        has_settled_failed(&parent_events, &child_id),
        "cascade abort should mark sync child as failed on parent"
    );
    assert!(
        count_recycled(&parent_events, &child_id) > 0,
        "cascade abort should recycle unguarded sync child session"
    );
    assert!(
        read_model(store.as_ref(), &parent_id)
            .await
            .agent_sessions
            .is_empty(),
        "recycled child should be removed from parent agent_sessions projection"
    );
}

#[tokio::test]
async fn shutdown_drains_active_background_and_sync_child_terminals() {
    let (blocking_store, store, parent_id, ops, release) = setup_blocking_gated_root_ops().await;

    let background_id = spawn_test_child(&ops, &parent_id, "shutdown-background").await;
    let sync_id = spawn_test_child(&ops, &parent_id, "shutdown-sync").await;

    let background = submit_child_bg(&ops, &parent_id, &background_id, "background work").await;
    assert!(matches!(background, SubmitTurnResult::Backgrounded { .. }));

    let sync_request = spawn_submit_child(&ops, &parent_id, &sync_id, "sync work", true);
    assert!(wait_for_active(&ops, &background_id).await);
    assert!(wait_for_active(&ops, &sync_id).await);

    blocking_store
        .pause_next_sync_for(background_id.clone())
        .await;
    let shutdown_scheduler = Arc::clone(&ops.scheduler);
    let shutdown =
        tokio::spawn(async move { shutdown_scheduler.shutdown_background_tasks().await });
    tokio::time::timeout(
        Duration::from_secs(5),
        blocking_store.sync_pause.wait_started(),
    )
    .await
    .expect("shutdown should reach child terminal persistence");
    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    blocking_store.sync_pause.release();
    tokio::time::timeout(Duration::from_secs(6), shutdown)
        .await
        .expect("shutdown should retry and durably drain child terminals")
        .unwrap();
    release.notify_waiters();

    assert!(
        sync_request
            .await
            .expect("sync request task should not panic")
            .is_err(),
        "forced shutdown should resolve the sync waiter with a terminal error"
    );
    assert!(!ops.scheduler.has_active_turn(&background_id));
    assert!(!ops.scheduler.has_active_turn(&sync_id));
    let parent = read_model(store.as_ref(), &parent_id).await;
    assert_eq!(parent.agent_sessions.len(), 2);
    assert!(
        parent
            .agent_sessions
            .iter()
            .all(|link| link.status == AgentSessionStatus::Failed)
    );
}

#[tokio::test]
async fn fork_session_copies_referenced_blobs_independently_of_source() {
    use astrcode_core::{
        event::ToolCallOutcome,
        message_attachment::MessageAttachment,
        tool::{ToolResult, read_image::ReadToolInlinePayload},
        types::{ToolCallId, new_message_id},
    };

    let (store, ops) = setup_ops("unused");
    let source_id = create_root(ops.as_ref(), ".", None).await;

    let user_blob_bytes = b"\x89PNG\r\n\x1a\nfork-user-blob".to_vec();
    let user_blob_ref = store
        .write_session_blob(&source_id, user_blob_bytes.clone())
        .await
        .unwrap();
    let tool_blob_bytes = b"\x89PNG\r\n\x1a\nfork-tool-blob".to_vec();
    let tool_blob_ref = store
        .write_session_blob(&source_id, tool_blob_bytes.clone())
        .await
        .unwrap();
    let tool_image_content = ReadToolInlinePayload::image_blob("image/png", tool_blob_ref.clone())
        .to_content_string()
        .unwrap();

    let call_id = ToolCallId::from("call-fork-img");
    let turn_id = new_turn_id();
    store
        .append_events_and_sync(vec![
            DurableEvent::session(
                source_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "see image".into(),
                    attachments: vec![MessageAttachment::from_blob(
                        "source.png",
                        "image/png",
                        user_blob_ref.clone(),
                    )],
                    accepted_seq: None,
                },
            ),
            DurableEvent::turn(
                source_id.clone(),
                turn_id.clone(),
                DurableEventPayload::ToolCallRequested {
                    call_id: call_id.clone(),
                    provider_call_id: "prov-1".into(),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            DurableEvent::turn(
                source_id.clone(),
                turn_id,
                DurableEventPayload::ToolCallSettled {
                    call_id,
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success(tool_image_content),
                },
            ),
        ])
        .await
        .unwrap();

    let forked = ops
        .fork_session(fork_req(source_id.as_str(), None, None))
        .await
        .expect("fork session with externalized blobs");
    let fork_id = SessionId::new(&forked.session_id);

    // Deleting the source session must NOT break blob reads on the forked session.
    store.delete_session(&source_id).await.unwrap();
    assert!(matches!(
        store
            .read_session_blob(&source_id, &user_blob_ref.blob_id)
            .await,
        Err(StorageError::NotFound(_))
    ));
    assert_eq!(
        store
            .read_session_blob(&fork_id, &user_blob_ref.blob_id)
            .await
            .unwrap(),
        user_blob_bytes
    );
    assert_eq!(
        store
            .read_session_blob(&fork_id, &tool_blob_ref.blob_id)
            .await
            .unwrap(),
        tool_blob_bytes
    );
}

#[tokio::test]
async fn create_session_with_fork_context_inherits_parent_prompt_and_completed_prefix() {
    use astrcode_core::{
        event::{SystemPromptSource, ToolCallOutcome},
        tool::ToolResult,
        types::{ToolCallId, new_message_id},
    };

    let (store, ops) = setup_ops("unused");
    let parent_id = create_root(ops.as_ref(), ".", None).await;
    let parent_before = read_model(store.as_ref(), &parent_id).await;

    // Seed one completed exchange + one in-flight agent tool call (must be stripped in fork).
    let turn_1 = new_turn_id();
    let call_done = ToolCallId::from("call-read-1");
    let call_inflight = ToolCallId::from("call-agent-inflight");
    store
        .append_events_and_sync(vec![
            DurableEvent::session(
                parent_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "analyze module layout".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ),
            DurableEvent::turn(
                parent_id.clone(),
                turn_1.clone(),
                DurableEventPayload::ToolCallRequested {
                    call_id: call_done.clone(),
                    provider_call_id: "p-1".into(),
                    tool_name: "read".into(),
                    arguments: r#"{"path":"Cargo.toml"}"#.into(),
                },
            ),
            DurableEvent::turn(
                parent_id.clone(),
                turn_1.clone(),
                DurableEventPayload::ToolCallSettled {
                    call_id: call_done,
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success("[workspace]"),
                },
            ),
            DurableEvent::turn(
                parent_id.clone(),
                turn_1,
                DurableEventPayload::ToolCallRequested {
                    call_id: call_inflight,
                    provider_call_id: "p-2".into(),
                    tool_name: "agent".into(),
                    arguments: r#"{"description":"subtask"}"#.into(),
                },
            ),
        ])
        .await
        .unwrap();

    let child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "forked-explore".into(),
                source_extension: Some("astrcode-agent-tools".into()),
                ephemeral: true,
                fork_context: true,
                ..Default::default()
            },
        )
        .await
        .expect("spawn fork_context child");
    let child_id = SessionId::new(&child.session_id);
    let child_model = read_model(store.as_ref(), &child_id).await;

    assert_eq!(
        child_model.identity.parent.as_ref().map(|p| &p.session_id),
        Some(&parent_id)
    );
    assert_eq!(
        child_model.system_prompt.prompt,
        parent_before.system_prompt.prompt
    );
    assert_eq!(
        child_model.system_prompt.fingerprint,
        parent_before.system_prompt.fingerprint
    );
    assert_eq!(
        child_model.system_prompt.source,
        SystemPromptSource::Inherited
    );
    // Completed User + Assistant(read) + Tool(read) preserved; trailing in-flight ToolCall
    // stripped.
    assert_eq!(child_model.model_context.messages.len(), 3);
}

#[tokio::test]
async fn agent_tool_e2e_worktree_isolation_fork_context_and_output_schema() {
    use std::{collections::BTreeMap, path::Path};

    use astrcode_core::tool::{
        ToolCapabilities, ToolExecutionContext, ToolPlanningContext, access::ResourceLease,
    };
    use astrcode_extensions::testing::extension_runner_with_extensions;
    use serde_json::json;

    let text_round = |text: &str| {
        vec![
            LlmEvent::ContentDelta { delta: text.into() },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ]
    };

    // 1. Initialize a real temporary Git repository.
    let repo_dir = tempfile::tempdir().unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo_dir.path())
            .args(args)
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "smoke@astrcode.test"]);
    run_git(&["config", "user.name", "AstrCode Smoke"]);
    std::fs::write(repo_dir.path().join("README.md"), "hello worktree\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);

    // 2. Wire real ServerSessionOperations with ScriptedLlm: Round 1 (worktree clean child): plain
    //    text reply Round 2 (outputSchema attempt 1): invalid JSON -> triggers 1 repair turn Round
    //    3 (outputSchema repair turn): valid JSON matching schema Round 4 (forkContext child):
    //    plain text reply
    let llm: Arc<dyn LlmProvider> = Arc::new(ScriptedLlm::new(vec![
        text_round("clean worktree check done"),
        text_round("not valid json yet"),
        text_round(r#"{"status":"ok","count":3}"#),
        text_round("forked context check done"),
    ]));
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let server_ops = build_test_ops_with_llm(Arc::clone(&store), llm);
    let ops: Arc<dyn SessionOperations> = server_ops.clone();

    let agent_ext = astrcode_bundled_extensions::bundled_extensions(&BTreeMap::new())
        .into_iter()
        .find(|ext| ext.manifest().id() == "astrcode-agent-tools")
        .unwrap();
    let runner = extension_runner_with_extensions(Duration::from_secs(15), None, vec![agent_ext])
        .await
        .unwrap();
    runner.bind_session_ops(Arc::clone(&ops));

    let working_dir = repo_dir.path().to_string_lossy().into_owned();
    let parent_id = create_root(ops.as_ref(), &working_dir, None).await;

    store
        .append_events_and_sync(vec![DurableEvent::session(
            parent_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: astrcode_core::types::new_message_id(),
                text: "parent context marker".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        )])
        .await
        .unwrap();

    let call_agent = |args: serde_json::Value| {
        let runner = Arc::clone(&runner);
        let parent_id = parent_id.clone();
        let working_dir = working_dir.clone();
        async move {
            let tool = runner
                .tool_catalog_snapshot_typed(&working_dir)
                .await
                .tools
                .into_iter()
                .find(|tool| tool.definition().name == "agent")
                .unwrap();
            let call_id = Some(uuid::Uuid::new_v4().to_string());
            let planning =
                ToolPlanningContext::new(parent_id.clone(), &working_dir, call_id.clone());
            let plan = tool.plan(&args, &planning).await.unwrap();
            let exec = ToolExecutionContext::new(
                parent_id,
                working_dir,
                call_id,
                None,
                ToolCapabilities::default(),
            )
            .with_resource_lease(ResourceLease::from_plan(&plan));
            tool.execute(args, &exec).await.unwrap().into_parts().0
        }
    };

    // (a) isolation="worktree" with clean child -> auto-removes worktree.
    let wt_result = call_agent(json!({
        "description": "clean worktree check",
        "prompt": "inspect repo cleanly",
        "subagentType": "explore",
        "isolation": "worktree"
    }))
    .await;
    assert!(!wt_result.is_error, "{wt_result:?}");
    assert_eq!(wt_result.metadata["worktree_removed_clean"], true);
    let wt_path = wt_result.metadata["worktree_path"].as_str().unwrap();
    assert!(
        !Path::new(wt_path).exists(),
        "clean worktree should be auto-removed: {wt_path}"
    );

    // (b) outputSchema with invalid first reply -> automatic 1-turn repair succeeds.
    let schema_result = call_agent(json!({
        "description": "structured report",
        "prompt": "return structured status",
        "subagentType": "explore",
        "outputSchema": r#"{"type":"object","required":["status","count"],"properties":{"status":{"type":"string"},"count":{"type":"integer"}},"additionalProperties":false}"#
    }))
    .await;
    assert!(!schema_result.is_error, "{schema_result:?}");
    assert_eq!(schema_result.metadata["structured_output"]["status"], "ok");
    assert_eq!(schema_result.metadata["structured_output"]["count"], 3);

    // (c) forkContext=true inherits parent transcript & completes cleanly.
    let fork_result = call_agent(json!({
        "description": "forked check",
        "prompt": "follow up on parent context",
        "subagentType": "explore",
        "forkContext": true
    }))
    .await;
    assert!(!fork_result.is_error, "{fork_result:?}");
    assert_eq!(fork_result.metadata["fork_context"], true);
    assert!(fork_result.content.contains("forked context check done"));

    assert!(runner.shutdown().await.is_empty());
}
