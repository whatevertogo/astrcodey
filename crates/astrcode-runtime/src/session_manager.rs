mod creation;
mod fork;

use std::{
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use astrcode_core::{
    event::{DurableEventPayload, Event, StoredEvent},
    tool::SessionToolSelection,
    types::{Cursor, SessionId, TurnId},
};
use astrcode_extension_sdk::extension::LifecycleEvent;
use astrcode_extensions::runner::{CustomEventSession, ExtensionRunner};
use astrcode_session::{
    Session, SessionCreateParams, SessionCreationFailed, SessionError, SessionEventObserver,
    SessionEventSink, SessionRuntimeServices, SessionRuntimeState, emit_lifecycle_for_read_model,
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};
use astrcode_storage::{SessionCatalog, SessionQuery, SessionStore, StorageError};
use futures_util::FutureExt;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{runtime_event_bus::RuntimeEventBus, task_utils::OwnedTaskSet};

/// 回收 session 时清理关联外部资源的幂等接口。
pub trait SessionResourceCleanup: Send + Sync {
    fn cleanup(&self, session_id: &SessionId);
}

#[derive(Debug, thiserror::Error)]
pub enum SessionManagerError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Extension(#[from] astrcode_extension_sdk::extension::ExtensionError),
    #[error(transparent)]
    Projection(#[from] astrcode_session_projection::ProjectionError),
    #[error(transparent)]
    Creation(#[from] SessionCreationFailed),
    #[error("invalid fork cursor: {0}")]
    InvalidCursor(String),
    #[error("invalid session request: {0}")]
    InvalidRequest(String),
    #[error("session close task failed: {0}")]
    CloseTask(String),
    #[error("session creation task failed: {0}")]
    CreationTask(String),
}

impl SessionManagerError {
    /// 底层存储报 `NotFound`（会话不存在）。
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Storage(StorageError::NotFound(_))
                | Self::Session(SessionError::Storage(StorageError::NotFound(_)))
        ) || matches!(
            self,
            Self::Session(SessionError::EventPublish(
                astrcode_session::SessionEventPublishError::Storage(error)
            )) if matches!(error.as_ref(), StorageError::NotFound(_))
        )
    }
}

/// Session durable 生命周期门面（create/open/delete/fork）与 per-session runtime 唯一性。
///
/// 不处理 active turn、输入队列或 child completion——那些由 [`crate::turn_scheduler`]
/// 与 [`crate::child_session`] 负责。
#[derive(Clone)]
pub struct SessionManager {
    event_store: Arc<dyn SessionStore>,
    transitions: Arc<SessionTransitions>,
    owned_tasks: Arc<OwnedTaskSet>,
    runtime_services: Arc<SessionRuntimeServices>,
    event_bus: Arc<RuntimeEventBus>,
    event_sink: Arc<SessionEventSink>,
    resource_cleanups: Vec<Arc<dyn SessionResourceCleanup>>,
    custom_event_runner: Arc<parking_lot::RwLock<Weak<ExtensionRunner>>>,
    custom_event_observer_registered: Arc<AtomicBool>,
}

struct CustomEventObserver {
    session_manager: Weak<SessionManager>,
}

impl SessionEventObserver for CustomEventObserver {
    fn publish(&self, event: Arc<Event>) {
        // Only custom events enter the consumer delivery subsystem.
        if event.payload.custom_event().is_none() {
            return;
        }
        let Some(session_manager) = self.session_manager.upgrade() else {
            return;
        };
        let Some(extension_runner) = session_manager.custom_event_runner.read().upgrade() else {
            return;
        };
        let session = session_manager.custom_event_session(&event.session_id);
        // observe_custom_event 的返回值只表示是否完全 admit,派发本身是尽力的,有意忽略。
        let _ = extension_runner.observe_custom_event(event, session);
    }
}

impl SessionManager {
    // ─── 生命周期 ─────────────────────────────────────────────────────

    pub fn new(
        event_store: Arc<dyn SessionStore>,
        runtime_services: Arc<SessionRuntimeServices>,
        resource_cleanups: Vec<Arc<dyn SessionResourceCleanup>>,
    ) -> Self {
        let event_bus = Arc::new(RuntimeEventBus::new());
        let observer: Arc<dyn SessionEventObserver> = event_bus.clone();
        Self {
            event_store,
            transitions: Arc::new(SessionTransitions::default()),
            owned_tasks: OwnedTaskSet::new(),
            runtime_services,
            event_bus,
            event_sink: Arc::new(SessionEventSink::new(observer)),
            resource_cleanups,
            custom_event_runner: Arc::new(parking_lot::RwLock::new(Weak::new())),
            custom_event_observer_registered: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn event_bus(&self) -> &Arc<RuntimeEventBus> {
        &self.event_bus
    }

    pub(crate) fn bind_custom_event_runner(self: &Arc<Self>, runner: Arc<ExtensionRunner>) {
        *self.custom_event_runner.write() = Arc::downgrade(&runner);
        if self
            .custom_event_observer_registered
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.event_bus.add_observer(Arc::new(CustomEventObserver {
                session_manager: Arc::downgrade(self),
            }));
        }
    }

    /// Replays durable custom events so uncheckpointed subscriptions resume after restart/reload.
    pub(crate) async fn replay_custom_events(
        &self,
        runner: &ExtensionRunner,
    ) -> Result<(), SessionManagerError> {
        for session_id in self.event_store.list_all_sessions().await? {
            runner.reconcile_custom_events(&session_id, self.custom_event_session(&session_id));
        }
        Ok(())
    }

    pub fn custom_event_session(&self, session_id: &SessionId) -> CustomEventSession {
        let event_store = Arc::clone(&self.event_store);
        let event_sink = Arc::clone(&self.event_sink);
        let session_id = session_id.clone();
        CustomEventSession::new(Arc::clone(&event_store), move |turn_id| {
            SessionRuntimeState::event_sender_from_parts(
                session_id.clone(),
                Arc::clone(&event_store),
                Arc::clone(&event_sink),
                turn_id,
            )
        })
    }

    fn runtime_for(&self, session_id: &SessionId) -> Arc<SessionRuntimeState> {
        self.runtime_services
            .session_resources()
            .resources_for(session_id, || {
                Arc::new(SessionRuntimeState::new_with_event_sink(
                    session_id.clone(),
                    self.event_store.clone(),
                    Arc::clone(&self.event_sink),
                ))
            })
    }

    pub(crate) fn max_agent_depth(&self) -> usize {
        self.runtime_services.read_effective().agent.max_depth
    }

    pub(crate) fn spawn_creation_task<F>(
        &self,
        task: F,
    ) -> Result<tokio::task::JoinHandle<F::Output>, SessionManagerError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.owned_tasks.spawn(task).map_err(|error| {
            SessionManagerError::CreationTask(format!("session manager is shutting down: {error}"))
        })
    }

    pub(super) async fn run_creation_transaction<F, Fut>(
        &self,
        session_id: SessionId,
        label: &'static str,
        tx: F,
    ) -> Result<Session, SessionManagerError>
    where
        F: FnOnce(SessionManager, SessionId) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Session, SessionManagerError>> + Send + 'static,
    {
        let manager = self.clone();
        let task = self.spawn_creation_task(async move {
            let sid = session_id.clone();
            match AssertUnwindSafe(tx(manager.clone(), session_id))
                .catch_unwind()
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    manager.compensate_panicked_creation(&sid, label).await;
                    Err(SessionManagerError::CreationTask(format!(
                        "{label} creation transaction panicked"
                    )))
                },
            }
        })?;
        task.await.map_err(|error| {
            SessionManagerError::CreationTask(format!(
                "{label} creation transaction stopped: {error}"
            ))
        })?
    }

    pub(crate) async fn create_session_with_guards(
        &self,
        session_id: &SessionId,
        label: &'static str,
        build_params: impl FnOnce(
            Arc<SessionRuntimeState>,
            Arc<SessionRuntimeServices>,
        ) -> SessionCreateParams,
    ) -> Result<
        (
            Session,
            astrcode_session::SessionCreationGuard,
            astrcode_session::SessionEventPublicationGuard,
        ),
        SessionManagerError,
    > {
        let runtime = self.runtime_for(session_id);
        let creation = runtime.begin_creation();
        let publication = self
            .event_sink
            .defer_publication(session_id.clone())
            .map_err(SessionError::from)?;
        let params = build_params(runtime, Arc::clone(&self.runtime_services));
        let session = match Session::create_with_params(params).await {
            Ok(session) => session,
            Err(error) => {
                if matches!(&error, SessionError::EventPublish(_)) {
                    if let Err(compensation_error) = self.discard_failed_creation(session_id).await
                    {
                        tracing::warn!(
                            session_id = %session_id,
                            error = %error,
                            compensation_error = %compensation_error,
                            "failed to fully compensate {label} creation"
                        );
                    }
                } else {
                    self.runtime_services
                        .session_resources()
                        .cleanup(session_id);
                }
                return Err(error.into());
            },
        };
        Ok((session, creation, publication))
    }

    pub(super) async fn finalize_session_creation(
        &self,
        session: Session,
        creation: astrcode_session::SessionCreationGuard,
        publication: astrcode_session::SessionEventPublicationGuard,
        label: &'static str,
    ) -> Result<Session, SessionManagerError> {
        let sid = session.id().clone();
        let finalized: Result<(), SessionManagerError> = async {
            session
                .ensure_lifecycle_initialized(LifecycleEvent::SessionStart)
                .await?;
            self.sync_durable_events_required(&sid).await?;
            Ok(())
        }
        .await;
        if let Err(error) = finalized {
            if let Err(compensation_error) = self.discard_failed_lifecycle_start(&session).await {
                tracing::warn!(
                    session_id = %sid,
                    error = %error,
                    compensation_error = %compensation_error,
                    "failed to fully compensate {label} creation"
                );
            }
            return Err(error);
        }

        creation.commit();
        publication.commit();
        Ok(session)
    }

    pub(crate) fn owned_tasks(&self) -> &Arc<OwnedTaskSet> {
        &self.owned_tasks
    }

    pub(crate) fn runtime_services(&self) -> &Arc<SessionRuntimeServices> {
        &self.runtime_services
    }

    pub(crate) async fn configure_session_tools(
        &self,
        session_id: &SessionId,
        selection: SessionToolSelection,
    ) -> Result<SessionToolSelection, SessionManagerError> {
        let session = self.open(session_id.clone()).await?;
        let effective = session.configure_tools(selection).await?;
        self.sync_durable_events(session_id).await;
        Ok(effective)
    }

    /// 配置或清除会话级模型覆写并持久化到 Durable Event Log。
    pub(crate) async fn configure_session_model(
        &self,
        session_id: &SessionId,
        target: astrcode_core::config::SessionModelTarget,
    ) -> Result<(astrcode_core::config::ModelSelection, bool), SessionManagerError> {
        use astrcode_core::config::{ModelSelection, SessionModelOverride, SessionModelTarget};

        let session = self.open(session_id.clone()).await?;
        let resolver = self.runtime_services.live_model_resolver();
        let (override_value, selection, is_override) = match target {
            SessionModelTarget::InheritDefault => {
                let selection = resolver.default_selection().unwrap_or_else(|| {
                    let effective = self.runtime_services.read_effective();
                    ModelSelection {
                        profile_name: String::new(),
                        model: effective.llm.model_id.clone(),
                        provider_kind: effective.llm.provider_kind.clone(),
                    }
                });
                (None, selection, false)
            },
            SessionModelTarget::Explicit(requested) => {
                let (_, selection) = resolver
                    .resolve(&requested.profile_name, &requested.model_id)
                    .map_err(SessionManagerError::InvalidRequest)?;
                let normalized = SessionModelOverride {
                    profile_name: selection.profile_name.clone(),
                    model_id: selection.model.clone(),
                };
                (Some(normalized), selection, true)
            },
            SessionModelTarget::Preference(raw) => {
                let override_ref = resolver
                    .resolve_preference(&raw)
                    .map_err(SessionManagerError::InvalidRequest)?;
                let (_, selection) = resolver
                    .resolve(&override_ref.profile_name, &override_ref.model_id)
                    .map_err(SessionManagerError::InvalidRequest)?;
                let normalized = SessionModelOverride {
                    profile_name: selection.profile_name.clone(),
                    model_id: selection.model.clone(),
                };
                (Some(normalized), selection, true)
            },
        };

        session.configure_model_override(override_value).await?;
        self.sync_durable_events(session_id).await;
        Ok((selection, is_override))
    }

    pub async fn open(&self, session_id: SessionId) -> Result<Session, SessionManagerError> {
        let runtime = self.runtime_for(&session_id);
        runtime.wait_for_creation().await?;
        let result: Result<Session, SessionManagerError> = async {
            let opening = self.begin_session_transition(&session_id).await;
            let session =
                Session::open(Arc::clone(&runtime), Arc::clone(&self.runtime_services)).await?;
            self.event_sink
                .activate(&session_id)
                .map_err(SessionError::from)?;
            session
                .ensure_lifecycle_initialized(LifecycleEvent::SessionResume)
                .await?;
            opening.complete();
            Ok(session)
        }
        .await;
        if result.is_err() {
            self.runtime_services
                .session_resources()
                .cleanup_if_unshared(&session_id, &runtime);
        }
        result
    }

    pub(crate) async fn delete(&self, session_id: &SessionId) -> Result<(), SessionManagerError> {
        self.close_session(session_id, CloseSessionAction::Delete)
            .await
    }

    async fn emit_session_shutdown(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionManagerError> {
        let model = self.event_store.session_read_model(session_id).await?;
        let session_store_dir = self.session_store_dir(session_id).await?;
        emit_lifecycle_for_read_model(
            &self.runtime_services,
            session_id,
            &model,
            session_store_dir,
            LifecycleEvent::SessionShutdown,
        )
        .await
        .map_err(SessionManagerError::from)
    }

    // ─── 只读查询 ─────────────────────────────────────────────────────

    pub async fn read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, SessionManagerError> {
        self.event_store
            .session_read_model(session_id)
            .await
            .map_err(SessionManagerError::from)
    }

    pub(crate) async fn read_recycled_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, SessionManagerError> {
        self.event_store
            .recycled_session_read_model(session_id)
            .await
            .map_err(SessionManagerError::from)
    }

    pub(crate) async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, SessionManagerError> {
        self.event_store
            .replay_events(session_id)
            .await
            .map_err(SessionManagerError::from)
    }

    pub(crate) async fn has_durable_turn_completion(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
    ) -> Result<bool, SessionManagerError> {
        let events = self.event_store.replay_events(session_id).await?;
        Ok(events.iter().any(|event| {
            event.turn_id.as_ref() == Some(turn_id)
                && matches!(event.payload, DurableEventPayload::TurnEnded { .. })
        }))
    }

    pub async fn list_summaries(&self) -> Result<Vec<SessionSummary>, SessionManagerError> {
        self.event_store
            .list_session_summaries()
            .await
            .map_err(SessionManagerError::from)
    }

    pub async fn list_catalog(&self) -> Result<SessionCatalog, SessionManagerError> {
        self.event_store
            .list_session_catalog()
            .await
            .map_err(SessionManagerError::from)
    }

    pub async fn query_catalog(
        &self,
        query: &SessionQuery,
    ) -> Result<SessionCatalog, SessionManagerError> {
        self.event_store
            .query_session_catalog(query)
            .await
            .map_err(SessionManagerError::from)
    }

    pub async fn replay_from_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<Event>, SessionManagerError> {
        self.event_store
            .replay_from_limited(session_id, cursor, max_events)
            .await
            .map(|events| events.into_iter().map(Event::from).collect())
            .map_err(SessionManagerError::from)
    }

    pub async fn latest_cursor(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<Cursor>, SessionManagerError> {
        self.event_store
            .latest_cursor(session_id)
            .await
            .map_err(SessionManagerError::from)
    }

    pub(crate) async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<std::path::PathBuf>, SessionManagerError> {
        self.event_store
            .session_store_dir(session_id)
            .await
            .map_err(SessionManagerError::from)
    }

    /// 强制 fsync 指定会话的 durable event log。
    pub(crate) async fn sync_durable_events(&self, session_id: &SessionId) {
        if let Err(e) = self.sync_durable_events_required(session_id).await {
            tracing::error!(session_id = %session_id, error = %e, "failed to sync durable events");
        }
    }

    pub(crate) async fn sync_durable_events_required(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionManagerError> {
        self.event_sink
            .sync(self.event_store.clone(), session_id)
            .await
            .map_err(SessionError::from)?;
        Ok(())
    }

    pub(crate) async fn recover_durability_for_operation(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionManagerError> {
        let through_seq = match self
            .event_store
            .ensure_no_uncertain_durability(session_id)
            .await
        {
            Ok(()) => return Ok(()),
            Err(StorageError::DurabilityUncertain { through_seq, .. }) => through_seq,
            Err(error) => return Err(error.into()),
        };
        self.event_sink
            .retry_uncertain_sync(self.event_store.clone(), session_id, through_seq)
            .await
            .map_err(SessionError::from)?;
        self.event_store
            .ensure_no_uncertain_durability(session_id)
            .await?;
        Ok(())
    }

    pub(crate) async fn shutdown_event_sink(&self) {
        self.event_sink.shutdown().await;
    }

    pub(crate) async fn recycle_session(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionManagerError> {
        self.close_session(session_id, CloseSessionAction::Recycle)
            .await
    }

    async fn close_session(
        &self,
        session_id: &SessionId,
        action: CloseSessionAction,
    ) -> Result<(), SessionManagerError> {
        let closing = self.begin_session_transition(session_id).await;
        let manager = self.clone();
        let session_id = session_id.clone();

        self.owned_tasks
            .spawn_teardown(async move {
                let _closing = closing;
                let result = manager.teardown_session(&session_id, action, true).await;
                if let Err(error) = &result {
                    tracing::error!(%session_id, %error, "session close task failed");
                }
                result
            })
            .map_err(|error| SessionManagerError::CloseTask(error.to_string()))?
            .await
            .map_err(|error| SessionManagerError::CloseTask(error.to_string()))?
    }

    pub(crate) async fn begin_session_transition(
        &self,
        session_id: &SessionId,
    ) -> SessionTransitionGuard {
        loop {
            match self.transitions.begin(session_id) {
                TransitionStart::Waiting(pending) => pending.wait().await,
                TransitionStart::Started(pending) => {
                    return SessionTransitionGuard::new(
                        Arc::clone(&self.transitions),
                        session_id.clone(),
                        pending,
                    );
                },
            }
        }
    }

    /// 从 .recycled/ 恢复一个已回收的 session。
    pub(crate) async fn restore_session(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionManagerError> {
        let transition = self.begin_session_transition(session_id).await;
        self.restore_session_in_transition(&transition).await
    }

    pub(crate) async fn restore_session_in_transition(
        &self,
        transition: &SessionTransitionGuard,
    ) -> Result<(), SessionManagerError> {
        self.event_store
            .restore_session(transition.session_id())
            .await
            .map_err(SessionManagerError::from)
    }

    async fn compensate_panicked_creation(&self, session_id: &SessionId, kind: &str) {
        let compensation = AssertUnwindSafe(async {
            let runtime = self.runtime_for(session_id);
            let compensation_result =
                match Session::open(runtime, Arc::clone(&self.runtime_services)).await {
                    Ok(session) => self.discard_failed_lifecycle_start(&session).await,
                    Err(_) => self.discard_failed_creation(session_id).await,
                };
            if let Err(error) = compensation_result {
                tracing::warn!(
                    %session_id,
                    creation_kind = kind,
                    compensation_error = %error,
                    "failed to fully compensate panicked session creation"
                );
            }
        })
        .catch_unwind()
        .await;
        if compensation.is_err() {
            tracing::warn!(
                %session_id,
                creation_kind = kind,
                "session creation panic compensation panicked"
            );
        }
    }

    async fn discard_failed_lifecycle_start(&self, session: &Session) -> Result<(), String> {
        let shutdown_result =
            AssertUnwindSafe(session.emit_lifecycle(LifecycleEvent::SessionShutdown))
                .catch_unwind()
                .await;
        let discard_result = self.discard_failed_creation(session.id()).await;
        let mut errors = Vec::new();
        match shutdown_result {
            Ok(Ok(())) => {},
            Ok(Err(error)) => errors.push(format!("run session shutdown hooks: {error}")),
            Err(_) => errors.push("session shutdown hooks panicked".into()),
        }
        if let Err(error) = discard_result {
            errors.push(format!("discard session: {error}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn discard_failed_creation(&self, session_id: &SessionId) -> Result<(), String> {
        let closing = self.begin_session_transition(session_id).await;
        let result = self
            .teardown_session(session_id, CloseSessionAction::Delete, false)
            .await
            .map_err(|error| match error {
                SessionManagerError::Session(error) => format!("release event lane: {error}"),
                SessionManagerError::Storage(error) => {
                    format!("delete persisted session: {error}")
                },
                other => other.to_string(),
            });
        closing.complete();
        result
    }

    fn reactivate_after_close_failure(
        &self,
        session_id: &SessionId,
        custom_event_runner: Option<&Arc<ExtensionRunner>>,
        custom_event_session: Option<CustomEventSession>,
    ) {
        match self.event_sink.activate(session_id) {
            Ok(()) => {
                if let (Some(runner), Some(session)) = (custom_event_runner, custom_event_session) {
                    runner.resume_custom_event_session(session_id, session);
                }
            },
            Err(activate_error) => {
                tracing::error!(
                    %session_id,
                    %activate_error,
                    "failed to reactivate event lane after session close failure"
                );
            },
        }
    }

    async fn teardown_session(
        &self,
        session_id: &SessionId,
        action: CloseSessionAction,
        emit_shutdown: bool,
    ) -> Result<(), SessionManagerError> {
        self.event_sink
            .release(self.event_store.as_ref(), session_id)
            .await
            .map_err(SessionError::from)?;
        let custom_event_runner = self.custom_event_runner.read().upgrade();
        let custom_event_session = custom_event_runner
            .as_ref()
            .map(|_| self.custom_event_session(session_id));
        if let Some(runner) = &custom_event_runner {
            runner.quiesce_custom_event_session(session_id).await;
        }
        // Emit `SessionShutdown` after flushing durable events and quiescing custom event
        // consumers, while storage and host handles are still live for shutdown observers.
        if emit_shutdown && let Err(error) = self.emit_session_shutdown(session_id).await {
            self.reactivate_after_close_failure(
                session_id,
                custom_event_runner.as_ref(),
                custom_event_session,
            );
            return Err(error);
        }
        let storage_result = match action {
            CloseSessionAction::Delete => self.event_store.delete_session(session_id).await,
            CloseSessionAction::Recycle => self.event_store.recycle_session(session_id).await,
        };
        if let Err(error) = storage_result {
            self.reactivate_after_close_failure(
                session_id,
                custom_event_runner.as_ref(),
                custom_event_session,
            );
            return Err(error.into());
        }
        if let Some(runner) = custom_event_runner {
            runner.forget_custom_event_session(session_id);
        }
        self.event_bus.detach(session_id);
        self.runtime_services
            .session_resources()
            .cleanup(session_id);
        for cleanup in &self.resource_cleanups {
            cleanup.cleanup(session_id);
        }
        Ok(())
    }
}

/// session runtime 状态转换完成前供并发操作等待。
#[derive(Default)]
struct PendingSessionTransition(CancellationToken);

impl PendingSessionTransition {
    async fn wait(&self) {
        self.0.cancelled().await;
    }

    fn finish(&self) {
        self.0.cancel();
    }
}

enum TransitionStart {
    Waiting(Arc<PendingSessionTransition>),
    Started(Arc<PendingSessionTransition>),
}

#[derive(Clone, Copy)]
enum CloseSessionAction {
    Delete,
    Recycle,
}

#[derive(Default)]
struct SessionTransitions {
    pending: Mutex<HashMap<SessionId, Arc<PendingSessionTransition>>>,
}

impl SessionTransitions {
    fn begin(&self, session_id: &SessionId) -> TransitionStart {
        let mut pending = self.pending.lock();
        match pending.get(session_id) {
            Some(existing) => TransitionStart::Waiting(Arc::clone(existing)),
            None => {
                let started = Arc::default();
                pending.insert(session_id.clone(), Arc::clone(&started));
                TransitionStart::Started(started)
            },
        }
    }

    fn complete(&self, session_id: &SessionId, expected: &Arc<PendingSessionTransition>) {
        let mut pending = self.pending.lock();
        if pending
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            pending.remove(session_id);
            drop(pending);
            expected.finish();
        }
    }
}

pub(crate) struct SessionTransitionGuard {
    transitions: Arc<SessionTransitions>,
    session_id: SessionId,
    pending: Arc<PendingSessionTransition>,
    completed: bool,
}

impl SessionTransitionGuard {
    fn new(
        transitions: Arc<SessionTransitions>,
        session_id: SessionId,
        pending: Arc<PendingSessionTransition>,
    ) -> Self {
        Self {
            transitions,
            session_id,
            pending,
            completed: false,
        }
    }

    fn complete(mut self) {
        self.transitions.complete(&self.session_id, &self.pending);
        self.completed = true;
    }

    fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

impl Drop for SessionTransitionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.transitions.complete(&self.session_id, &self.pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        time::Duration,
    };

    use astrcode_core::{
        config::{EffectiveConfig, LlmSettings},
        event::{CustomEventData, DurableEvent, DurableEventPayload, Event, StoredEvent},
        llm::LlmProvider,
        runtime_ports::{NoopRuntimePorts, RuntimePortError, TurnHooks},
        tool::ToolResultArtifactSlice,
        types::ToolCallId,
    };
    use astrcode_extension_sdk::{
        builder::manifest,
        extension::{
            CustomEventContext, CustomEventDisposition, CustomEventHandler,
            CustomEventSubscription, Extension, ExtensionCapability, ExtensionError,
            ExtensionManifest, LifecycleEvent, Registrar, internal::RuntimeLifecycleContext,
        },
    };
    use astrcode_extensions::testing::extension_runner_with_extensions;
    use astrcode_session::{
        SessionCreateParams, SessionExtensionPorts, SessionRuntimeServices, SpawnChildParams,
    };
    use astrcode_session_projection::{AgentSessionStatus, SessionReadModel, SessionSummary};
    use astrcode_storage::{
        CompactSnapshotInput, EventReader, SessionEventJournal, SessionPathResolver, SessionReader,
        ToolResultArtifactInput, ToolResultArtifactRef, ToolResultArtifactStore,
        in_memory::InMemoryEventStore,
        testing::{fail_next_durable_sync, filesystem_session_repository},
    };
    use tokio::sync::{Notify, Semaphore};

    use super::*;

    const INJECTED_APPEND_ERROR: &str = "injected creation-link append failure";

    fn test_runtime_services() -> Arc<SessionRuntimeServices> {
        test_runtime_services_with_hooks(Arc::new(NoopRuntimePorts))
    }

    fn test_runtime_services_with_hooks(hooks: Arc<dyn TurnHooks>) -> Arc<SessionRuntimeServices> {
        let llm: Arc<dyn LlmProvider> = Arc::new(astrcode_core::llm::testing::NeverLlm::new(
            "creation compensation tests do not run a turn",
        ));
        let mut llm_settings = LlmSettings::unconfigured();
        llm_settings.model_id = "mock-model".into();
        let noop = Arc::new(NoopRuntimePorts);
        Arc::new(SessionRuntimeServices::new(
            llm,
            EffectiveConfig {
                llm: llm_settings,
                context: Default::default(),
                agent: Default::default(),
                permissions: Default::default(),
                extensions: Default::default(),
            },
            SessionExtensionPorts::from_immutable_ports(
                noop.clone(),
                noop.clone(),
                hooks,
                noop.clone(),
            ),
        ))
    }

    struct FailingStartHooks {
        fail_start_at: usize,
        starts: AtomicUsize,
        events: Mutex<Vec<(LifecycleEvent, String)>>,
    }

    impl FailingStartHooks {
        fn new(fail_start_at: usize) -> Self {
            Self {
                fail_start_at,
                starts: AtomicUsize::new(0),
                events: Mutex::new(Vec::new()),
            }
        }

        fn observed(&self, event: LifecycleEvent, session_id: &SessionId) -> bool {
            self.events
                .lock()
                .iter()
                .any(|(observed_event, observed_session_id)| {
                    observed_event == &event && observed_session_id == session_id.as_str()
                })
        }
    }

    #[async_trait::async_trait]
    impl TurnHooks for FailingStartHooks {
        async fn emit_lifecycle(
            &self,
            event: LifecycleEvent,
            ctx: RuntimeLifecycleContext,
        ) -> Result<(), RuntimePortError> {
            self.events
                .lock()
                .push((event.clone(), ctx.call().session_id().to_string()));
            if event == LifecycleEvent::SessionStart {
                let start = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
                if start == self.fail_start_at {
                    return Err(RuntimePortError::internal(
                        "injected lifecycle start failure",
                    ));
                }
            }
            Ok(())
        }
    }

    struct BlockingStartHooks {
        block_start_at: usize,
        starts: AtomicUsize,
        blocked: AtomicBool,
        entered: Notify,
        release: Semaphore,
        outcome: AtomicU8,
        events: Mutex<Vec<(LifecycleEvent, String)>>,
    }

    struct BlockingCustomEventExtension(Arc<BlockingCustomEventHandler>);

    struct BlockingCustomEventHandler {
        entered: AtomicBool,
        entered_sessions: Mutex<Vec<SessionId>>,
        entered_notify: Notify,
        release: Semaphore,
    }

    impl BlockingCustomEventHandler {
        fn new() -> Self {
            Self {
                entered: AtomicBool::new(false),
                entered_sessions: Mutex::new(Vec::new()),
                entered_notify: Notify::new(),
                release: Semaphore::new(0),
            }
        }

        async fn wait_until_entered(&self) {
            loop {
                let notified = self.entered_notify.notified();
                if self.entered.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        }

        async fn wait_until_entered_count(&self, count: usize) {
            loop {
                let notified = self.entered_notify.notified();
                if self.entered_sessions.lock().len() >= count {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait::async_trait]
    impl Extension for BlockingCustomEventExtension {
        fn manifest(&self) -> ExtensionManifest {
            manifest("blocking-custom-event")
                .version("test")
                .capability(ExtensionCapability::ConsumeCustomEvents)
                .build()
        }

        fn register(&self, registrar: &mut Registrar) {
            registrar.on_custom_event(
                CustomEventSubscription::from_extension("producer", "job.completed"),
                0,
                Arc::clone(&self.0) as Arc<dyn CustomEventHandler>,
            );
        }
    }

    #[async_trait::async_trait]
    impl CustomEventHandler for BlockingCustomEventHandler {
        async fn handle(
            &self,
            ctx: CustomEventContext,
        ) -> Result<CustomEventDisposition, ExtensionError> {
            self.entered_sessions.lock().push(ctx.session_id().clone());
            self.entered.store(true, Ordering::Release);
            self.entered_notify.notify_waiters();
            self.release.acquire().await.unwrap().forget();
            Ok(CustomEventDisposition::Ack)
        }
    }

    impl BlockingStartHooks {
        fn new(block_start_at: usize) -> Self {
            Self {
                block_start_at,
                starts: AtomicUsize::new(0),
                blocked: AtomicBool::new(false),
                entered: Notify::new(),
                release: Semaphore::new(0),
                outcome: AtomicU8::new(0),
                events: Mutex::new(Vec::new()),
            }
        }

        async fn wait_until_blocked(&self) {
            loop {
                let notified = self.entered.notified();
                if self.blocked.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }

        fn release_with_failure(&self) {
            self.outcome.store(0, Ordering::SeqCst);
            self.release.add_permits(1);
        }

        fn release_success(&self) {
            self.outcome.store(1, Ordering::SeqCst);
            self.release.add_permits(1);
        }

        fn release_with_panic(&self) {
            self.outcome.store(2, Ordering::SeqCst);
            self.release.add_permits(1);
        }

        fn observed(&self, event: LifecycleEvent, session_id: &SessionId) -> bool {
            self.events
                .lock()
                .iter()
                .any(|(observed_event, observed_session_id)| {
                    observed_event == &event && observed_session_id == session_id.as_str()
                })
        }
    }

    #[async_trait::async_trait]
    impl TurnHooks for BlockingStartHooks {
        async fn emit_lifecycle(
            &self,
            event: LifecycleEvent,
            ctx: RuntimeLifecycleContext,
        ) -> Result<(), RuntimePortError> {
            self.events
                .lock()
                .push((event.clone(), ctx.call().session_id().to_string()));
            if event != LifecycleEvent::SessionStart {
                return Ok(());
            }

            let start = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            if start != self.block_start_at {
                return Ok(());
            }
            self.blocked.store(true, Ordering::SeqCst);
            self.entered.notify_waiters();
            self.release.acquire().await.unwrap().forget();
            match self.outcome.load(Ordering::SeqCst) {
                1 => Ok(()),
                2 => panic!("injected blocking lifecycle start panic"),
                _ => Err(RuntimePortError::internal(
                    "injected blocking lifecycle start failure",
                )),
            }
        }
    }

    #[derive(Default)]
    struct FailingAppendStore {
        inner: InMemoryEventStore,
        append_count: AtomicUsize,
        fail_append_at: AtomicUsize,
        sync_count: AtomicUsize,
        fail_sync_at: AtomicUsize,
        fail_next_delete: AtomicBool,
        block_next_read: AtomicBool,
        read_blocked: AtomicBool,
        read_entered: Notify,
        read_release: Notify,
        created_sessions: Mutex<Vec<SessionId>>,
        created_notify: Notify,
    }

    impl FailingAppendStore {
        fn fail_next_append(&self) {
            self.fail_append_at.store(
                self.append_count.load(Ordering::SeqCst) + 1,
                Ordering::SeqCst,
            );
        }

        fn fail_next_sync(&self) {
            self.fail_sync_after(1);
        }

        fn fail_sync_after(&self, offset: usize) {
            self.fail_sync_at.store(
                self.sync_count.load(Ordering::SeqCst) + offset,
                Ordering::SeqCst,
            );
        }

        fn fail_next_delete(&self) {
            self.fail_next_delete.store(true, Ordering::SeqCst);
        }

        fn block_next_read(&self) {
            self.block_next_read.store(true, Ordering::SeqCst);
        }

        async fn wait_until_read_blocked(&self) {
            loop {
                let notified = self.read_entered.notified();
                if self.read_blocked.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }

        fn release_read(&self) {
            self.read_release.notify_one();
        }

        fn created_sessions(&self) -> Vec<SessionId> {
            self.created_sessions.lock().clone()
        }

        async fn wait_for_created_sessions(&self, count: usize) {
            loop {
                let notified = self.created_notify.notified();
                if self.created_sessions.lock().len() >= count {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait::async_trait]
    impl EventReader for FailingAppendStore {
        async fn replay_events(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.inner.replay_events(session_id).await
        }

        async fn latest_cursor(
            &self,
            session_id: &SessionId,
        ) -> Result<Option<Cursor>, StorageError> {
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
    impl SessionReader for FailingAppendStore {
        async fn session_read_model(
            &self,
            session_id: &SessionId,
        ) -> Result<Arc<SessionReadModel>, StorageError> {
            if self.block_next_read.swap(false, Ordering::SeqCst) {
                self.read_blocked.store(true, Ordering::SeqCst);
                self.read_entered.notify_waiters();
                self.read_release.notified().await;
            }
            self.inner.session_read_model(session_id).await
        }

        async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
            self.inner.list_session_summaries().await
        }
    }

    #[async_trait::async_trait]
    impl SessionPathResolver for FailingAppendStore {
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
                .planned_session_store_dir(
                    session_id,
                    working_dir,
                    parent_session_id,
                    source_extension,
                )
                .await
        }
    }

    #[async_trait::async_trait]
    impl ToolResultArtifactStore for FailingAppendStore {
        async fn read_tool_result_artifact(
            &self,
            session_id: &SessionId,
            artifact_id: &str,
            byte_offset: usize,
            max_bytes: usize,
        ) -> Result<ToolResultArtifactSlice, StorageError> {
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
    impl SessionEventJournal for FailingAppendStore {
        async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
            let session_id = event.session_id.clone();
            let stored = self.inner.create_session(event).await?;
            self.created_sessions.lock().push(session_id);
            self.created_notify.notify_waiters();
            Ok(stored)
        }

        async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
            let append_number = self.append_count.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_append_at.load(Ordering::SeqCst) == append_number {
                return Err(StorageError::InvalidEvent(INJECTED_APPEND_ERROR.into()));
            }
            self.inner.append_event(event).await
        }

        async fn append_events(
            &self,
            events: Vec<DurableEvent>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            for _ in &events {
                let append_number = self.append_count.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_append_at.load(Ordering::SeqCst) == append_number {
                    return Err(StorageError::InvalidEvent(INJECTED_APPEND_ERROR.into()));
                }
            }
            self.inner.append_events(events).await
        }

        async fn append_events_and_sync(
            &self,
            events: Vec<DurableEvent>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            for _ in &events {
                let append_number = self.append_count.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_append_at.load(Ordering::SeqCst) == append_number {
                    return Err(StorageError::InvalidEvent(INJECTED_APPEND_ERROR.into()));
                }
            }
            let sync_number = self.sync_count.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_sync_at.load(Ordering::SeqCst) == sync_number {
                return Err(StorageError::InvalidEvent(
                    "injected event-lane release failure".into(),
                ));
            }
            self.inner.append_events_and_sync(events).await
        }

        async fn sync_durable_events(&self, session_id: &SessionId) -> Result<(), StorageError> {
            let sync_number = self.sync_count.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_sync_at.load(Ordering::SeqCst) == sync_number {
                return Err(StorageError::InvalidEvent(
                    "injected event-lane release failure".into(),
                ));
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
    impl astrcode_storage::SessionBlobStore for FailingAppendStore {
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
    impl SessionStore for FailingAppendStore {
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
            if self.fail_next_delete.swap(false, Ordering::SeqCst) {
                return Err(StorageError::InvalidEvent(
                    "injected creation compensation delete failure".into(),
                ));
            }
            self.inner.delete_session(session_id).await
        }

        async fn write_compact_snapshot(
            &self,
            session_id: &SessionId,
            snapshot: CompactSnapshotInput,
        ) -> Result<Option<String>, StorageError> {
            self.inner
                .write_compact_snapshot(session_id, snapshot)
                .await
        }
    }

    #[derive(Default)]
    struct RecordingCleanup(Mutex<Vec<SessionId>>);

    impl SessionResourceCleanup for RecordingCleanup {
        fn cleanup(&self, session_id: &SessionId) {
            self.0.lock().push(session_id.clone());
        }
    }

    fn assert_runtime_was_released(
        services: &SessionRuntimeServices,
        store: Arc<dyn SessionStore>,
        session_id: &SessionId,
    ) {
        let replacement = Arc::new(SessionRuntimeState::new(session_id.clone(), store));
        let stored = services
            .session_resources()
            .resources_for(session_id, || Arc::clone(&replacement));
        assert!(
            Arc::ptr_eq(&stored, &replacement),
            "failed creation must release its runtime resource"
        );
        services.session_resources().cleanup(session_id);
    }

    fn assert_runtime_was_preserved(
        services: &SessionRuntimeServices,
        store: Arc<dyn SessionStore>,
        session_id: &SessionId,
    ) {
        let replacement = Arc::new(SessionRuntimeState::new(session_id.clone(), store));
        let stored = services
            .session_resources()
            .resources_for(session_id, || Arc::clone(&replacement));
        assert!(
            !Arc::ptr_eq(&stored, &replacement),
            "failed compensation must preserve the recoverable runtime resource"
        );
    }

    async fn create_root_session(
        store: Arc<dyn SessionStore>,
        runtime_services: Arc<SessionRuntimeServices>,
    ) -> Session {
        let session_id = astrcode_core::types::new_session_id();
        Session::create_with_params(SessionCreateParams {
            working_dir: ".".into(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime: Arc::new(SessionRuntimeState::new(session_id, store)),
            runtime_services,
        })
        .await
        .unwrap()
    }

    async fn assert_task_waits_for_creation<T>(task: &mut tokio::task::JoinHandle<T>) {
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut *task)
                .await
                .is_err(),
            "open must wait while session creation is in progress"
        );
    }

    #[tokio::test]
    async fn transition_gate_blocks_open_until_close_finishes() {
        let transitions = Arc::new(SessionTransitions::default());
        let session_id = SessionId::new("session-closing");

        let TransitionStart::Started(pending) = transitions.begin(&session_id) else {
            panic!("close should acquire the transition");
        };

        let TransitionStart::Waiting(waiting) = transitions.begin(&session_id) else {
            panic!("open should wait while the session is closing");
        };
        assert!(Arc::ptr_eq(&pending, &waiting));

        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let task_release = Arc::clone(&release);
        let closing = SessionTransitionGuard::new(
            Arc::clone(&transitions),
            session_id.clone(),
            Arc::clone(&pending),
        );
        let detached = tokio::spawn(async move {
            task_release.acquire().await.unwrap().forget();
            drop(closing);
        });
        drop(detached);
        assert!(matches!(
            transitions.begin(&session_id),
            TransitionStart::Waiting(_)
        ));

        release.add_permits(1);
        waiting.wait().await;

        let TransitionStart::Started(pending) = transitions.begin(&session_id) else {
            panic!("completed close should release the transition");
        };
        transitions.complete(&session_id, &pending);
    }

    #[tokio::test]
    async fn failed_creation_steps_discard_session_resources() {
        let missing_store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let missing_services = test_runtime_services();
        let missing_manager = SessionManager::new(
            Arc::clone(&missing_store),
            Arc::clone(&missing_services),
            Vec::new(),
        );
        let missing_id = SessionId::new("missing-session");
        let shared_runtime = missing_manager.runtime_for(&missing_id);
        assert!(missing_manager.open(missing_id.clone()).await.is_err());
        assert!(Arc::ptr_eq(
            &shared_runtime,
            &missing_manager.runtime_for(&missing_id)
        ));
        drop(shared_runtime);
        assert!(missing_manager.open(missing_id.clone()).await.is_err());
        assert_runtime_was_released(
            missing_services.as_ref(),
            Arc::clone(&missing_store),
            &missing_id,
        );

        let root_store = Arc::new(FailingAppendStore::default());
        let root_store_port: Arc<dyn SessionStore> = root_store.clone();
        let root_hooks = Arc::new(FailingStartHooks::new(1));
        let root_hooks_port: Arc<dyn TurnHooks> = root_hooks.clone();
        let root_services = test_runtime_services_with_hooks(root_hooks_port);
        let root_cleanup = Arc::new(RecordingCleanup::default());
        let root_cleanup_port: Arc<dyn SessionResourceCleanup> = root_cleanup.clone();
        let root_manager = SessionManager::new(
            Arc::clone(&root_store_port),
            Arc::clone(&root_services),
            vec![root_cleanup_port],
        );
        let mut root_events = root_manager.event_bus().subscribe_all_notifications();

        let root_error = match root_manager.create(".").await {
            Ok(_) => panic!("root lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            root_error
                .to_string()
                .contains("injected lifecycle start failure")
        );
        let root_id = root_store.created_sessions()[0].clone();
        assert!(root_store.list_sessions().await.unwrap().is_empty());
        assert!(root_hooks.observed(LifecycleEvent::SessionStart, &root_id));
        assert!(root_hooks.observed(LifecycleEvent::SessionShutdown, &root_id));
        assert!(
            root_events.try_recv().is_err(),
            "failed creation must not publish buffered session events"
        );
        assert_runtime_was_released(
            root_services.as_ref(),
            Arc::clone(&root_store_port),
            &root_id,
        );
        assert_eq!(*root_cleanup.0.lock(), vec![root_id]);

        let root_sync_store = Arc::new(FailingAppendStore::default());
        let root_sync_store_port: Arc<dyn SessionStore> = root_sync_store.clone();
        let root_sync_services = test_runtime_services();
        let root_sync_cleanup = Arc::new(RecordingCleanup::default());
        let root_sync_cleanup_port: Arc<dyn SessionResourceCleanup> = root_sync_cleanup.clone();
        let root_sync_manager = SessionManager::new(
            Arc::clone(&root_sync_store_port),
            Arc::clone(&root_sync_services),
            vec![root_sync_cleanup_port],
        );
        root_sync_store.fail_next_sync();
        let root_sync_error = match root_sync_manager.create(".").await {
            Ok(_) => panic!("root creation must not commit before its event log is synced"),
            Err(error) => error,
        };
        assert!(
            root_sync_error
                .to_string()
                .contains("injected event-lane release failure")
        );
        let root_sync_id = root_sync_store.created_sessions()[0].clone();
        assert!(root_sync_store.list_sessions().await.unwrap().is_empty());
        assert_runtime_was_released(
            root_sync_services.as_ref(),
            Arc::clone(&root_sync_store_port),
            &root_sync_id,
        );
        assert_eq!(*root_sync_cleanup.0.lock(), vec![root_sync_id]);

        let child_store = Arc::new(FailingAppendStore::default());
        let child_store_port: Arc<dyn SessionStore> = child_store.clone();
        let child_services = test_runtime_services();
        let parent =
            create_root_session(Arc::clone(&child_store_port), Arc::clone(&child_services)).await;
        let parent_id = parent.id().clone();

        child_store.fail_next_append();
        let child_error = match parent
            .spawn_child(SpawnChildParams {
                working_dir: ".".into(),
                model_id: "mock-model".into(),
                model_override: None,
                agent_name: "worker".into(),
                task: "test compensation".into(),
                extra_system_prompt: None,
                tool_selection: None,
                source_extension: None,
                tool_call_id: Some(ToolCallId::new("call-compensation")),
                initial_system_prompt: None,
                fork_seed: None,
            })
            .await
        {
            Ok(_) => panic!("parent link append must fail"),
            Err(error) => error,
        };
        assert!(child_error.to_string().contains(INJECTED_APPEND_ERROR));
        let child_id = child_store.created_sessions()[1].clone();
        assert_eq!(
            child_store.list_sessions().await.unwrap(),
            vec![parent_id.clone()]
        );
        assert!(parent.read_model().await.unwrap().agent_sessions.is_empty());
        assert_runtime_was_released(
            child_services.as_ref(),
            Arc::clone(&child_store_port),
            &child_id,
        );

        child_store.fail_sync_after(2);
        let child_sync_error = match parent
            .spawn_child(SpawnChildParams {
                working_dir: ".".into(),
                model_id: "mock-model".into(),
                model_override: None,
                agent_name: "worker".into(),
                task: "test parent link sync compensation".into(),
                extra_system_prompt: None,
                tool_selection: None,
                source_extension: None,
                tool_call_id: Some(ToolCallId::new("call-sync-compensation")),
                initial_system_prompt: None,
                fork_seed: None,
            })
            .await
        {
            Ok(_) => panic!("parent link sync must fail"),
            Err(error) => error,
        };
        assert!(
            child_sync_error
                .to_string()
                .contains("injected event-lane release failure")
        );
        let sync_child_id = child_store.created_sessions()[2].clone();
        assert_eq!(
            child_store.list_sessions().await.unwrap(),
            vec![parent_id.clone()]
        );
        let parent_model = parent.read_model().await.unwrap();
        let failed_link = parent_model
            .agent_sessions
            .iter()
            .find(|link| link.child_session_id == sync_child_id)
            .expect("parent link must be compensated with a terminal state");
        assert_eq!(failed_link.status, AgentSessionStatus::Failed);
        assert_runtime_was_released(
            child_services.as_ref(),
            Arc::clone(&child_store_port),
            &sync_child_id,
        );

        let child_lifecycle_store = Arc::new(FailingAppendStore::default());
        let child_lifecycle_store_port: Arc<dyn SessionStore> = child_lifecycle_store.clone();
        let child_lifecycle_hooks = Arc::new(FailingStartHooks::new(1));
        let child_lifecycle_hooks_port: Arc<dyn TurnHooks> = child_lifecycle_hooks.clone();
        let child_lifecycle_services = test_runtime_services_with_hooks(child_lifecycle_hooks_port);
        let lifecycle_parent = create_root_session(
            Arc::clone(&child_lifecycle_store_port),
            Arc::clone(&child_lifecycle_services),
        )
        .await;
        let lifecycle_parent_id = lifecycle_parent.id().clone();

        let lifecycle_error = match lifecycle_parent
            .spawn_child(SpawnChildParams {
                working_dir: ".".into(),
                model_id: "mock-model".into(),
                model_override: None,
                agent_name: "worker".into(),
                task: "test lifecycle compensation".into(),
                extra_system_prompt: None,
                tool_selection: None,
                source_extension: None,
                tool_call_id: Some(ToolCallId::new("call-lifecycle-compensation")),
                initial_system_prompt: None,
                fork_seed: None,
            })
            .await
        {
            Ok(_) => panic!("child lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            lifecycle_error
                .to_string()
                .contains("injected lifecycle start failure")
        );
        let lifecycle_child_id = child_lifecycle_store.created_sessions()[1].clone();
        assert_eq!(
            child_lifecycle_store.list_sessions().await.unwrap(),
            vec![lifecycle_parent_id]
        );
        assert!(
            lifecycle_parent
                .read_model()
                .await
                .unwrap()
                .agent_sessions
                .is_empty(),
            "a child is linked only after lifecycle initialization succeeds"
        );
        assert!(child_lifecycle_hooks.observed(LifecycleEvent::SessionStart, &lifecycle_child_id));
        assert!(
            child_lifecycle_hooks.observed(LifecycleEvent::SessionShutdown, &lifecycle_child_id)
        );
        assert_runtime_was_released(
            child_lifecycle_services.as_ref(),
            Arc::clone(&child_lifecycle_store_port),
            &lifecycle_child_id,
        );

        let fork_store = Arc::new(FailingAppendStore::default());
        let fork_store_port: Arc<dyn SessionStore> = fork_store.clone();
        let fork_services = test_runtime_services();
        let external_cleanup = Arc::new(RecordingCleanup::default());
        let cleanup_port: Arc<dyn SessionResourceCleanup> = external_cleanup.clone();
        let manager = SessionManager::new(
            Arc::clone(&fork_store_port),
            Arc::clone(&fork_services),
            vec![cleanup_port],
        );
        let source = manager.create(".").await.unwrap();

        fork_store.fail_next_append();
        let fork_error = match manager.fork(source.id(), None, None).await {
            Ok(_) => panic!("fork link append must fail"),
            Err(error) => error,
        };
        assert!(fork_error.to_string().contains(INJECTED_APPEND_ERROR));
        let fork_id = fork_store.created_sessions()[1].clone();
        assert_eq!(
            fork_store.list_sessions().await.unwrap(),
            vec![source.id().clone()]
        );
        assert_runtime_was_released(
            fork_services.as_ref(),
            Arc::clone(&fork_store_port),
            &fork_id,
        );
        assert_eq!(*external_cleanup.0.lock(), vec![fork_id]);

        let fork_lifecycle_store = Arc::new(FailingAppendStore::default());
        let fork_lifecycle_store_port: Arc<dyn SessionStore> = fork_lifecycle_store.clone();
        let fork_lifecycle_hooks = Arc::new(FailingStartHooks::new(2));
        let fork_lifecycle_hooks_port: Arc<dyn TurnHooks> = fork_lifecycle_hooks.clone();
        let fork_lifecycle_services = test_runtime_services_with_hooks(fork_lifecycle_hooks_port);
        let fork_lifecycle_cleanup = Arc::new(RecordingCleanup::default());
        let fork_lifecycle_cleanup_port: Arc<dyn SessionResourceCleanup> =
            fork_lifecycle_cleanup.clone();
        let lifecycle_manager = SessionManager::new(
            Arc::clone(&fork_lifecycle_store_port),
            Arc::clone(&fork_lifecycle_services),
            vec![fork_lifecycle_cleanup_port],
        );
        let lifecycle_source = lifecycle_manager.create(".").await.unwrap();

        let lifecycle_fork_error = match lifecycle_manager
            .fork(lifecycle_source.id(), None, None)
            .await
        {
            Ok(_) => panic!("fork lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            lifecycle_fork_error
                .to_string()
                .contains("injected lifecycle start failure")
        );
        let lifecycle_fork_id = fork_lifecycle_store.created_sessions()[1].clone();
        assert_eq!(
            fork_lifecycle_store.list_sessions().await.unwrap(),
            vec![lifecycle_source.id().clone()]
        );
        assert!(fork_lifecycle_hooks.observed(LifecycleEvent::SessionStart, lifecycle_source.id()));
        assert!(fork_lifecycle_hooks.observed(LifecycleEvent::SessionStart, &lifecycle_fork_id));
        assert!(fork_lifecycle_hooks.observed(LifecycleEvent::SessionShutdown, &lifecycle_fork_id));
        assert_runtime_was_released(
            fork_lifecycle_services.as_ref(),
            Arc::clone(&fork_lifecycle_store_port),
            &lifecycle_fork_id,
        );
        assert_eq!(*fork_lifecycle_cleanup.0.lock(), vec![lifecycle_fork_id]);

        let close_store = Arc::new(FailingAppendStore::default());
        let close_store_port: Arc<dyn SessionStore> = close_store.clone();
        let close_services = test_runtime_services();
        let close_cleanup = Arc::new(RecordingCleanup::default());
        let close_cleanup_port: Arc<dyn SessionResourceCleanup> = close_cleanup.clone();
        let close_manager = SessionManager::new(
            Arc::clone(&close_store_port),
            Arc::clone(&close_services),
            vec![close_cleanup_port],
        );
        let close_session = close_manager.create(".").await.unwrap();
        let close_session_id = close_session.id().clone();

        close_store.fail_next_sync();
        let close_error = close_manager.delete(&close_session_id).await.unwrap_err();
        assert!(
            close_error
                .to_string()
                .contains("injected event-lane release failure")
        );
        assert_eq!(
            close_store.list_sessions().await.unwrap(),
            vec![close_session_id.clone()]
        );
        assert!(close_cleanup.0.lock().is_empty());
        assert_runtime_was_preserved(
            close_services.as_ref(),
            Arc::clone(&close_store_port),
            &close_session_id,
        );
        close_session
            .emit_durable(
                None,
                DurableEventPayload::CustomEvent(CustomEventData {
                    extension_id: "producer".into(),
                    event_type: "close.recovered".into(),
                    schema_version: 1,
                    audience: astrcode_core::event::CustomEventAudience::Session,
                    causation_id: None,
                    cascade_depth: 0,
                    payload: serde_json::json!({}),
                }),
            )
            .await
            .expect("a failed close must reactivate event publication");
    }

    #[tokio::test]
    async fn delete_waits_for_custom_event_delivery_before_removing_storage() {
        let store = Arc::new(InMemoryEventStore::new());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            test_runtime_services(),
            vec![],
        ));
        let handler = Arc::new(BlockingCustomEventHandler::new());
        let runner = extension_runner_with_extensions(
            Duration::from_secs(1),
            None,
            vec![Arc::new(BlockingCustomEventExtension(Arc::clone(&handler)))],
        )
        .await
        .unwrap();
        manager.bind_custom_event_runner(Arc::clone(&runner));

        let session_id = manager.create(".").await.unwrap().id().clone();
        let event = store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::CustomEvent(CustomEventData {
                    extension_id: "producer".into(),
                    event_type: "job.completed".into(),
                    schema_version: 1,
                    audience: astrcode_core::event::CustomEventAudience::Session,
                    causation_id: None,
                    cascade_depth: 0,
                    payload: serde_json::json!({"jobId": "blocked"}),
                }),
            ))
            .await
            .unwrap();
        assert!(runner.observe_custom_event(
            Arc::new(Event::from(event)),
            manager.custom_event_session(&session_id),
        ));
        handler.wait_until_entered().await;

        let deleting_manager = Arc::clone(&manager);
        let deleting_session_id = session_id.clone();
        let delete =
            tokio::spawn(async move { deleting_manager.delete(&deleting_session_id).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!delete.is_finished());
        assert!(store.latest_cursor(&session_id).await.is_ok());

        handler.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(1), delete)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            store.latest_cursor(&session_id).await,
            Err(StorageError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn replay_custom_events_includes_nested_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(filesystem_session_repository(temp.path().join("projects")));
        let store_port: Arc<dyn SessionStore> = store.clone();
        let services = test_runtime_services();
        let root = create_root_session(Arc::clone(&store_port), Arc::clone(&services)).await;
        let child = root
            .spawn_child(SpawnChildParams {
                working_dir: ".".into(),
                model_id: "mock-model".into(),
                model_override: None,
                agent_name: "worker".into(),
                task: "replay nested custom events".into(),
                extra_system_prompt: None,
                tool_selection: None,
                source_extension: Some("test-extension".into()),
                tool_call_id: Some(ToolCallId::new("nested-replay")),
                initial_system_prompt: None,
                fork_seed: None,
            })
            .await
            .unwrap();
        for session in [&root, &child] {
            session
                .emit_durable(
                    None,
                    DurableEventPayload::CustomEvent(CustomEventData {
                        extension_id: "producer".into(),
                        event_type: "job.completed".into(),
                        schema_version: 1,
                        audience: astrcode_core::event::CustomEventAudience::Session,
                        causation_id: None,
                        cascade_depth: 0,
                        payload: serde_json::json!({}),
                    }),
                )
                .await
                .unwrap();
        }

        let manager = SessionManager::new(Arc::clone(&store_port), services, vec![]);
        let handler = Arc::new(BlockingCustomEventHandler::new());
        handler.release.add_permits(2);
        let runner = extension_runner_with_extensions(
            Duration::from_secs(1),
            None,
            vec![Arc::new(BlockingCustomEventExtension(Arc::clone(&handler)))],
        )
        .await
        .unwrap();

        manager.replay_custom_events(&runner).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), handler.wait_until_entered_count(2))
            .await
            .unwrap();
        let mut entered = handler.entered_sessions.lock().clone();
        entered.sort();
        let mut expected = vec![root.id().clone(), child.id().clone()];
        expected.sort();
        assert_eq!(entered, expected);
    }

    #[tokio::test]
    async fn operation_admission_retries_exact_uncertain_sync_once_before_publish() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(filesystem_session_repository(temp.path().join("projects")));
        let store_port: Arc<dyn SessionStore> = store.clone();
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            test_runtime_services(),
            vec![],
        ));
        let session_id = manager.create("/workspace").await.unwrap().id().clone();
        fail_next_durable_sync(&store, &session_id).await.unwrap();
        let error = store
            .append_events_and_sync(vec![DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: astrcode_core::types::new_message_id(),
                    text: "pending".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            )])
            .await
            .unwrap_err();
        let pending_seq = error.uncertain_through_seq().unwrap();
        let scheduler = crate::turn_scheduler::TurnScheduler::new(Arc::clone(&manager));
        let mut published = manager
            .event_bus()
            .subscribe_conversation_events(&session_id);

        fail_next_durable_sync(&store, &session_id).await.unwrap();
        assert!(matches!(
            scheduler.begin_session_operation(&session_id).await,
            Err(crate::turn_scheduler::TurnScheduleError::SessionManager(
                SessionManagerError::Session(SessionError::EventPublish(
                    astrcode_session::SessionEventPublishError::Storage(error)
                ))
            )) if error.uncertain_through_seq() == Some(pending_seq)
        ));
        assert_eq!(
            store
                .session_read_model(&session_id)
                .await
                .unwrap()
                .stats
                .last_seq,
            pending_seq - 1
        );
        assert!(published.try_recv().is_err());

        assert!(scheduler.begin_session_operation(&session_id).await.is_ok());
        let event = published.recv().await.unwrap();
        assert_eq!(event.seq, Some(pending_seq));
        assert!(matches!(
            event.payload,
            astrcode_core::event::EventPayload::Durable(DurableEventPayload::UserMessage { .. })
        ));
        assert!(scheduler.begin_session_operation(&session_id).await.is_ok());
        assert!(published.try_recv().is_err());
    }

    #[tokio::test]
    async fn shutdown_rejects_fork_that_has_not_registered_its_creation_owner() {
        let store = Arc::new(FailingAppendStore::default());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            test_runtime_services(),
            vec![],
        ));
        let source_id = manager.create(".").await.unwrap().id().clone();
        store.block_next_read();

        let fork_manager = Arc::clone(&manager);
        let fork_source_id = source_id.clone();
        let fork =
            tokio::spawn(async move { fork_manager.fork(&fork_source_id, None, None).await });
        store.wait_until_read_blocked().await;
        manager.owned_tasks.close_and_wait().await;
        store.release_read();

        let error = match fork.await.unwrap() {
            Ok(_) => panic!("fork must not start after the creation gate closes"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("session manager is shutting down")
        );
        assert_eq!(store.list_sessions().await.unwrap(), vec![source_id]);
    }

    #[tokio::test]
    async fn aborted_creation_callers_leave_no_partial_root_fork_or_child() {
        let root_store = Arc::new(FailingAppendStore::default());
        let root_store_port: Arc<dyn SessionStore> = root_store.clone();
        let root_hooks = Arc::new(BlockingStartHooks::new(1));
        let root_services = test_runtime_services_with_hooks(root_hooks.clone());
        let root_manager = Arc::new(SessionManager::new(
            Arc::clone(&root_store_port),
            root_services,
            vec![],
        ));
        let create_manager = Arc::clone(&root_manager);
        let root_caller = tokio::spawn(async move { create_manager.create(".").await });
        root_hooks.wait_until_blocked().await;
        root_store.wait_for_created_sessions(1).await;
        let root_id = root_store.created_sessions()[0].clone();
        root_caller.abort();
        assert!(matches!(
            root_caller.await,
            Err(error) if error.is_cancelled()
        ));
        root_hooks.release_success();
        root_manager.owned_tasks.close_and_wait().await;
        assert!(root_manager.open(root_id.clone()).await.is_ok());
        assert_eq!(root_store.list_sessions().await.unwrap(), vec![root_id]);

        let fork_store = Arc::new(FailingAppendStore::default());
        let fork_store_port: Arc<dyn SessionStore> = fork_store.clone();
        let fork_hooks = Arc::new(BlockingStartHooks::new(2));
        let fork_services = test_runtime_services_with_hooks(fork_hooks.clone());
        let fork_manager = Arc::new(SessionManager::new(
            Arc::clone(&fork_store_port),
            fork_services,
            vec![],
        ));
        let source = fork_manager.create(".").await.unwrap();
        let source_id = source.id().clone();
        let caller_manager = Arc::clone(&fork_manager);
        let caller_source_id = source_id.clone();
        let fork_caller =
            tokio::spawn(async move { caller_manager.fork(&caller_source_id, None, None).await });
        fork_hooks.wait_until_blocked().await;
        fork_store.wait_for_created_sessions(2).await;
        let fork_id = fork_store.created_sessions()[1].clone();
        fork_caller.abort();
        assert!(matches!(
            fork_caller.await,
            Err(error) if error.is_cancelled()
        ));
        fork_hooks.release_with_failure();
        fork_manager.owned_tasks.close_and_wait().await;
        assert_eq!(fork_store.list_sessions().await.unwrap(), vec![source_id]);
        assert!(fork_hooks.observed(LifecycleEvent::SessionShutdown, &fork_id));

        let child_store = Arc::new(FailingAppendStore::default());
        let child_store_port: Arc<dyn SessionStore> = child_store.clone();
        let child_hooks = Arc::new(BlockingStartHooks::new(1));
        let child_services = test_runtime_services_with_hooks(child_hooks.clone());
        let child_manager = Arc::new(SessionManager::new(
            Arc::clone(&child_store_port),
            Arc::clone(&child_services),
            vec![],
        ));
        let parent = create_root_session(Arc::clone(&child_store_port), child_services).await;
        let parent_id = parent.id().clone();
        let child_parent = parent.clone();
        let child_owner = child_manager
            .spawn_creation_task(async move {
                child_parent
                    .spawn_child(SpawnChildParams {
                        working_dir: ".".into(),
                        model_id: "mock-model".into(),
                        model_override: None,
                        agent_name: "worker".into(),
                        task: "panic during lifecycle initialization".into(),
                        extra_system_prompt: None,
                        tool_selection: None,
                        source_extension: None,
                        tool_call_id: Some(ToolCallId::new("call-aborted-child")),
                        initial_system_prompt: None,
                        fork_seed: None,
                    })
                    .await
            })
            .unwrap();
        let child_caller = tokio::spawn(child_owner);
        child_hooks.wait_until_blocked().await;
        child_store.wait_for_created_sessions(2).await;
        let child_id = child_store.created_sessions()[1].clone();
        child_caller.abort();
        assert!(matches!(
            child_caller.await,
            Err(error) if error.is_cancelled()
        ));
        child_hooks.release_with_panic();
        child_manager.owned_tasks.close_and_wait().await;
        assert_eq!(child_store.list_sessions().await.unwrap(), vec![parent_id]);
        assert!(parent.read_model().await.unwrap().agent_sessions.is_empty());
        assert!(child_hooks.observed(LifecycleEvent::SessionShutdown, &child_id));
    }

    #[tokio::test]
    async fn concurrent_open_waits_for_root_fork_and_child_initialization() {
        let root_store = Arc::new(FailingAppendStore::default());
        let root_store_port: Arc<dyn SessionStore> = root_store.clone();
        let root_hooks = Arc::new(BlockingStartHooks::new(1));
        let root_hooks_port: Arc<dyn TurnHooks> = root_hooks.clone();
        let root_services = test_runtime_services_with_hooks(root_hooks_port);
        let root_manager = Arc::new(SessionManager::new(
            Arc::clone(&root_store_port),
            Arc::clone(&root_services),
            vec![],
        ));
        let create_manager = Arc::clone(&root_manager);
        let create_task = tokio::spawn(async move { create_manager.create(".").await });
        root_hooks.wait_until_blocked().await;
        root_store.wait_for_created_sessions(1).await;
        let root_id = root_store.created_sessions()[0].clone();
        let open_manager = Arc::clone(&root_manager);
        let open_root_id = root_id.clone();
        let mut open_task = tokio::spawn(async move { open_manager.open(open_root_id).await });
        assert_task_waits_for_creation(&mut open_task).await;

        root_store.fail_next_delete();
        root_hooks.release_with_failure();
        let create_error = match create_task.await.unwrap() {
            Ok(_) => panic!("root lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            create_error
                .to_string()
                .contains("injected blocking lifecycle start failure")
        );
        let open_error = match open_task.await.unwrap() {
            Ok(_) => panic!("open must not resume a failed root creation"),
            Err(error) => error,
        };
        assert!(
            open_error
                .to_string()
                .contains("session creation failed before lifecycle initialization committed")
        );
        assert!(!root_hooks.observed(LifecycleEvent::SessionResume, &root_id));
        assert_eq!(
            root_store.list_sessions().await.unwrap(),
            vec![root_id.clone()]
        );
        assert_runtime_was_preserved(
            root_services.as_ref(),
            Arc::clone(&root_store_port),
            &root_id,
        );
        let repeated_open_error = match root_manager.open(root_id.clone()).await {
            Ok(_) => panic!("failed creation tombstone must reject later opens"),
            Err(error) => error,
        };
        assert!(
            repeated_open_error
                .to_string()
                .contains("session creation failed before lifecycle initialization committed")
        );
        assert!(!root_hooks.observed(LifecycleEvent::SessionResume, &root_id));

        let fork_store = Arc::new(FailingAppendStore::default());
        let fork_store_port: Arc<dyn SessionStore> = fork_store.clone();
        let fork_hooks = Arc::new(BlockingStartHooks::new(2));
        let fork_hooks_port: Arc<dyn TurnHooks> = fork_hooks.clone();
        let fork_services = test_runtime_services_with_hooks(fork_hooks_port);
        let fork_manager = Arc::new(SessionManager::new(
            Arc::clone(&fork_store_port),
            Arc::clone(&fork_services),
            vec![],
        ));
        let source = fork_manager.create(".").await.unwrap();
        let source_id = source.id().clone();
        let create_fork_manager = Arc::clone(&fork_manager);
        let create_fork_source_id = source_id.clone();
        let fork_task = tokio::spawn(async move {
            create_fork_manager
                .fork(&create_fork_source_id, None, None)
                .await
        });
        fork_hooks.wait_until_blocked().await;
        fork_store.wait_for_created_sessions(2).await;
        let fork_id = fork_store.created_sessions()[1].clone();
        let open_fork_manager = Arc::clone(&fork_manager);
        let open_fork_id = fork_id.clone();
        let mut open_fork_task =
            tokio::spawn(async move { open_fork_manager.open(open_fork_id).await });
        assert_task_waits_for_creation(&mut open_fork_task).await;

        fork_hooks.release_with_failure();
        let fork_error = match fork_task.await.unwrap() {
            Ok(_) => panic!("fork lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            fork_error
                .to_string()
                .contains("injected blocking lifecycle start failure")
        );
        let open_fork_error = match open_fork_task.await.unwrap() {
            Ok(_) => panic!("open must not resume a failed fork creation"),
            Err(error) => error,
        };
        assert!(
            open_fork_error
                .to_string()
                .contains("session creation failed before lifecycle initialization committed")
        );
        assert!(!fork_hooks.observed(LifecycleEvent::SessionResume, &fork_id));

        let child_store = Arc::new(FailingAppendStore::default());
        let child_store_port: Arc<dyn SessionStore> = child_store.clone();
        let child_hooks = Arc::new(BlockingStartHooks::new(1));
        let child_hooks_port: Arc<dyn TurnHooks> = child_hooks.clone();
        let child_services = test_runtime_services_with_hooks(child_hooks_port);
        let child_manager = Arc::new(SessionManager::new(
            Arc::clone(&child_store_port),
            Arc::clone(&child_services),
            vec![],
        ));
        let parent =
            create_root_session(Arc::clone(&child_store_port), Arc::clone(&child_services)).await;
        let child_parent = parent.clone();
        let child_task = tokio::spawn(async move {
            child_parent
                .spawn_child(SpawnChildParams {
                    working_dir: ".".into(),
                    model_id: "mock-model".into(),
                    model_override: None,
                    agent_name: "worker".into(),
                    task: "block lifecycle initialization".into(),
                    extra_system_prompt: None,
                    tool_selection: None,
                    source_extension: None,
                    tool_call_id: Some(ToolCallId::new("call-blocked-child")),
                    initial_system_prompt: None,
                    fork_seed: None,
                })
                .await
        });
        child_hooks.wait_until_blocked().await;
        child_store.wait_for_created_sessions(2).await;
        let child_id = child_store.created_sessions()[1].clone();
        let open_child_manager = Arc::clone(&child_manager);
        let open_child_id = child_id.clone();
        let mut open_child_task =
            tokio::spawn(async move { open_child_manager.open(open_child_id).await });
        assert_task_waits_for_creation(&mut open_child_task).await;

        child_hooks.release_with_failure();
        let child_error = match child_task.await.unwrap() {
            Ok(_) => panic!("child lifecycle start must fail"),
            Err(error) => error,
        };
        assert!(
            child_error
                .to_string()
                .contains("injected blocking lifecycle start failure")
        );
        let open_child_error = match open_child_task.await.unwrap() {
            Ok(_) => panic!("open must not resume a failed child creation"),
            Err(error) => error,
        };
        assert!(
            open_child_error
                .to_string()
                .contains("session creation failed before lifecycle initialization committed")
        );
        assert!(!child_hooks.observed(LifecycleEvent::SessionResume, &child_id));
        assert!(parent.read_model().await.unwrap().agent_sessions.is_empty());
    }

    #[tokio::test]
    async fn fork_preserves_source_session_tool_selection() {
        let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let services = test_runtime_services();
        let manager = Arc::new(SessionManager::new(store, services, vec![]));
        let expected_selection = SessionToolSelection::Only {
            names: vec!["read".into(), "write".into()],
        };

        let source = manager
            .create_with_tool_selection(".", Some(&expected_selection))
            .await
            .unwrap();
        let forked = manager.fork(source.id(), None, None).await.unwrap();
        let forked_model = manager.read_model(forked.id()).await.unwrap();

        assert_eq!(forked_model.identity.tool_selection, expected_selection);
    }

    #[tokio::test]
    async fn bind_custom_event_runner_keeps_weak_runner_reference_in_event_bus() {
        let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let manager = Arc::new(SessionManager::new(store, test_runtime_services(), vec![]));
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));

        manager.bind_custom_event_runner(Arc::clone(&runner));
        assert_eq!(
            Arc::strong_count(&runner),
            1,
            "event bus observer must not retain a strong Arc<ExtensionRunner>"
        );
    }

    #[tokio::test]
    async fn bind_custom_event_runner_does_not_register_duplicate_observers() {
        let store = Arc::new(InMemoryEventStore::new());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            test_runtime_services(),
            vec![],
        ));
        let handler = Arc::new(BlockingCustomEventHandler::new());
        handler.release.add_permits(4);
        let runner = extension_runner_with_extensions(
            Duration::from_secs(1),
            None,
            vec![Arc::new(BlockingCustomEventExtension(Arc::clone(&handler)))],
        )
        .await
        .unwrap();

        manager.bind_custom_event_runner(Arc::clone(&runner));
        manager.bind_custom_event_runner(Arc::clone(&runner));

        let session = manager.create(".").await.unwrap();
        session
            .emit_durable(
                None,
                DurableEventPayload::CustomEvent(CustomEventData {
                    extension_id: "producer".into(),
                    event_type: "job.completed".into(),
                    schema_version: 1,
                    audience: astrcode_core::event::CustomEventAudience::Session,
                    causation_id: None,
                    cascade_depth: 0,
                    payload: serde_json::json!({}),
                }),
            )
            .await
            .unwrap();
        manager.sync_durable_events(session.id()).await;

        tokio::time::timeout(Duration::from_secs(1), handler.wait_until_entered_count(1))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            handler.entered_sessions.lock().len(),
            1,
            "re-binding custom event runner must not deliver duplicate custom events"
        );
    }

    #[tokio::test]
    async fn fork_sanitizes_trailing_incomplete_tool_batch() {
        let store = Arc::new(InMemoryEventStore::new());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            test_runtime_services(),
            vec![],
        ));
        let source = manager.create(".").await.unwrap();
        let turn_id = astrcode_core::types::new_turn_id();
        for payload in [
            DurableEventPayload::TurnStarted,
            DurableEventPayload::UserMessage {
                message_id: astrcode_core::types::new_message_id(),
                text: "run tool".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
            DurableEventPayload::AssistantMessage {
                message_id: astrcode_core::types::new_message_id(),
                text: String::new(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "call-1".into(),
                call_id: ToolCallId::new("call-1"),
                tool_name: "read".into(),
                arguments: "{}".into(),
            },
            DurableEventPayload::TokenUsageRecorded {
                usage: astrcode_core::llm::LlmTokenUsage {
                    input_tokens: Some(1000),
                    output_tokens: Some(50),
                    ..Default::default()
                },
                model_context_window: 8192,
            },
        ] {
            store
                .append_event(DurableEvent::new(
                    source.id().clone(),
                    Some(turn_id.clone()),
                    payload,
                ))
                .await
                .unwrap();
        }

        let forked = manager.fork(source.id(), None, None).await.unwrap();
        let forked_model = manager.read_model(forked.id()).await.unwrap();
        assert_eq!(forked_model.model_context.messages.len(), 1);
        assert_eq!(
            forked_model.model_context.messages[0].message.role,
            astrcode_core::llm::LlmRole::User
        );
        assert!(
            forked_model.model_context.usage.is_none(),
            "token anchor must be cleared when trailing incomplete messages are stripped"
        );
    }

    #[tokio::test]
    async fn close_session_skips_shutdown_hook_when_release_fails_and_rejects_after_close() {
        let store = Arc::new(FailingAppendStore::default());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let hooks = Arc::new(FailingStartHooks::new(usize::MAX));
        let services = test_runtime_services_with_hooks(hooks.clone());
        let manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            services,
            vec![],
        ));
        let session = manager.create(".").await.unwrap();
        let session_id = session.id().clone();

        store.fail_next_sync();
        assert!(manager.delete(&session_id).await.is_err());
        assert!(
            !hooks.observed(LifecycleEvent::SessionShutdown, &session_id),
            "SessionShutdown must not fire when event-lane release fails"
        );

        manager.owned_tasks.close_and_wait().await;
        let post_shutdown_err = manager.delete(&session_id).await.unwrap_err();
        assert!(matches!(
            post_shutdown_err,
            SessionManagerError::CloseTask(_)
        ));
        assert!(
            !hooks.observed(LifecycleEvent::SessionShutdown, &session_id),
            "SessionShutdown must not fire once owned_tasks is closed"
        );
    }
}
