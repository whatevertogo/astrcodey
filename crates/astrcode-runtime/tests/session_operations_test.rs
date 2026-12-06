//! 集成测试：ServerSessionOperations 的 submit_turn 同步/异步路径。

use std::{
    collections::HashMap,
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
    event::{DurableEvent, DurableEventPayload, StoredEvent, SystemPromptSource},
    llm::{
        LlmError, LlmEvent, LlmProvider, ModelLimits, ModelProviderResolver, testing::ScriptedLlm,
    },
    tool::{
        CreateRootSessionRequest, CreateSessionRequest, ForkSessionRequest, SessionAccess,
        SessionAccessPair, SessionApiError, SessionDeliveryOutcome, SessionLifecycleState,
        SessionOperations, SessionToolSelection, SubmitTurnRequest, SubmitTurnResult,
    },
    types::{Cursor, SessionId, new_session_id, new_turn_id},
};
use astrcode_extensions::runner::ExtensionRunner;
use astrcode_runtime::test_support::{
    ServerSessionOperations, SessionManager, TurnScheduler, child_sessions_for_test,
    completed_completion_guard_count_for_test, finish_and_watch_next_for_test,
    pause_next_completion_guard_claim_for_test, pause_next_completion_guard_registration_for_test,
    pause_next_sync_completion_settled_for_test, registered_completion_guard_count_for_test,
    session_started_event_for_test, start_with_completion_and_hold_operation_for_test,
    start_with_completion_for_test,
};
use astrcode_session_projection::{AgentSessionStatus, SessionReadModel, SessionSummary, replay};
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

struct BlockingChildCreateStore {
    inner: InMemoryEventStore,
    block_next_child: AtomicBool,
    block_next_delete: AtomicBool,
    block_next_recycle: AtomicBool,
    block_next_restore: AtomicBool,
    fail_next_delete: AtomicBool,
    fail_next_deleted_event: AtomicBool,
    fail_next_recycled_event: AtomicBool,
    child_create_started: Semaphore,
    release_child_create: Semaphore,
    delete_started: Semaphore,
    release_delete: Semaphore,
    recycle_started: Semaphore,
    release_recycle: Semaphore,
    restore_started: Semaphore,
    release_restore: Semaphore,
    restore_finished: Semaphore,
    recycled: AsyncMutex<HashMap<SessionId, Vec<StoredEvent>>>,
    fail_sync_session: AsyncMutex<Option<SessionId>>,
}

impl BlockingChildCreateStore {
    fn new() -> Self {
        Self {
            inner: InMemoryEventStore::new(),
            block_next_child: AtomicBool::new(false),
            block_next_delete: AtomicBool::new(false),
            block_next_recycle: AtomicBool::new(false),
            block_next_restore: AtomicBool::new(false),
            fail_next_delete: AtomicBool::new(false),
            fail_next_deleted_event: AtomicBool::new(false),
            fail_next_recycled_event: AtomicBool::new(false),
            child_create_started: Semaphore::new(0),
            release_child_create: Semaphore::new(0),
            delete_started: Semaphore::new(0),
            release_delete: Semaphore::new(0),
            recycle_started: Semaphore::new(0),
            release_recycle: Semaphore::new(0),
            restore_started: Semaphore::new(0),
            release_restore: Semaphore::new(0),
            restore_finished: Semaphore::new(0),
            recycled: AsyncMutex::new(HashMap::new()),
            fail_sync_session: AsyncMutex::new(None),
        }
    }

    fn block_next_child_create(&self) {
        self.block_next_child.store(true, Ordering::Release);
    }

    async fn wait_for_child_create(&self) {
        self.child_create_started.acquire().await.unwrap().forget();
    }

    fn release_child_create(&self) {
        self.release_child_create.add_permits(1);
    }

    fn fail_next_recycled_event(&self) {
        self.fail_next_recycled_event.store(true, Ordering::Release);
    }

    fn fail_next_delete(&self) {
        self.fail_next_delete.store(true, Ordering::Release);
    }

    fn block_next_delete(&self) {
        self.block_next_delete.store(true, Ordering::Release);
    }

    async fn wait_for_delete(&self) {
        self.delete_started.acquire().await.unwrap().forget();
    }

    fn release_delete(&self) {
        self.release_delete.add_permits(1);
    }

    fn block_next_recycle(&self) {
        self.block_next_recycle.store(true, Ordering::Release);
    }

    async fn wait_for_recycle(&self) {
        self.recycle_started.acquire().await.unwrap().forget();
    }

    fn release_recycle(&self) {
        self.release_recycle.add_permits(1);
    }

    fn block_next_restore(&self) {
        self.block_next_restore.store(true, Ordering::Release);
    }

    async fn wait_for_restore(&self) {
        self.restore_started.acquire().await.unwrap().forget();
    }

    fn release_restore(&self) {
        self.release_restore.add_permits(1);
    }

    async fn wait_for_restore_finished(&self) {
        self.restore_finished.acquire().await.unwrap().forget();
    }

    fn fail_next_deleted_event(&self) {
        self.fail_next_deleted_event.store(true, Ordering::Release);
    }

    async fn fail_next_sync_for(&self, session_id: SessionId) {
        *self.fail_sync_session.lock().await = Some(session_id);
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

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.replay_from(session_id, cursor).await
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
        if is_child && self.block_next_child.swap(false, Ordering::AcqRel) {
            self.child_create_started.add_permits(1);
            self.release_child_create.acquire().await.unwrap().forget();
        }
        self.inner.create_session(event).await
    }

    async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        if matches!(
                    &event.payload,
                    DurableEventPayload::AgentSessionSettled {
        outcome: astrcode_core::event::AgentSessionOutcome::Failed { error }, .. } if error == "deleted"
                )
            && self.fail_next_deleted_event.swap(false, Ordering::AcqRel)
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
        self.inner.append_event(event).await
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        for event in &events {
            if matches!(
                            &event.payload,
                            DurableEventPayload::AgentSessionSettled {
            outcome: astrcode_core::event::AgentSessionOutcome::Failed { error }, .. } if error == "deleted"
                        )
                && self.fail_next_deleted_event.swap(false, Ordering::AcqRel)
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
    async fn event_consumer_state(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .event_consumer_state(session_id, consumer_id)
            .await
    }

    async fn checkpoint_event_consumer(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
    ) -> Result<astrcode_storage::EventConsumerCheckpointOutcome, StorageError> {
        self.inner
            .checkpoint_event_consumer(session_id, consumer_id, expected_revision, seq)
            .await
    }

    async fn set_event_consumer_paused(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        paused: bool,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .set_event_consumer_paused(session_id, consumer_id, paused)
            .await
    }

    async fn reset_event_consumer_checkpoint(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        reset: astrcode_storage::EventConsumerCheckpointReset,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .reset_event_consumer_checkpoint(session_id, consumer_id, reset)
            .await
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        if self.block_next_delete.swap(false, Ordering::AcqRel) {
            self.delete_started.add_permits(1);
            self.release_delete.acquire().await.unwrap().forget();
        }
        if self.fail_next_delete.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Unsupported(
                "injected session delete failure".into(),
            ));
        }
        self.inner.delete_session(session_id).await
    }

    async fn recycle_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        if self.block_next_recycle.swap(false, Ordering::AcqRel) {
            self.recycle_started.add_permits(1);
            self.release_recycle.acquire().await.unwrap().forget();
        }
        let events = self.inner.replay_events(session_id).await?;
        self.inner.delete_session(session_id).await?;
        self.recycled
            .lock()
            .await
            .insert(session_id.clone(), events);
        Ok(())
    }

    async fn restore_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        let was_blocked = self.block_next_restore.swap(false, Ordering::AcqRel);
        if was_blocked {
            self.restore_started.add_permits(1);
            self.release_restore.acquire().await.unwrap().forget();
        }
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
        if was_blocked {
            self.restore_finished.add_permits(1);
        }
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
        permissions: Default::default(),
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
    let child_sessions = child_sessions_for_test(&scheduler);
    Arc::new(ServerSessionOperations {
        session_manager,
        scheduler,
        child_sessions,
    })
}

fn build_test_ops(
    store: Arc<dyn SessionStore>,
    llm_text: &'static str,
) -> Arc<ServerSessionOperations> {
    build_test_ops_with_llm(store, Arc::new(static_text_llm(llm_text)))
}

#[tokio::test]
async fn create_root_session_persists_source_extension_attribution() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");

    let created = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create attributed root session");
    let model = store
        .session_read_model(&SessionId::new(created.session_id))
        .await
        .expect("read created root session");

    assert!(model.identity.parent.is_none());
    assert_eq!(
        model.identity.source_extension.as_deref(),
        Some("channel-a")
    );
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
    let model = store
        .session_read_model(&SessionId::new(created.session_id.clone()))
        .await
        .expect("read customized root session");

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
    let updated = store
        .session_read_model(&SessionId::new(created.session_id))
        .await
        .expect("read reverted root session");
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
    let inherited_model = store
        .session_read_model(&SessionId::new(inherited.session_id))
        .await
        .expect("read inherit root session");
    assert_eq!(inherited_model.identity.model_id, "mock");
    assert_eq!(inherited_model.identity.model_override, None);
    assert_eq!(inherited_model.system_prompt.extra, None);
}

#[tokio::test]
async fn create_root_session_rejects_unknown_model_preference() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");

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
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");
    let source = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create source root");

    let forked = ops
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: None,
            source_extension: Some("channel-b".into()),
        })
        .await
        .expect("fork owned root");
    assert_ne!(forked.session_id, source.session_id);

    let source_model = store
        .session_read_model(&SessionId::new(source.session_id))
        .await
        .expect("read source");
    let fork_model = store
        .session_read_model(&SessionId::new(forked.session_id))
        .await
        .expect("read fork");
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
        fork_model.system_prompt.text,
        source_model.system_prompt.text
    );
    assert_eq!(
        fork_model.system_prompt.fingerprint,
        source_model.system_prompt.fingerprint
    );
    assert_eq!(fork_model.system_prompt.source, SystemPromptSource::Native);
}

#[tokio::test]
async fn fork_session_truncates_at_cursor_and_rejects_bad_input() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "truncated reply");
    let source = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create source root");
    ops.submit_turn(SubmitTurnRequest::for_session(
        source.session_id.as_str(),
        "hello",
    ))
    .await
    .expect("submit source turn");
    store
        .append_events(vec![DurableEvent::session(
            SessionId::new(source.session_id.clone()),
            DurableEventPayload::TokenUsageRecorded {
                usage: astrcode_core::llm::LlmTokenUsage {
                    input_tokens: Some(180_000),
                    output_tokens: Some(100),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        )])
        .await
        .expect("record source usage");
    let source_model = store
        .session_read_model(&SessionId::new(source.session_id.clone()))
        .await
        .expect("read source after turn");
    assert!(
        !source_model.model_context.messages.is_empty(),
        "source must carry messages before the truncation assertions"
    );

    let head = ops
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: None,
            source_extension: Some("channel-a".into()),
        })
        .await
        .expect("fork at head");
    let head_model = store
        .session_read_model(&SessionId::new(head.session_id))
        .await
        .expect("read head fork");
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

    let fork_events = store
        .replay_events(&head_model.identity.session_id)
        .await
        .unwrap();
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
        .append_events(vec![DurableEvent::session(
            SessionId::new(source.session_id.clone()),
            DurableEventPayload::TokenUsageRecorded {
                usage: astrcode_core::llm::LlmTokenUsage {
                    input_tokens: Some(190_000),
                    output_tokens: Some(100),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        )])
        .await
        .unwrap();
    let current_model = store
        .session_read_model(&SessionId::new(source.session_id.clone()))
        .await
        .unwrap();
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
    let historical = ops
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: Some(source_model.cursor()),
            source_extension: None,
        })
        .await
        .unwrap();
    let historical_model = store
        .session_read_model(&SessionId::new(historical.session_id))
        .await
        .unwrap();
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
    let continued = store
        .session_read_model(&head_model.identity.session_id)
        .await
        .unwrap();
    assert!(matches!(
        continued.model_context.compactions.as_slice(),
        [compact] if compact.strategy == astrcode_core::compaction::CompactStrategy::Auto
    ));

    // cursor 指到首个事件之前:transcript 为空但会话仍合法创建。
    let truncated = ops
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: Some("0".into()),
            source_extension: Some("channel-a".into()),
        })
        .await
        .expect("fork at cursor 0");
    let truncated_model = store
        .session_read_model(&SessionId::new(truncated.session_id))
        .await
        .expect("read truncated fork");
    assert!(truncated_model.model_context.messages.is_empty());
    assert!(truncated_model.model_context.usage.is_none());
    assert_eq!(
        truncated_model.system_prompt.source,
        SystemPromptSource::Native
    );

    let bad_cursor = ops
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: Some("not-a-seq".into()),
            source_extension: None,
        })
        .await
        .expect_err("non-decimal cursor must be rejected");
    assert!(matches!(bad_cursor, SessionApiError::InvalidInput(_)));

    let missing = ops
        .fork_session(ForkSessionRequest {
            source_session_id: "does-not-exist".into(),
            at_cursor: None,
            source_extension: None,
        })
        .await
        .expect_err("missing source must be rejected");
    assert!(matches!(missing, SessionApiError::NotFound(_)));
}

/// 开放点固化:`dispose_root` 依赖自指访问对(caller == target)能通过
/// `verify_access` 的 recycle 校验,server 侧无需额外放宽。
#[tokio::test]
async fn recycle_session_accepts_self_referential_access_on_a_root_session() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");
    let created = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: Some("channel-a".into()),
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create root session");

    let access = SessionAccessPair::same(created.session_id.clone());
    ops.recycle_session(access.as_access())
        .await
        .expect("self-referential recycle must pass access verification");

    let session_id = SessionId::new(created.session_id);
    assert!(
        store.session_read_model(&session_id).await.is_err(),
        "recycled session leaves the active projection"
    );
}

#[tokio::test]
async fn restore_authorizes_against_recycled_ancestor_chain_before_mutation() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let root_id = new_session_id();
    store
        .create_session(session_started_event_for_test(root_id.clone(), ".", "mock"))
        .await
        .unwrap();
    let ops = build_test_ops(Arc::clone(&store), "unused");

    let child = ops
        .create_session(
            root_id.as_str(),
            CreateSessionRequest {
                name: "recycled-parent".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id);
    let grandchild = ops
        .create_session(
            child_id.as_str(),
            CreateSessionRequest {
                name: "recycled-target".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let grandchild_id = SessionId::from(grandchild.session_id);
    let sibling = ops
        .create_session(
            root_id.as_str(),
            CreateSessionRequest {
                name: "unauthorized-sibling".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let sibling_id = SessionId::from(sibling.session_id);

    ops.recycle_session(SessionAccess::new(root_id.as_str(), child_id.as_str()))
        .await
        .unwrap();
    assert!(store.session_read_model(&child_id).await.is_err());
    assert!(store.session_read_model(&grandchild_id).await.is_err());

    let denied = ops
        .restore_session(SessionAccess::new(
            sibling_id.as_str(),
            grandchild_id.as_str(),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(
            denied,
            astrcode_core::tool::SessionApiError::PermissionDenied(_)
        ),
        "a sibling must not restore a recycled target: {denied}"
    );
    assert!(
        store.session_read_model(&grandchild_id).await.is_err(),
        "authorization must complete before storage is restored"
    );

    blocking_store.block_next_restore();
    let restore_ops = Arc::clone(&ops);
    let restore_root_id = root_id.clone();
    let restore_grandchild_id = grandchild_id.clone();
    let restore_request = tokio::spawn(async move {
        restore_ops
            .restore_session(SessionAccess::new(
                restore_root_id.as_str(),
                restore_grandchild_id.as_str(),
            ))
            .await
    });
    blocking_store.wait_for_restore().await;
    restore_request.abort();
    assert!(restore_request.await.unwrap_err().is_cancelled());
    blocking_store.release_restore();
    tokio::time::timeout(
        Duration::from_secs(5),
        blocking_store.wait_for_restore_finished(),
    )
    .await
    .unwrap();
    let restored_grandchild = store.session_read_model(&grandchild_id).await.unwrap();
    assert_eq!(
        restored_grandchild
            .identity
            .parent
            .as_ref()
            .map(|parent| &parent.session_id),
        Some(&child_id),
        "restore must preserve the durable parent identity"
    );

    ops.restore_session(SessionAccess::new(root_id.as_str(), child_id.as_str()))
        .await
        .unwrap();
    ops.query_session(SessionAccess::new(root_id.as_str(), grandchild_id.as_str()))
        .await
        .unwrap();
}

#[tokio::test]
async fn reactivate_restores_runtime_parent_relation_and_is_idempotent() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let root_id = new_session_id();
    store
        .create_session(session_started_event_for_test(root_id.clone(), ".", "mock"))
        .await
        .unwrap();
    let ops = build_test_ops(Arc::clone(&store), "unused");
    let child = ops
        .create_session(
            root_id.as_str(),
            CreateSessionRequest {
                name: "reactivated-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id);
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
        store
            .session_read_model(&root_id)
            .await
            .unwrap()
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
        store
            .session_read_model(&root_id)
            .await
            .unwrap()
            .agent_sessions
            .iter()
            .any(|link| link.child_session_id == child_id),
        "reactivation must restore the parent projection link"
    );

    let repeated = ops.reactivate_session(access()).await.unwrap();
    assert!(!repeated.reactivated, "repeat activation should be a no-op");
    assert_eq!(
        store
            .session_read_model(&root_id)
            .await
            .unwrap()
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
        store
            .session_read_model(&root_id)
            .await
            .unwrap()
            .agent_sessions
            .is_empty(),
        "reactivation rollback must remove the partially restored parent link"
    );
}

#[tokio::test]
async fn same_session_submit_uses_scheduler_without_child_relations() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let ops = build_test_ops(Arc::clone(&store), "same-session output");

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
        matches!(
            unsupported,
            astrcode_core::tool::SessionApiError::Unsupported(_)
        ),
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
            SubmitTurnResult::Completed { ref content }
                if content == "same-session output"
        ),
        "same-session sync should return the turn output"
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

    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ops.scheduler.registry().has_active(&session_id),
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
        store
            .session_read_model(&session_id)
            .await
            .unwrap()
            .agent_sessions
            .is_empty(),
        "same-session turns must not create child relation events"
    );
}

#[tokio::test]
async fn cancelled_sync_request_keeps_independent_completion_owner() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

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
    assert!(ops.scheduler.registry().has_active(&parent_id));
    root_request.abort();
    assert!(root_request.await.unwrap_err().is_cancelled());
    release.notify_one();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&parent_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ops.scheduler.registry().has_active(&parent_id),
        "cancelling a same-session request must not cancel its completion owner"
    );
    assert!(
        store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .is_empty()
    );

    let child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "cancelled-request-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id);
    let child_ops = Arc::clone(&ops);
    let child_parent = parent_id.clone();
    let child_target = child_id.clone();
    let mut child_request = tokio::spawn(async move {
        child_ops
            .submit_turn(SubmitTurnRequest::for_child(
                child_parent.as_str(),
                child_target.as_str(),
                "cancel child request",
            ))
            .await
    });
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
    assert!(ops.scheduler.registry().has_active(&child_id));
    child_request.abort();
    assert!(child_request.await.unwrap_err().is_cancelled());
    release.notify_one();
    for _ in 0..100 {
        let settled = !ops.scheduler.registry().has_active(&child_id);
        let completed = store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .iter()
            .any(|link| {
                link.child_session_id == child_id && link.status == AgentSessionStatus::Completed
            });
        if settled && completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ops.scheduler.registry().has_active(&child_id),
        "cancelling a child request must not cancel its completion owner"
    );
    assert!(
        store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .iter()
            .any(|link| {
                link.child_session_id == child_id && link.status == AgentSessionStatus::Completed
            }),
        "the independent child owner must persist the parent terminal"
    );
}

#[tokio::test]
async fn cancelled_child_create_keeps_parent_gate_until_creation_settles() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let ops = build_test_ops(store, "unused");

    blocking_store.block_next_child_create();
    let caller_ops = Arc::clone(&ops);
    let caller_parent_id = parent_id.clone();
    let child_caller = tokio::spawn(async move {
        caller_ops
            .create_session(
                caller_parent_id.as_str(),
                CreateSessionRequest {
                    name: "cancelled-caller-child".into(),
                    source_extension: Some("test".into()),
                    ..Default::default()
                },
            )
            .await
    });
    blocking_store.wait_for_child_create().await;
    child_caller.abort();
    assert!(matches!(
        child_caller.await,
        Err(error) if error.is_cancelled()
    ));

    let delete_scheduler = Arc::clone(&ops.scheduler);
    let delete_parent_id = parent_id.clone();
    let delete_parent =
        tokio::spawn(async move { delete_scheduler.delete_session(&delete_parent_id).await });
    tokio::task::yield_now().await;
    assert!(
        !delete_parent.is_finished(),
        "the detached child owner must retain the parent operation gate"
    );

    blocking_store.release_child_create();
    delete_parent.await.unwrap().unwrap();
    assert!(
        blocking_store.session_read_model(&parent_id).await.is_err(),
        "parent deletion must finish after the child creation transaction settles"
    );
}

#[tokio::test]
async fn session_tree_close_serializes_child_creation_and_parent_links() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let ops = build_test_ops(store, "unused");

    let recycled_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "recycled-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let recycled_child_id = SessionId::from(recycled_child.session_id);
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
        blocking_store
            .session_read_model(&recycled_child_id)
            .await
            .is_ok(),
        "failed relation append should restore the recycled child for retry"
    );
    assert!(
        blocking_store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .iter()
            .any(|link| link.child_session_id == recycled_child_id),
        "rollback should preserve the parent relation"
    );

    ops.recycle_session(SessionAccess::new(
        parent_id.as_str(),
        recycled_child_id.as_str(),
    ))
    .await
    .unwrap();
    let parent_after_child_recycle = blocking_store.session_read_model(&parent_id).await.unwrap();
    assert!(
        parent_after_child_recycle
            .agent_sessions
            .iter()
            .all(|link| link.child_session_id != recycled_child_id),
        "recycle should remove the child link from its real parent"
    );
    assert_eq!(
        blocking_store
            .replay_events(&parent_id)
            .await
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(
                    &event.payload,
                    DurableEventPayload::AgentSessionRecycled {
                        child_session_id,
                    } if child_session_id == &recycled_child_id
                )
            })
            .count(),
        1,
        "tree close should write the recycled relation exactly once"
    );

    let deleted_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "deleted-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let deleted_child_id = SessionId::from(deleted_child.session_id);
    ops.scheduler
        .delete_session(&deleted_child_id)
        .await
        .unwrap();
    let parent_after_child_delete = blocking_store.session_read_model(&parent_id).await.unwrap();
    let deleted_link = parent_after_child_delete
        .agent_sessions
        .iter()
        .find(|link| link.child_session_id == deleted_child_id)
        .expect("deleted child should retain an auditable terminal link");
    assert_eq!(deleted_link.status, AgentSessionStatus::Failed);
    assert_eq!(deleted_link.error.as_deref(), Some("deleted"));

    let partially_deleted_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "partially-deleted-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let partially_deleted_child_id = SessionId::from(partially_deleted_child.session_id);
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
        blocking_store
            .session_read_model(&partially_deleted_child_id)
            .await
            .is_err(),
        "the partial failure must not imply that deleted child storage was restored"
    );
    let parent_after_partial_delete = blocking_store.session_read_model(&parent_id).await.unwrap();
    let partial_link = parent_after_partial_delete
        .agent_sessions
        .iter()
        .find(|link| link.child_session_id == partially_deleted_child_id)
        .expect("failed relation write should leave the existing parent link intact");
    assert_eq!(partial_link.status, AgentSessionStatus::Running);

    let cancelled_delete_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "cancelled-delete-owner".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let cancelled_delete_id = SessionId::from(cancelled_delete_child.session_id);
    blocking_store.block_next_delete();
    let delete_scheduler = Arc::clone(&ops.scheduler);
    let delete_id = cancelled_delete_id.clone();
    let delete_request =
        tokio::spawn(async move { delete_scheduler.delete_session(&delete_id).await });
    blocking_store.wait_for_delete().await;
    delete_request.abort();
    assert!(delete_request.await.unwrap_err().is_cancelled());
    blocking_store.release_delete();
    for _ in 0..100 {
        if blocking_store
            .session_read_model(&cancelled_delete_id)
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        blocking_store
            .session_read_model(&cancelled_delete_id)
            .await
            .is_err(),
        "the admitted delete owner must survive request cancellation"
    );

    let cancelled_recycle_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "cancelled-recycle-owner".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let cancelled_recycle_id = SessionId::from(cancelled_recycle_child.session_id);
    blocking_store.block_next_recycle();
    let recycle_scheduler = Arc::clone(&ops.scheduler);
    let recycle_id = cancelled_recycle_id.clone();
    let recycle_request =
        tokio::spawn(async move { recycle_scheduler.recycle_session(&recycle_id).await });
    blocking_store.wait_for_recycle().await;
    recycle_request.abort();
    assert!(recycle_request.await.unwrap_err().is_cancelled());
    blocking_store.release_recycle();
    for _ in 0..100 {
        if blocking_store
            .session_read_model(&cancelled_recycle_id)
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        blocking_store
            .session_read_model(&cancelled_recycle_id)
            .await
            .is_err(),
        "the admitted recycle owner must survive request cancellation"
    );

    let guarded_start_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "guarded-start-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let guarded_start_child_id = SessionId::from(guarded_start_child.session_id);
    let held_scheduler = Arc::clone(&ops.scheduler);
    let held_child_id = guarded_start_child_id.clone();
    let (start_held_tx, start_held_rx) = oneshot::channel();
    let (release_start_tx, release_start_rx) = oneshot::channel();
    let held_start = tokio::spawn(async move {
        start_with_completion_and_hold_operation_for_test(
            held_scheduler.as_ref(),
            held_child_id,
            "guard registration window".into(),
            start_held_tx,
            release_start_rx,
        )
        .await
    });
    start_held_rx.await.unwrap();

    let close_during_start_scheduler = Arc::clone(&ops.scheduler);
    let close_during_start_id = guarded_start_child_id.clone();
    let close_during_start = tokio::spawn(async move {
        close_during_start_scheduler
            .delete_session(&close_during_start_id)
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !close_during_start.is_finished(),
        "tree close must wait until background start registers its completion owner"
    );
    let _ = release_start_tx.send(());
    let held_execution = held_start.await.unwrap().unwrap();
    close_during_start.await.unwrap().unwrap();
    drop(held_execution);

    blocking_store.block_next_child_create();
    let first_ops = Arc::clone(&ops);
    let first_parent_id = parent_id.clone();
    let first_child = tokio::spawn(async move {
        first_ops
            .create_session(
                first_parent_id.as_str(),
                CreateSessionRequest {
                    name: "inflight-child".into(),
                    source_extension: Some("test".into()),
                    ..Default::default()
                },
            )
            .await
    });
    blocking_store.wait_for_child_create().await;

    let delete_scheduler = Arc::clone(&ops.scheduler);
    let delete_parent_id = parent_id.clone();
    let (delete_started_tx, delete_started_rx) = oneshot::channel();
    let delete_parent = tokio::spawn(async move {
        let _ = delete_started_tx.send(());
        delete_scheduler.delete_session(&delete_parent_id).await
    });
    delete_started_rx.await.unwrap();
    tokio::task::yield_now().await;

    let late_ops = Arc::clone(&ops);
    let late_parent_id = parent_id.clone();
    let late_child = tokio::spawn(async move {
        late_ops
            .create_session(
                late_parent_id.as_str(),
                CreateSessionRequest {
                    name: "late-child".into(),
                    source_extension: Some("test".into()),
                    ..Default::default()
                },
            )
            .await
    });

    blocking_store.fail_next_delete();
    blocking_store.release_child_create();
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
        blocking_store.session_read_model(&parent_id).await.is_ok(),
        "a descendant delete failure must leave its ancestors retryable"
    );
    assert!(
        blocking_store
            .session_read_model(&first_child_id)
            .await
            .is_ok(),
        "the failed descendant must remain available for retry"
    );

    ops.scheduler.delete_session(&parent_id).await.unwrap();
    assert!(
        blocking_store.session_read_model(&parent_id).await.is_err(),
        "retry should remove the parent"
    );
    assert!(
        blocking_store
            .session_read_model(&first_child_id)
            .await
            .is_err(),
        "retry should remove the child persisted before the gate closed"
    );
}

#[tokio::test]
async fn recycle_repairs_stale_durable_turn_without_registry_ownership() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let stale_turn_id = new_turn_id();
    store
        .append_event(DurableEvent::new(
            session_id.clone(),
            Some(stale_turn_id),
            DurableEventPayload::TurnStarted,
        ))
        .await
        .unwrap();
    let ops = build_test_ops(Arc::clone(&store), "unused");

    ops.scheduler.recycle_session(&session_id).await.unwrap();
    blocking_store.restore_session(&session_id).await.unwrap();

    let restored = store.session_read_model(&session_id).await.unwrap();
    assert_eq!(restored.execution.phase, astrcode_core::event::Phase::Idle);
    assert!(
        store
            .replay_events(&session_id)
            .await
            .unwrap()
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
async fn completion_guard_registration_and_claim_serialize_tree_close() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let ops = build_test_ops(Arc::clone(&store), "completed before close");

    let registration_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "registration-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let registration_child_id = SessionId::from(registration_child.session_id);
    let (registration_reached, release_registration) =
        pause_next_completion_guard_registration_for_test(&ops.child_sessions);
    let registration_ops = Arc::clone(&ops);
    let registration_parent = parent_id.clone();
    let registration_target = registration_child_id.clone();
    let registration_submit = tokio::spawn(async move {
        registration_ops
            .submit_turn(
                SubmitTurnRequest::for_child(
                    registration_parent.as_str(),
                    registration_target.as_str(),
                    "finish immediately",
                )
                .wait_for_result(false),
            )
            .await
    });
    registration_reached.await.unwrap();

    let registration_delete_scheduler = Arc::clone(&ops.scheduler);
    let registration_delete_target = registration_child_id.clone();
    let registration_delete = tokio::spawn(async move {
        registration_delete_scheduler
            .delete_session(&registration_delete_target)
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !registration_delete.is_finished(),
        "tree close must wait while a registered guard is starting its watcher"
    );
    let _ = release_registration.send(());
    registration_submit.await.unwrap().unwrap();
    registration_delete.await.unwrap().unwrap();

    let claim_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "claim-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let claim_child_id = SessionId::from(claim_child.session_id);
    let (claim_reached, release_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let claim_ops = Arc::clone(&ops);
    let claim_parent = parent_id.clone();
    let claim_target = claim_child_id.clone();
    let claim_submit = tokio::spawn(async move {
        claim_ops
            .submit_turn(
                SubmitTurnRequest::for_child(
                    claim_parent.as_str(),
                    claim_target.as_str(),
                    "finish immediately",
                )
                .wait_for_result(false),
            )
            .await
    });
    claim_reached.await.unwrap();

    let claim_delete_scheduler = Arc::clone(&ops.scheduler);
    let claim_delete_target = claim_child_id.clone();
    let claim_delete = tokio::spawn(async move {
        claim_delete_scheduler
            .delete_session(&claim_delete_target)
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !claim_delete.is_finished(),
        "tree close must wait while completion drain owns the child operation"
    );
    let _ = release_claim.send(());
    claim_submit.await.unwrap().unwrap();
    claim_delete.await.unwrap().unwrap();

    let abort_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "abort-race-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let abort_child_id = SessionId::from(abort_child.session_id);
    let (abort_claim_reached, release_abort_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let abort_submit_ops = Arc::clone(&ops);
    let abort_submit_parent = parent_id.clone();
    let abort_submit_target = abort_child_id.clone();
    let abort_submit = tokio::spawn(async move {
        abort_submit_ops
            .submit_turn(
                SubmitTurnRequest::for_child(
                    abort_submit_parent.as_str(),
                    abort_submit_target.as_str(),
                    "finish before parent abort",
                )
                .wait_for_result(false),
            )
            .await
    });
    abort_claim_reached.await.unwrap();
    let abort_scheduler = Arc::clone(&ops.scheduler);
    let abort_parent = parent_id.clone();
    let parent_abort = tokio::spawn(async move { abort_scheduler.abort(&abort_parent).await });
    tokio::task::yield_now().await;
    assert!(
        !parent_abort.is_finished(),
        "parent abort must wait for the drain that owns the child operation"
    );
    let _ = release_abort_claim.send(());
    abort_submit.await.unwrap().unwrap();
    parent_abort.await.unwrap().unwrap();

    let sync_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "sync-race-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let sync_child_id = SessionId::from(sync_child.session_id);
    let (sync_settled, release_sync) =
        pause_next_sync_completion_settled_for_test(&ops.child_sessions);
    let sync_ops = Arc::clone(&ops);
    let sync_parent = parent_id.clone();
    let sync_target = sync_child_id.clone();
    let sync_submit = tokio::spawn(async move {
        sync_ops
            .submit_turn(SubmitTurnRequest::for_child(
                sync_parent.as_str(),
                sync_target.as_str(),
                "finish synchronously",
            ))
            .await
    });
    sync_settled.await.unwrap();
    let sync_delete_scheduler = Arc::clone(&ops.scheduler);
    let sync_delete_target = sync_child_id.clone();
    let sync_delete = tokio::spawn(async move {
        sync_delete_scheduler
            .delete_session(&sync_delete_target)
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !sync_delete.is_finished(),
        "sync completion must hold the child operation through its parent terminal"
    );
    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    let _ = release_sync.send(());
    let sync_error = sync_submit.await.unwrap().unwrap_err();
    assert!(
        sync_error
            .to_string()
            .contains("injected durable sync failure"),
        "sync completion should surface the required parent fsync failure: {sync_error}"
    );
    sync_delete.await.unwrap().unwrap();

    let parent_events = store.replay_events(&parent_id).await.unwrap();
    for child_id in [
        &registration_child_id,
        &claim_child_id,
        &abort_child_id,
        &sync_child_id,
    ] {
        let terminal_count = parent_events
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
            .count();
        assert_eq!(
            terminal_count, 1,
            "guard ownership must write exactly one parent terminal for {child_id}"
        );
    }
    for child_id in [&abort_child_id, &sync_child_id] {
        assert!(
            parent_events.iter().any(|event| {
                matches!(
                                                    &event.payload,
                                                    DurableEventPayload::AgentSessionSettled {
                child_session_id,
                outcome: astrcode_core::event::AgentSessionOutcome::Completed { .. },
                ..
                } if child_session_id == child_id
                                                )
            }),
            "the winning completion owner should keep {child_id} completed"
        );
    }
}

#[tokio::test]
async fn cancelled_completion_drain_restores_claim_for_retry() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));
    ops.child_sessions.shutdown_completion_watcher().await;

    let child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "cancelled-drain".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id);
    ops.submit_turn(
        SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), "complete later")
            .wait_for_result(false),
    )
    .await
    .unwrap();
    release.notify_one();
    for _ in 0..100 {
        if ops.scheduler.registry().active_is_finished(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ops.scheduler.registry().active_is_finished(&child_id));

    let (claim_reached, release_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let drain_ops = Arc::clone(&ops);
    let drain_parent = parent_id.clone();
    let drain = tokio::spawn(async move {
        drain_ops
            .child_sessions
            .drain_completed(drain_ops.scheduler.as_ref(), &drain_parent)
            .await;
    });
    claim_reached.await.unwrap();
    drain.abort();
    assert!(drain.await.unwrap_err().is_cancelled());
    let _ = release_claim.send(());
    assert_eq!(
        registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        1,
        "claim Drop must restore the guard synchronously"
    );

    ops.child_sessions
        .drain_completed(ops.scheduler.as_ref(), &parent_id)
        .await;
    assert_eq!(
        registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        0
    );
    let terminal_count = store
        .replay_events(&parent_id)
        .await
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                                        &event.payload,
                                        DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome: astrcode_core::event::AgentSessionOutcome::Completed { .. },
            ..
            } if child_session_id == &child_id
                                    )
        })
        .count();
    assert_eq!(terminal_count, 1);
}

#[tokio::test]
async fn cascade_terminal_failure_restores_every_claimed_guard() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let (gate_llm, _release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let mut child_ids = Vec::new();
    for name in ["first-guarded-child", "second-guarded-child"] {
        let child = ops
            .create_session(
                parent_id.as_str(),
                CreateSessionRequest {
                    name: name.into(),
                    source_extension: Some("test".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let child_id = SessionId::from(child.session_id);
        ops.submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), child_id.as_str(), "wait for abort")
                .wait_for_result(false),
        )
        .await
        .unwrap();
        child_ids.push(child_id);
    }
    for child_id in &child_ids {
        for _ in 0..50 {
            if ops.scheduler.registry().has_active(child_id) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(ops.scheduler.registry().has_active(child_id));
    }

    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    let abort_error = ops.scheduler.abort(&parent_id).await.unwrap_err();
    assert!(
        abort_error
            .to_string()
            .contains("injected durable sync failure"),
        "cascade should surface the required terminal sync failure: {abort_error}"
    );
    assert_eq!(
        blocking_store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .len(),
        2,
        "terminal failure must not lose the current or remaining guard owners"
    );

    ops.scheduler.abort(&parent_id).await.unwrap();
    assert!(
        blocking_store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .is_empty(),
        "retry should reconcile the uncertain terminal and recycle every child"
    );
}

#[tokio::test]
async fn inject_message_during_active_turn_binds_turn_id() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "inject-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(handle.session_id.as_str());

    let _bg = ops
        .submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), &handle.session_id, "start turn")
                .wait_for_result(false),
        )
        .await
        .unwrap();

    for _ in 0..50 {
        if ops.scheduler.registry().has_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        ops.scheduler.registry().has_active(&child_id),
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
    let events = store.replay_events(&child_id).await.unwrap();
    let accepted = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserInputAccepted { input } if input.text == "mid-turn inject"
            )
        })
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
        !events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::UserMessage { text, .. } if text == "mid-turn inject"
        )),
        "accepted input must not enter the transcript before the next step boundary"
    );

    // step 边界吸收：放行首个 provider 响应后,turn 为吸收再跑一个 step。
    release.notify_one();
    let mut absorbed = None;
    for _ in 0..100 {
        let events = store.replay_events(&child_id).await.unwrap();
        absorbed = events.into_iter().find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. } if text == "mid-turn inject"
            )
        });
        if absorbed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let absorbed = absorbed.expect("absorbed UserMessage must be durable");
    assert_eq!(absorbed.turn_id.as_ref(), Some(&injected_turn_id));
    let DurableEventPayload::UserMessage { accepted_seq, .. } = &absorbed.payload else {
        unreachable!()
    };
    assert_eq!(*accepted_seq, Some(accepted.seq));

    release.notify_one();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn inject_message_when_idle_starts_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    assert!(
        !ops.scheduler.registry().has_active(&session_id),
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

    for _ in 0..50 {
        if ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        ops.scheduler.registry().has_active(&session_id),
        "idle inject must start a turn"
    );

    release.notify_one();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn inject_message_after_turn_task_finished_starts_new_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let ops = build_test_ops(Arc::clone(&store), "handled notification");

    let started = start_with_completion_for_test(
        ops.scheduler.as_ref(),
        session_id.clone(),
        "initial".into(),
    )
    .await
    .unwrap();
    let first_turn_id = started.turn_id.clone();
    let result = started.handle.wait().await.unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);
    assert!(
        ops.scheduler.registry().has_active(&session_id),
        "start_with_completion caller has not finalized registry cleanup yet"
    );

    for _ in 0..50 {
        if ops.scheduler.registry().active_is_finished(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        ops.scheduler.registry().active_is_finished(&session_id),
        "test requires a finished task that is still registered active"
    );

    ops.inject_message(
        SessionAccess::same(session_id.as_str()),
        "late injected user message".into(),
    )
    .await
    .unwrap();
    assert!(
        finish_and_watch_next_for_test(
            ops.scheduler.as_ref(),
            &session_id,
            &first_turn_id,
            Some(&result.finalization),
        )
        .await
        .unwrap(),
        "the original completion owner should settle the turn"
    );

    for _ in 0..100 {
        let events = store.replay_events(&session_id).await.unwrap();
        let injected = events.iter().find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. }
                    if text.contains("late injected user message")
            )
        });
        if injected.is_some_and(|event| event.turn_id.as_ref() != Some(&first_turn_id)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let events = store.replay_events(&session_id).await.unwrap();
    let injected = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. }
                    if text.contains("late injected user message")
            )
        })
        .expect("late injected user message should be written");
    assert_ne!(
        injected.turn_id.as_ref(),
        Some(&first_turn_id),
        "late injected user message must start a fresh turn, not attach to the completed one"
    );
}

#[tokio::test]
async fn queue_or_start_when_idle_starts_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let outcome = ops
        .queue_or_start(
            SessionAccess::same(session_id.as_str()),
            "queued user message".into(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SessionDeliveryOutcome::Started { .. }));

    for _ in 0..50 {
        if ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        ops.scheduler.registry().has_active(&session_id),
        "idle queue_or_start must start a turn"
    );

    release.notify_one();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn queue_or_start_during_active_turn_queues_fifo() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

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
    let events = store.replay_events(&session_id).await.unwrap();
    let accepted = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserInputAccepted { input } if input.text == "queued follow-up"
            )
        })
        .expect("queued input must be durably accepted");
    assert!(
        accepted.turn_id.is_none(),
        "queued input must not bind the active turn"
    );

    // 当前 turn 结束后,队列自动开新 turn 并吸收该输入。
    release.notify_one();
    let mut drained = false;
    for _ in 0..100 {
        let events = store.replay_events(&session_id).await.unwrap();
        if events.iter().any(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserMessage { text, .. } if text == "queued follow-up"
            )
        }) {
            drained = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(drained, "queued input must start a follow-up turn");

    release.notify_waiters();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn defer_context_during_active_turn_binds_turn_id() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let outcome = ops
        .queue_or_start(
            SessionAccess::same(session_id.as_str()),
            "first user message".into(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, SessionDeliveryOutcome::Started { .. }));
    release.wait_until_started().await;
    let active_turn_id = ops
        .scheduler
        .registry()
        .active_turn_id(&session_id)
        .expect("turn must be active before defer_context");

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
            turn_id: active_turn_id.to_string(),
        }
    );

    let events = store.replay_events(&session_id).await.unwrap();
    let accepted = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                DurableEventPayload::UserInputAccepted { input } if input.text == "deferred context"
            )
        })
        .expect("defer_context must durably accept the input");
    assert_eq!(accepted.turn_id.as_ref(), Some(&active_turn_id));

    release.notify_waiters();
    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn defer_context_when_idle_returns_no_active_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let session_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            session_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let ops = build_test_ops(Arc::clone(&store), "unused");
    assert!(!ops.scheduler.registry().has_active(&session_id));

    let error = ops
        .defer_context(
            SessionAccess::same(session_id.as_str()),
            "deferred context".into(),
        )
        .await
        .expect_err("idle defer_context must fail instead of starting a turn");
    assert!(
        matches!(error, astrcode_core::tool::SessionApiError::NoActiveTurn(_)),
        "idle defer_context must return a typed no-active-turn error, got {error:?}"
    );
    assert!(!ops.scheduler.registry().has_active(&session_id));
    assert!(
        store
            .replay_events(&session_id)
            .await
            .unwrap()
            .iter()
            .all(|event| !matches!(
                &event.payload,
                DurableEventPayload::UserInputAccepted { input } if input.text == "deferred context"
            )),
        "failed defer_context must not durably accept the input"
    );
}

#[tokio::test]
async fn submit_turn_sync_returns_llm_output() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let ops = build_test_ops(Arc::clone(&store), "hello from child");

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "test-child".into(),
                system_prompt: Some("be helpful".into()),
                source_extension: Some("test".into()),
                ..Default::default()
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
        SubmitTurnResult::Completed { content } => {
            assert_eq!(content, "hello from child");
        },
        SubmitTurnResult::Backgrounded { .. } => {
            panic!("expected Completed, got Backgrounded");
        },
    }

    // 父 session 应有 AgentSessionCompleted 事件
    let parent_model = store.session_read_model(&parent_id).await.unwrap();
    assert_eq!(parent_model.agent_sessions.len(), 1);
    assert_eq!(
        parent_model.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );
}

#[tokio::test]
async fn submit_turn_async_returns_backgrounded_and_completes() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let ops = build_test_ops(Arc::clone(&store), "async result");

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "async-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let result = ops
        .submit_turn(
            SubmitTurnRequest::for_child(parent_id.as_str(), &handle.session_id, "do async work")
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
            assert_eq!(session_id, &handle.session_id);
        },
        SubmitTurnResult::Completed { .. } => {
            panic!("expected Backgrounded, got Completed");
        },
    }

    // 给后台任务完成；completion watcher 会自动 drain，无需手动调用
    for _ in 0..100 {
        let parent_model = store.session_read_model(&parent_id).await.unwrap();
        if parent_model.agent_sessions.len() == 1
            && parent_model.agent_sessions[0].status == AgentSessionStatus::Completed
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 父 session 应有 AgentSessionCompleted
    let parent_model = store.session_read_model(&parent_id).await.unwrap();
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
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let ops = build_test_ops(Arc::clone(&store), "recycled child output");

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "recycle-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(handle.session_id.as_str());

    let result = ops
        .submit_turn(
            SubmitTurnRequest::for_child(
                parent_id.as_str(),
                &handle.session_id,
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

    for _ in 0..100 {
        let parent_events = store.replay_events(&parent_id).await.unwrap();
        let completed = parent_events.iter().any(|e| {
            matches!(
                                        &e.payload,
                                        DurableEventPayload::AgentSessionSettled {
            child_session_id: sid,
            outcome: astrcode_core::event::AgentSessionOutcome::Completed { .. },
            ..
            } if sid == &child_id
                                    )
        });
        let recycled = parent_events.iter().any(|e| {
            matches!(
                &e.payload,
                DurableEventPayload::AgentSessionRecycled {
                    child_session_id: sid,
                } if sid == &child_id
            )
        });
        if completed && recycled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let parent_events = store.replay_events(&parent_id).await.unwrap();
    assert!(
        parent_events.iter().any(|e| {
            matches!(
                                        &e.payload,
                                        DurableEventPayload::AgentSessionSettled {
            child_session_id: sid,
            outcome: astrcode_core::event::AgentSessionOutcome::Completed { .. },
            ..
            } if sid == &child_id
                                    )
        }),
        "completion watcher should write AgentSessionCompleted"
    );
    assert!(
        parent_events.iter().any(|e| {
            matches!(
                &e.payload,
                DurableEventPayload::AgentSessionRecycled {
                    child_session_id: sid,
                } if sid == &child_id
            )
        }),
        "completion watcher should recycle child session"
    );
    assert_eq!(
        parent_events
            .iter()
            .filter(|event| {
                matches!(
                    &event.payload,
                    DurableEventPayload::AgentSessionRecycled {
                        child_session_id: sid,
                    } if sid == &child_id
                )
            })
            .count(),
        1,
        "tree close should own the recycled event"
    );
    assert!(
        !ops.scheduler.registry().has_active(&child_id),
        "recycle must release registry without leaving a stale active entry"
    );
}

#[tokio::test]
async fn parent_abort_classifies_child_by_state_before_claim() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));
    ops.child_sessions.shutdown_completion_watcher().await;
    let child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "completed-undrained".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id.as_str());

    ops.submit_turn(
        SubmitTurnRequest::for_child(
            parent_id.as_str(),
            child.session_id,
            "complete before parent abort",
        )
        .wait_for_result(false)
        .notify_parent_on_complete(Some("cascade completion".into())),
    )
    .await
    .unwrap();
    release.notify_one();

    for _ in 0..100 {
        if completed_completion_guard_count_for_test(&ops.child_sessions, &parent_id) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        completed_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        1,
        "the paused watcher must leave one completed guard for the abort race"
    );
    assert!(
        ops.scheduler.registry().active_is_finished(&child_id),
        "the completed guard should still own an undrained finished execution"
    );

    assert!(
        !ops.scheduler.abort(&parent_id).await.unwrap(),
        "draining an already-completed descendant is not a cancellation"
    );
    assert_eq!(
        registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        0
    );
    let parent_model = store.session_read_model(&parent_id).await.unwrap();
    assert_eq!(parent_model.agent_sessions.len(), 1);
    assert_eq!(
        parent_model.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );
    let parent_events = store.replay_events(&parent_id).await.unwrap();
    assert!(parent_events.iter().any(|event| matches!(
                &event.payload,
                DurableEventPayload::AgentSessionSettled {
    child_session_id,
    outcome: astrcode_core::event::AgentSessionOutcome::Completed { .. },
    ..
    } if child_session_id == &child_id
            )));
    assert!(!parent_events.iter().any(|event| matches!(
                &event.payload,
                DurableEventPayload::AgentSessionSettled {
    child_session_id,
    outcome: astrcode_core::event::AgentSessionOutcome::Failed { .. },
    ..
    } if child_session_id == &child_id
            )));

    let mut notification = None;
    let mut observed_parent_events = Vec::new();
    for _ in 0..100 {
        observed_parent_events = store.replay_events(&parent_id).await.unwrap();
        notification = observed_parent_events.iter().find_map(|event| {
            let DurableEventPayload::UserMessage { text, .. } = &event.payload else {
                return None;
            };
            text.contains("<background-agent-notification>")
                .then(|| text.clone())
        });
        if notification.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release.notify_one();
    let notification = notification.unwrap_or_else(|| {
        panic!(
            "deferred completion notification should be accepted; parent events: \
             {observed_parent_events:?}"
        )
    });
    assert!(notification.contains("<status>completed</status>"));
    assert!(notification.contains("<summary>cascade completion</summary>"));

    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&parent_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ops.scheduler.registry().has_active(&parent_id),
        "the deferred parent notification turn should settle after release"
    );

    let cancelled_parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            cancelled_parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let cancelled_child = ops
        .create_session(
            cancelled_parent_id.as_str(),
            CreateSessionRequest {
                name: "shutdown-before-claim".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let cancelled_child_id = SessionId::from(cancelled_child.session_id.as_str());
    ops.submit_turn(
        SubmitTurnRequest::for_child(
            cancelled_parent_id.as_str(),
            cancelled_child.session_id,
            "complete after cascade shutdown",
        )
        .wait_for_result(false),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        if ops.scheduler.registry().has_active(&cancelled_child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ops.scheduler.registry().has_active(&cancelled_child_id));

    let (claim_reached, release_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let abort_scheduler = Arc::clone(&ops.scheduler);
    let abort_parent_id = cancelled_parent_id.clone();
    let abort = tokio::spawn(async move { abort_scheduler.abort(&abort_parent_id).await });
    tokio::time::timeout(Duration::from_secs(2), claim_reached)
        .await
        .expect("cascade should pause after requesting child shutdown")
        .unwrap();

    release.notify_one();
    for _ in 0..100 {
        if completed_completion_guard_count_for_test(&ops.child_sessions, &cancelled_parent_id) == 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        completed_completion_guard_count_for_test(&ops.child_sessions, &cancelled_parent_id),
        1,
        "child should complete after cascade shutdown but before its guard is claimed"
    );
    let _ = release_claim.send(());
    assert!(
        abort.await.unwrap().unwrap(),
        "a child first observed running must count as cancelled"
    );

    let cancelled_parent_events = store.replay_events(&cancelled_parent_id).await.unwrap();
    assert!(cancelled_parent_events.iter().any(|event| matches!(
                &event.payload,
                DurableEventPayload::AgentSessionSettled {
    child_session_id,
    outcome: astrcode_core::event::AgentSessionOutcome::Failed { .. },
    ..
    } if child_session_id == &cancelled_child_id
            )));
}

#[tokio::test]
async fn parent_abort_reports_cancel_when_watcher_claims_shutdown_child() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));
    let child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "watcher-claim".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(child.session_id.as_str());
    ops.submit_turn(
        SubmitTurnRequest::for_child(parent_id.as_str(), child.session_id, "finish while paused")
            .wait_for_result(false),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        if ops.scheduler.registry().has_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ops.scheduler.registry().has_active(&child_id));

    let (claim_reached, release_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let abort_scheduler = Arc::clone(&ops.scheduler);
    let abort_parent_id = parent_id.clone();
    let abort = tokio::spawn(async move { abort_scheduler.abort(&abort_parent_id).await });
    tokio::time::timeout(Duration::from_secs(2), claim_reached)
        .await
        .expect("cascade should pause after requesting child shutdown")
        .unwrap();
    release.notify_one();
    for _ in 0..100 {
        if registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        0,
        "the normal completion watcher should claim the guard before cascade resumes"
    );

    let _ = release_claim.send(());
    assert!(
        abort.await.unwrap().unwrap(),
        "cascade must report a cancellation even after another owner claims the guard"
    );
}

#[tokio::test]
async fn parent_abort_stops_sync_child_and_recycles() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();

    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let handle = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "sync-child".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let child_id = SessionId::from(handle.session_id.as_str());

    let ops_for_turn = Arc::clone(&ops);
    let parent_for_turn = parent_id.clone();
    let child_target = handle.session_id.clone();
    let sync_turn = tokio::spawn(async move {
        ops_for_turn
            .submit_turn(SubmitTurnRequest::for_child(
                parent_for_turn.as_str(),
                child_target,
                "sync work",
            ))
            .await
    });

    for _ in 0..100 {
        if ops.scheduler.registry().has_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        ops.scheduler.registry().has_active(&child_id),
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

    for _ in 0..100 {
        if !ops.scheduler.registry().has_active(&child_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ops.scheduler.registry().has_active(&child_id),
        "child registry entry must be cleared after cascade abort"
    );

    let parent_events = store.replay_events(&parent_id).await.unwrap();
    assert!(
        parent_events.iter().any(|e| {
            matches!(
                                        &e.payload,
                                        DurableEventPayload::AgentSessionSettled {
            child_session_id: sid,
            outcome: astrcode_core::event::AgentSessionOutcome::Failed { .. },
            ..
            } if sid == &child_id
                                    )
        }),
        "cascade abort should mark sync child as failed on parent"
    );
    assert!(
        parent_events.iter().any(|e| {
            matches!(
                &e.payload,
                DurableEventPayload::AgentSessionRecycled {
                    child_session_id: sid,
                } if sid == &child_id
            )
        }),
        "cascade abort should recycle unguarded sync child session"
    );
    assert!(
        store
            .session_read_model(&parent_id)
            .await
            .unwrap()
            .agent_sessions
            .is_empty(),
        "recycled child should be removed from parent agent_sessions projection"
    );
}

#[tokio::test]
async fn shutdown_drains_active_background_and_sync_child_terminals() {
    let blocking_store = Arc::new(BlockingChildCreateStore::new());
    let store: Arc<dyn SessionStore> = blocking_store.clone();
    let parent_id = new_session_id();
    store
        .create_session(session_started_event_for_test(
            parent_id.clone(),
            ".",
            "mock",
        ))
        .await
        .unwrap();
    let (gate_llm, release) = GateLlm::new_pair();
    let ops = build_test_ops_with_llm(Arc::clone(&store), Arc::new(gate_llm));

    let background_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "shutdown-background".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let sync_child = ops
        .create_session(
            parent_id.as_str(),
            CreateSessionRequest {
                name: "shutdown-sync".into(),
                source_extension: Some("test".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let background_id = SessionId::from(background_child.session_id.as_str());
    let sync_id = SessionId::from(sync_child.session_id.as_str());

    let background = ops
        .submit_turn(
            SubmitTurnRequest::for_child(
                parent_id.as_str(),
                &background_child.session_id,
                "background work",
            )
            .wait_for_result(false),
        )
        .await
        .unwrap();
    assert!(matches!(background, SubmitTurnResult::Backgrounded { .. }));

    let sync_ops = Arc::clone(&ops);
    let sync_parent = parent_id.clone();
    let sync_target = sync_child.session_id.clone();
    let sync_request = tokio::spawn(async move {
        sync_ops
            .submit_turn(SubmitTurnRequest::for_child(
                sync_parent.as_str(),
                sync_target,
                "sync work",
            ))
            .await
    });
    for _ in 0..100 {
        if ops.scheduler.registry().has_active(&background_id)
            && ops.scheduler.registry().has_active(&sync_id)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ops.scheduler.registry().has_active(&background_id));
    assert!(ops.scheduler.registry().has_active(&sync_id));

    let (claim_reached, release_claim) =
        pause_next_completion_guard_claim_for_test(&ops.child_sessions);
    let shutdown_scheduler = Arc::clone(&ops.scheduler);
    let shutdown =
        tokio::spawn(async move { shutdown_scheduler.shutdown_background_tasks().await });
    tokio::time::timeout(Duration::from_secs(5), claim_reached)
        .await
        .expect("shutdown should reach child terminal persistence")
        .unwrap();
    blocking_store.fail_next_sync_for(parent_id.clone()).await;
    let _ = release_claim.send(());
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
    assert_eq!(
        registered_completion_guard_count_for_test(&ops.child_sessions, &parent_id),
        0
    );
    let parent = store.session_read_model(&parent_id).await.unwrap();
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

    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");

    let source = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: None,
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create source root");
    let source_id = SessionId::new(&source.session_id);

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
        .fork_session(ForkSessionRequest {
            source_session_id: source.session_id.clone(),
            at_cursor: None,
            source_extension: None,
        })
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

    let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
    let ops = build_test_ops(Arc::clone(&store), "unused");

    let parent = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: ".".into(),
            source_extension: None,
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .expect("create parent root");
    let parent_id = SessionId::new(&parent.session_id);
    let parent_before = store.session_read_model(&parent_id).await.unwrap();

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
    let child_model = store.session_read_model(&child_id).await.unwrap();

    assert_eq!(
        child_model.identity.parent.as_ref().map(|p| &p.session_id),
        Some(&parent_id)
    );
    assert_eq!(
        child_model.system_prompt.text,
        parent_before.system_prompt.text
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
    let parent = ops
        .create_root_session(CreateRootSessionRequest {
            working_dir: working_dir.clone(),
            source_extension: None,
            system_prompt: None,
            model_preference: None,
            tool_selection: None,
        })
        .await
        .unwrap();
    let parent_id = SessionId::new(&parent.session_id);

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
