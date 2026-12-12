//! 子 agent session 的 server 侧 owner：spawn、turn 提交、completion guard、终态与回收。

mod completion;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    event::DurableEventPayload,
    tool::{CreateSessionRequest, SessionApiError, SubmitTurnResult},
    types::{SessionId, TurnId},
};
use astrcode_session::{TurnError, TurnFinalization, TurnHandle};
use astrcode_session_projection::{
    AgentSessionLinkView, AgentSessionStatus, SessionReadModel,
    session_lineage::{ParentChainWalkError, collect_parent_chain},
};
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use self::completion::{
    ChildSessionCompletionGuard, CompletionRetrySchedule, build_background_agent_notification,
};
use crate::{
    delivery_gates::SessionOperationGuard,
    session_manager::{SessionManager, SessionManagerError},
    turn_scheduler::{InputDelivery, TurnScheduleError, TurnScheduler},
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildOutcome {
    Completed {
        output: String,
        user_message_id: Option<String>,
        assistant_message_id: Option<String>,
    },
    Failed {
        error: String,
    },
    Aborted,
    TimedOut,
}

#[derive(Debug, Clone)]
struct ChildCompletion {
    outcome: ChildOutcome,
    finalization: Option<TurnFinalization>,
}

enum ChildRelationUpdate {
    Completed {
        child_session_id: SessionId,
        summary: String,
    },
    Failed {
        child_session_id: SessionId,
        error: String,
    },
    Recycled {
        child_session_id: SessionId,
    },
}

#[derive(Clone, Copy)]
enum SessionAccessScope {
    Active,
    ActiveOrRecycled,
}

impl ChildRelationUpdate {
    fn child_session_id(&self) -> &SessionId {
        match self {
            Self::Completed {
                child_session_id, ..
            }
            | Self::Failed {
                child_session_id, ..
            }
            | Self::Recycled { child_session_id } => child_session_id,
        }
    }

    fn expected(&self) -> &'static str {
        match self {
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Recycled { .. } => "recycled",
        }
    }

    fn is_applied(&self, link: Option<&AgentSessionLinkView>) -> bool {
        match (self, link) {
            (Self::Completed { summary, .. }, Some(link)) => {
                link.status == AgentSessionStatus::Completed
                    && link.summary.as_ref() == Some(summary)
            },
            (Self::Failed { error, .. }, Some(link)) => {
                link.status == AgentSessionStatus::Failed && link.error.as_ref() == Some(error)
            },
            (Self::Recycled { .. }, None) => true,
            _ => false,
        }
    }

    fn can_apply(&self, link: Option<&AgentSessionLinkView>) -> bool {
        match self {
            Self::Completed { .. } | Self::Failed { .. } => {
                link.is_some_and(|link| link.status == AgentSessionStatus::Running)
            },
            Self::Recycled { .. } => link.is_some(),
        }
    }

    fn into_payload(self) -> DurableEventPayload {
        match self {
            Self::Completed {
                child_session_id,
                summary,
            } => astrcode_session::payload::agent_session_completed_payload(
                child_session_id,
                summary,
            ),
            Self::Failed {
                child_session_id,
                error,
            } => astrcode_session::payload::agent_session_failed_payload(child_session_id, error),
            Self::Recycled { child_session_id } => {
                DurableEventPayload::AgentSessionRecycled { child_session_id }
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildCleanup {
    Recycle,
    Keep,
}

struct ChildSessionCompletionConfig {
    child_session_id: SessionId,
    parent_session_id: SessionId,
    turn_id: TurnId,
    cleanup: ChildCleanup,
    /// 非 None 时在完成后向父 session 注入通知；字符串作 summary 提示（可为空）。
    notify_on_complete: Option<String>,
    tool_call_id: Option<String>,
}

type CompletionGuards = Vec<Arc<ChildSessionCompletionGuard>>;

#[cfg(any(test, feature = "testing"))]
struct CompletionGuardPause {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy)]
pub(crate) enum TestPauseKind {
    Registration,
    Claim,
    SyncSettled,
}

#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
struct TestPausePoints {
    registration: Mutex<Option<CompletionGuardPause>>,
    claim: Mutex<Option<CompletionGuardPause>>,
    sync_settled: Mutex<Option<CompletionGuardPause>>,
}

#[cfg(any(test, feature = "testing"))]
impl TestPausePoints {
    fn slot(&self, kind: TestPauseKind) -> &Mutex<Option<CompletionGuardPause>> {
        match kind {
            TestPauseKind::Registration => &self.registration,
            TestPauseKind::Claim => &self.claim,
            TestPauseKind::SyncSettled => &self.sync_settled,
        }
    }

    fn arm(
        &self,
        kind: TestPauseKind,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.slot(kind).lock() = Some(CompletionGuardPause {
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    async fn wait(&self, kind: TestPauseKind) {
        let Some(pause) = self.slot(kind).lock().take() else {
            return;
        };
        let _ = pause.reached.send(());
        let _ = pause.release.await;
    }
}

pub(crate) struct ChildTreeShutdown {
    guards: Vec<TreeCompletionClaim>,
}

struct TreeCompletionClaim {
    guard: Arc<ChildSessionCompletionGuard>,
    claim: CompletionClaimLease,
}

struct ClaimedCompletionGuard {
    guard: Arc<ChildSessionCompletionGuard>,
    operation: SessionOperationGuard,
    claim: CompletionClaimLease,
    action: ClaimedCompletionAction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimedCompletionAction {
    DrainCompleted,
    AbortRunning,
}

enum ClaimedGuardContext<'a> {
    Drain {
        scheduler: &'a TurnScheduler,
        operation: SessionOperationGuard,
    },
    Cascade {
        scheduler: &'a TurnScheduler,
        operation: SessionOperationGuard,
        action: ClaimedCompletionAction,
    },
    TreeShutdown {
        settled_sessions: &'a HashSet<SessionId>,
    },
}

struct ClaimedCompletionGuards {
    guards: Vec<ClaimedCompletionGuard>,
    error: Option<TurnScheduleError>,
    shutdown_requested_by_cascade: bool,
}

struct CompletionClaims {
    active: AtomicUsize,
    state_changed: Arc<Notify>,
}

impl CompletionClaims {
    fn new(state_changed: Arc<Notify>) -> Self {
        Self {
            active: AtomicUsize::new(0),
            state_changed,
        }
    }

    fn acquire(self: &Arc<Self>, count: usize) -> CompletionClaimLease {
        self.active.fetch_add(count, Ordering::AcqRel);
        CompletionClaimLease {
            claims: Arc::clone(self),
            count,
            restore: None,
        }
    }

    fn is_idle(&self) -> bool {
        self.active.load(Ordering::Acquire) == 0
    }
}

struct CompletionClaimLease {
    claims: Arc<CompletionClaims>,
    count: usize,
    restore: Option<CompletionClaimRestore>,
}

struct CompletionClaimRestore {
    by_parent: Arc<Mutex<HashMap<SessionId, CompletionGuards>>>,
    completed_tx: mpsc::UnboundedSender<SessionId>,
    guard: Arc<ChildSessionCompletionGuard>,
}

impl CompletionClaimLease {
    fn commit(&mut self) {
        self.restore = None;
    }

    /// 显式放弃 lease 并在退避后重入队，避免 Drop 立即重发造成紧循环。
    fn retry(&mut self, coordinator: &ChildSessionCoordinator) {
        if let Some(restore) = self.restore.take() {
            coordinator.restore_completion_guard(restore.guard);
        }
    }
}

impl Drop for CompletionClaimLease {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            let parent_session_id = restore.guard.parent_session_id().clone();
            restore
                .by_parent
                .lock()
                .entry(parent_session_id.clone())
                .or_default()
                .push(restore.guard);
            let _ = restore.completed_tx.send(parent_session_id);
        }
        if self.count > 0 {
            self.claims.active.fetch_sub(self.count, Ordering::AcqRel);
        }
        self.claims.state_changed.notify_waiters();
    }
}

/// 子 agent session 完成、turn 提交与回收的 server 侧协调者。
pub struct ChildSessionCoordinator {
    session_manager: Arc<SessionManager>,
    by_parent: Arc<Mutex<HashMap<SessionId, CompletionGuards>>>,
    completion_claims: Arc<CompletionClaims>,
    completion_state_changed: Arc<Notify>,
    completed_tx: mpsc::UnboundedSender<SessionId>,
    completed_rx: Mutex<Option<mpsc::UnboundedReceiver<SessionId>>>,
    watcher_shutdown: CancellationToken,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(any(test, feature = "testing"))]
    test_pauses: TestPausePoints,
}

impl ChildSessionCoordinator {
    pub(crate) fn new(session_manager: Arc<SessionManager>) -> Self {
        let (completed_tx, completed_rx) = mpsc::unbounded_channel();
        let completion_state_changed = Arc::new(Notify::new());
        Self {
            session_manager,
            by_parent: Arc::new(Mutex::new(HashMap::new())),
            completion_claims: Arc::new(CompletionClaims::new(Arc::clone(
                &completion_state_changed,
            ))),
            completion_state_changed,
            completed_tx,
            completed_rx: Mutex::new(Some(completed_rx)),
            watcher_shutdown: CancellationToken::new(),
            watcher: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            test_pauses: TestPausePoints::default(),
        }
    }

    /// 启动后台任务：child guard 完成后自动 drain 终态、回收与 notify。
    ///
    /// 由 `TurnScheduler::new` 内部自动调用一次。
    pub(crate) fn spawn_completion_watcher(self: &Arc<Self>, scheduler: Arc<TurnScheduler>) {
        let Some(mut rx) = self.completed_rx.lock().take() else {
            tracing::debug!("child completion watcher already running");
            return;
        };
        let coordinator = Arc::clone(self);
        let shutdown = self.watcher_shutdown.clone();
        let watcher_scheduler = Arc::clone(&scheduler);
        let watcher = match scheduler.spawn_owned_named("child_completion_watcher", async move {
            loop {
                tokio::select! {
                    parent_sid = rx.recv() => {
                        let Some(parent_sid) = parent_sid else {
                            break;
                        };
                        coordinator
                            .drain_completed(watcher_scheduler.as_ref(), &parent_sid)
                            .await;
                    },
                    _ = shutdown.cancelled() => {
                        while let Ok(parent_sid) = rx.try_recv() {
                            coordinator
                                .drain_completed(watcher_scheduler.as_ref(), &parent_sid)
                                .await;
                        }
                        break;
                    },
                }
            }
        }) {
            Ok(watcher) => watcher,
            Err(error) => {
                tracing::warn!(%error, "child completion watcher rejected");
                return;
            },
        };
        *self.watcher.lock() = Some(watcher);
    }

    pub async fn shutdown_completion_watcher(&self) {
        self.watcher_shutdown.cancel();
        let watcher = self.watcher.lock().take();
        if let Some(watcher) = watcher
            && let Err(error) = watcher.await
        {
            tracing::warn!(%error, "child completion watcher failed to stop");
        }
    }

    pub(crate) async fn drain_completion_guards_for_shutdown(&self, scheduler: &TurnScheduler) {
        const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(4);
        const SHUTDOWN_RETRY_INTERVAL: Duration = Duration::from_millis(50);
        let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        loop {
            let notified = self.completion_state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let parent_ids: Vec<_> = {
                let by_parent = self.by_parent.lock();
                if by_parent.is_empty() && self.completion_claims.is_idle() {
                    return;
                }
                by_parent.keys().cloned().collect()
            };
            for parent_id in parent_ids {
                self.drain_completed(scheduler, &parent_id).await;
            }
            if self.by_parent.lock().is_empty() && self.completion_claims.is_idle() {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::error!("timed out draining child completion guards during shutdown");
                return;
            }
            let wait_until = deadline.min(now + SHUTDOWN_RETRY_INTERVAL);
            let _ = tokio::time::timeout_at(wait_until, notified).await;
        }
    }

    pub(crate) fn has_completion_owners(&self) -> bool {
        !self.by_parent.lock().is_empty() || !self.completion_claims.is_idle()
    }

    pub(crate) async fn verify_access(
        &self,
        caller: &SessionId,
        target: &SessionId,
    ) -> Result<(), SessionApiError> {
        self.verify_access_in_scope(caller, target, SessionAccessScope::Active)
            .await
    }

    pub(crate) async fn verify_restore_access(
        &self,
        caller: &SessionId,
        target: &SessionId,
    ) -> Result<(), SessionApiError> {
        self.verify_access_in_scope(caller, target, SessionAccessScope::ActiveOrRecycled)
            .await
    }

    async fn verify_access_in_scope(
        &self,
        caller: &SessionId,
        target: &SessionId,
        scope: SessionAccessScope,
    ) -> Result<(), SessionApiError> {
        if caller == target {
            return Ok(());
        }
        let chain = collect_parent_chain(target, |current: SessionId| async move {
            let model = self.read_access_model(&current, scope).await?;
            Ok(model
                .identity
                .parent
                .as_ref()
                .map(|parent| parent.session_id.clone()))
        })
        .await
        .map_err(parent_chain_walk_api_error)?;
        if chain[1..].contains(caller) {
            Ok(())
        } else {
            Err(SessionApiError::PermissionDenied(format!(
                "session {target} is not a descendant of {caller}"
            )))
        }
    }

    async fn read_access_model(
        &self,
        session_id: &SessionId,
        scope: SessionAccessScope,
    ) -> Result<Arc<SessionReadModel>, SessionApiError> {
        match self.session_manager.read_model(session_id).await {
            Ok(model) => Ok(model),
            Err(error) if error.is_not_found() => match scope {
                SessionAccessScope::Active => Err(SessionApiError::NotFound(error.to_string())),
                SessionAccessScope::ActiveOrRecycled => self
                    .session_manager
                    .read_recycled_model(session_id)
                    .await
                    .map_err(map_session_storage_error),
            },
            Err(error) => Err(map_session_storage_error(error)),
        }
    }

    async fn session_depth(&self, session_id: &SessionId) -> Result<usize, SessionApiError> {
        let chain = collect_parent_chain(session_id, |current: SessionId| async move {
            let model = self
                .session_manager
                .read_model(&current)
                .await
                .map_err(SessionApiError::internal)?;
            Ok(model
                .identity
                .parent
                .as_ref()
                .map(|parent| parent.session_id.clone()))
        })
        .await
        .map_err(parent_chain_walk_api_error)?;
        Ok(chain.len() - 1)
    }

    pub(crate) async fn spawn_child(
        &self,
        parent_operation: SessionOperationGuard,
        request: CreateSessionRequest,
    ) -> Result<astrcode_session::Session, SessionApiError> {
        let parent_session_id = parent_operation.session_id().clone();
        let parent_session = self
            .session_manager
            .open(parent_session_id.clone())
            .await
            .map_err(|error| {
                if error.is_not_found() {
                    SessionApiError::NotFound(format!("parent: {error}"))
                } else {
                    map_session_storage_error(error)
                }
            })?;

        let depth = self.session_depth(&parent_session_id).await?;
        let max_depth = self.session_manager.max_agent_depth();
        if depth >= max_depth {
            return Err(SessionApiError::MaxDepthExceeded {
                current: depth,
                max: max_depth,
            });
        }

        let parent_model = parent_session
            .read_model()
            .await
            .map_err(SessionApiError::internal)?;

        let working_dir = match request
            .working_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            Some(dir) => {
                let dir_owned = dir.to_owned();
                let probe_dir = dir_owned.clone();
                let is_dir =
                    tokio::task::spawn_blocking(move || std::path::Path::new(&probe_dir).is_dir())
                        .await
                        .map_err(|error| {
                            SessionApiError::internal_msg(format!(
                                "child working_dir check task failed: {error}"
                            ))
                        })?;
                if !is_dir {
                    return Err(SessionApiError::InvalidInput(format!(
                        "child working_dir does not exist or is not a directory: {dir_owned}"
                    )));
                }
                dir_owned
            },
            None => parent_model.identity.working_dir.clone(),
        };
        let (model_id, model_override) = match request
            .model_preference
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "inherit")
        {
            Some(preference) => {
                let resolved = self
                    .session_manager
                    .runtime_services()
                    .resolve_model_preference(preference)
                    .map_err(SessionApiError::InvalidInput)?;
                (resolved.model_id.clone(), Some(resolved))
            },
            None => (
                parent_model.identity.model_id.clone(),
                parent_model.identity.model_override.clone(),
            ),
        };
        let (initial_system_prompt, fork_seed) = if request.fork_context {
            let fork_messages = completed_fork_prefix(&parent_model.model_context.messages);
            let same_env = working_dir == parent_model.identity.working_dir
                && model_id == parent_model.identity.model_id;
            let inherited_prompt = same_env.then(|| astrcode_core::event::PersistedSystemPrompt {
                text: parent_model.system_prompt.text.clone(),
                fingerprint: parent_model.system_prompt.fingerprint.clone(),
                extra_system_prompt: parent_model.system_prompt.extra.clone(),
                source: if fork_messages.is_empty() {
                    astrcode_core::event::SystemPromptSource::Native
                } else {
                    astrcode_core::event::SystemPromptSource::Inherited
                },
            });
            let input_token_anchor = if same_env
                && fork_messages.len() == parent_model.model_context.messages.len()
                && parent_model.model_context.usage_deferred_tool_count
                    == parent_model.model_context.activated_deferred_tools.len()
            {
                parent_model.model_context.usage.clone()
            } else {
                None
            };
            let seed = (!fork_messages.is_empty()).then(|| astrcode_session::ChildForkSeed {
                source_session_id: parent_session_id.clone(),
                source_cursor: parent_model.cursor(),
                first_user_message: parent_model.first_user_message().map(str::to_owned),
                messages: fork_messages,
                activated_deferred_tools: parent_model
                    .model_context
                    .activated_deferred_tools
                    .clone(),
                input_token_anchor,
            });
            (inherited_prompt, seed)
        } else {
            (None, None)
        };
        let task = self
            .session_manager
            .spawn_creation_task(async move {
                let result = parent_session
                    .spawn_child(astrcode_session::SpawnChildParams {
                        working_dir,
                        model_id,
                        model_override,
                        agent_name: request.name,
                        task: String::new(),
                        extra_system_prompt: request.system_prompt,
                        tool_selection: request.tool_selection,
                        source_extension: request.source_extension,
                        tool_call_id: request.tool_call_id.map(Into::into),
                        initial_system_prompt,
                        fork_seed,
                    })
                    .await;
                drop(parent_operation);
                result
            })
            .map_err(SessionApiError::internal)?;
        task.await
            .map_err(|error| {
                SessionApiError::internal_msg(format!(
                    "child session creation transaction stopped: {error}"
                ))
            })?
            .map_err(SessionApiError::internal)
    }

    /// 启动独立 completion owner；请求只等待结果，取消请求不会丢失 turn 收口所有权。
    pub(crate) async fn submit_turn_sync(
        self: &Arc<Self>,
        scheduler: Arc<TurnScheduler>,
        caller_sid: &SessionId,
        target_sid: &SessionId,
        user_prompt: String,
    ) -> Result<SubmitTurnResult, SessionApiError> {
        let owner_admission = scheduler.admit_owned().map_err(map_turn_schedule_error)?;
        let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
        let (_turn_id, guard) = self
            .start_guarded_child_turn(
                scheduler.as_ref(),
                caller_sid,
                target_sid,
                user_prompt,
                ChildCleanup::Keep,
                None,
                None,
                Some(terminal_tx),
            )
            .await?;
        let coordinator = Arc::clone(self);
        let owner_scheduler = Arc::clone(&scheduler);
        let owner_guard = Arc::clone(&guard);
        let parent_sid = caller_sid.clone();
        owner_admission.spawn_named("child_sync_completion_owner", async move {
            let _ = owner_guard.completion().await;
            coordinator
                .drain_completed(owner_scheduler.as_ref(), &parent_sid)
                .await;
        });
        self.drain_completed(scheduler.as_ref(), caller_sid).await;
        let completion = guard.completion().await;
        terminal_rx
            .await
            .map_err(SessionApiError::internal)?
            .map_err(SessionApiError::internal_msg)?;
        match completion.outcome {
            ChildOutcome::Completed {
                output,
                user_message_id,
                assistant_message_id,
            } => Ok(SubmitTurnResult::Completed {
                content: output,
                user_message_id,
                assistant_message_id,
            }),
            ChildOutcome::Failed { error } => Err(SessionApiError::internal_msg(error)),
            ChildOutcome::Aborted => Err(SessionApiError::internal(TurnError::Aborted)),
            ChildOutcome::TimedOut => Err(SessionApiError::internal_msg("turn timed out")),
        }
    }

    /// 后台 turn：注册 completion guard，并 drain 父 session 上已完成的 child。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn submit_turn_background(
        &self,
        scheduler: &TurnScheduler,
        caller_sid: &SessionId,
        target_sid: &SessionId,
        user_prompt: String,
        cleanup: ChildCleanup,
        notify_on_complete: Option<String>,
        tool_call_id: Option<String>,
    ) -> Result<(TurnId, SessionId), SessionApiError> {
        let (turn_id, _guard) = self
            .start_guarded_child_turn(
                scheduler,
                caller_sid,
                target_sid,
                user_prompt,
                cleanup,
                notify_on_complete,
                tool_call_id,
                None,
            )
            .await?;
        self.drain_completed(scheduler, caller_sid).await;
        Ok((turn_id, target_sid.clone()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_guarded_child_turn(
        &self,
        scheduler: &TurnScheduler,
        caller_sid: &SessionId,
        target_sid: &SessionId,
        user_prompt: String,
        cleanup: ChildCleanup,
        notify_on_complete: Option<String>,
        tool_call_id: Option<String>,
        terminal_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Result<(TurnId, Arc<ChildSessionCompletionGuard>), SessionApiError> {
        let guard_admission = scheduler.admit_owned().map_err(map_turn_schedule_error)?;
        let operation = scheduler
            .begin_session_operation(target_sid)
            .await
            .map_err(map_turn_schedule_error)?;
        let started = scheduler
            .start_with_completion_in_admitted_operation(
                &operation,
                astrcode_core::user_input::UserInput::text_only(user_prompt),
            )
            .await
            .map_err(map_turn_schedule_error)?;
        let turn_id = started.turn_id.clone();
        let config = ChildSessionCompletionConfig {
            child_session_id: target_sid.clone(),
            parent_session_id: caller_sid.clone(),
            turn_id: turn_id.clone(),
            cleanup,
            notify_on_complete,
            tool_call_id,
        };
        let guard = self
            .register_completion_guard(guard_admission, started.handle, config, terminal_tx)
            .await;
        drop(operation);
        Ok((turn_id, guard))
    }

    pub(crate) async fn reattach_recycled_child(
        &self,
        parent_sid: &SessionId,
        child_sid: &SessionId,
    ) -> Result<(), SessionApiError> {
        let events = self
            .session_manager
            .replay_events(parent_sid)
            .await
            .map_err(SessionApiError::internal)?;
        let registration = events.iter().rev().find_map(|event| {
            let DurableEventPayload::AgentSessionSpawned {
                child_session_id,
                agent_name,
                task,
                tool_selection,
                tool_call_id,
            } = &event.payload
            else {
                return None;
            };
            (child_session_id == child_sid).then(|| DurableEventPayload::AgentSessionSpawned {
                child_session_id: child_session_id.clone(),
                agent_name: agent_name.clone(),
                task: task.clone(),
                tool_selection: tool_selection.clone(),
                tool_call_id: tool_call_id.clone(),
            })
        });
        let registration = registration.ok_or_else(|| {
            SessionApiError::internal_msg(format!(
                "parent session {parent_sid} has no durable registration for child {child_sid}"
            ))
        })?;

        let parent = self
            .session_manager
            .open(parent_sid.clone())
            .await
            .map_err(SessionApiError::internal)?;
        if parent
            .read_model()
            .await
            .map_err(SessionApiError::internal)?
            .agent_sessions
            .iter()
            .any(|link| link.child_session_id == *child_sid)
        {
            return Ok(());
        }

        parent
            .emit_durable(None, registration)
            .await
            .map_err(SessionApiError::internal)?;
        self.session_manager
            .sync_durable_events_required(parent_sid)
            .await
            .map_err(SessionApiError::internal)
    }

    async fn record_completed(
        &self,
        parent_sid: &SessionId,
        child_sid: &SessionId,
        summary: &str,
    ) -> Result<(), TurnScheduleError> {
        self.record_child_relation(
            parent_sid,
            ChildRelationUpdate::Completed {
                child_session_id: child_sid.clone(),
                summary: astrcode_core::types::inline_preview(summary, 159),
            },
        )
        .await
    }

    async fn record_failed(
        &self,
        parent_sid: &SessionId,
        child_sid: &SessionId,
        error: &str,
    ) -> Result<(), TurnScheduleError> {
        self.record_child_relation(
            parent_sid,
            ChildRelationUpdate::Failed {
                child_session_id: child_sid.clone(),
                error: error.to_string(),
            },
        )
        .await
    }

    pub(crate) async fn record_child_deleted(
        &self,
        parent_sid: &SessionId,
        child_sid: &SessionId,
    ) -> Result<(), TurnScheduleError> {
        self.record_failed(parent_sid, child_sid, "deleted").await
    }

    pub(crate) async fn record_child_recycled(
        &self,
        parent_sid: &SessionId,
        child_sid: &SessionId,
    ) -> Result<(), TurnScheduleError> {
        self.record_child_relation(
            parent_sid,
            ChildRelationUpdate::Recycled {
                child_session_id: child_sid.clone(),
            },
        )
        .await
    }

    async fn record_child_relation(
        &self,
        parent_sid: &SessionId,
        update: ChildRelationUpdate,
    ) -> Result<(), TurnScheduleError> {
        let parent_session = self
            .session_manager
            .open(parent_sid.clone())
            .await
            .map_err(TurnScheduleError::from)?;
        let parent_model = parent_session
            .read_model()
            .await
            .map_err(TurnScheduleError::Session)?;
        let child_session_id = update.child_session_id();
        let link = parent_model
            .agent_sessions
            .iter()
            .find(|link| &link.child_session_id == child_session_id);
        if update.is_applied(link) {
            self.session_manager
                .sync_durable_events_required(parent_sid)
                .await
                .map_err(TurnScheduleError::SessionManager)?;
            return Ok(());
        }
        if !update.can_apply(link) {
            return Err(TurnScheduleError::ChildRelationConflict {
                parent_session_id: parent_sid.clone(),
                child_session_id: child_session_id.clone(),
                expected: update.expected().into(),
                actual: link
                    .map(|link| format!("{:?}", link.status).to_lowercase())
                    .unwrap_or_else(|| "missing".into()),
            });
        }
        let agent_name = link.map(|link| link.agent_name.clone());
        let lifecycle_meta = match &update {
            ChildRelationUpdate::Completed {
                child_session_id, ..
            } => Some((child_session_id.clone(), "completed", None)),
            ChildRelationUpdate::Failed {
                child_session_id,
                error,
            } => Some((child_session_id.clone(), "failed", Some(error.clone()))),
            ChildRelationUpdate::Recycled { .. } => None,
        };
        parent_session
            .emit_durable(None, update.into_payload())
            .await
            .map_err(TurnScheduleError::EventEmit)?;
        self.session_manager
            .sync_durable_events_required(parent_sid)
            .await
            .map_err(TurnScheduleError::SessionManager)?;
        if let Some((child_session_id, status, child_error)) = lifecycle_meta {
            let mut metadata = serde_json::json!({
                "parentSessionId": parent_sid.as_str(),
                "childSessionId": child_session_id.as_str(),
                "status": status,
            });
            if let Some(obj) = metadata.as_object_mut() {
                if let Some(agent_name) = agent_name {
                    obj.insert("agentName".into(), serde_json::Value::String(agent_name));
                }
                if let Some(child_error) = child_error {
                    obj.insert("error".into(), serde_json::Value::String(child_error));
                }
            }
            if let Err(error) = parent_session
                .emit_lifecycle_with_metadata(
                    astrcode_core::hooks::LifecycleEvent::SubagentCompleted,
                    metadata,
                )
                .await
            {
                tracing::warn!(
                    parent_session_id = %parent_sid,
                    child_session_id = %child_session_id,
                    status,
                    %error,
                    "SubagentCompleted lifecycle hook failed"
                );
            }
        }
        Ok(())
    }

    pub async fn drain_completed(&self, scheduler: &TurnScheduler, parent_sid: &SessionId) {
        let completed = self.completed_guard_candidates(parent_sid);
        for candidate in completed {
            let operation = match scheduler
                .begin_session_operation(candidate.child_session_id())
                .await
            {
                Ok(operation) => operation,
                Err(error) => {
                    if !self.schedule_completion_retry(&candidate) {
                        self.remove_completion_guard(parent_sid, &candidate);
                    }
                    tracing::debug!(
                        child_session_id = %candidate.child_session_id(),
                        %error,
                        "child completion operation unavailable; retry scheduled"
                    );
                    continue;
                },
            };
            let Some((guard, mut claim)) = self.claim_completion_guard(parent_sid, &candidate)
            else {
                drop(operation);
                continue;
            };
            #[cfg(any(test, feature = "testing"))]
            self.test_pauses.wait(TestPauseKind::Claim).await;

            if self
                .settle_claimed_guard(
                    &guard,
                    &mut claim,
                    ClaimedGuardContext::Drain {
                        scheduler,
                        operation,
                    },
                )
                .await
                .is_err()
            {
                continue;
            }

            if guard.notify_text().is_some() {
                let message = build_background_agent_notification(&guard).await;
                if let Err(e) = scheduler
                    .deliver_input(
                        guard.parent_session_id().clone(),
                        astrcode_core::user_input::UserInput::text_only(message),
                        InputDelivery::InjectIfRunningElseStart,
                    )
                    .await
                {
                    tracing::warn!(
                        parent_session_id = %guard.parent_session_id(),
                        child_session_id = %guard.child_session_id(),
                        error = %e,
                        "child completion notification dropped"
                    );
                }
            }
        }
    }

    async fn register_completion_guard(
        &self,
        admission: crate::task_utils::OwnedTaskAdmission,
        handle: TurnHandle,
        config: ChildSessionCompletionConfig,
        terminal_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Arc<ChildSessionCompletionGuard> {
        let parent_sid = config.parent_session_id.clone();
        let guard = Arc::new(ChildSessionCompletionGuard::new(
            &handle,
            config,
            terminal_tx,
        ));
        self.by_parent
            .lock()
            .entry(parent_sid)
            .or_default()
            .push(Arc::clone(&guard));
        #[cfg(any(test, feature = "testing"))]
        self.test_pauses.wait(TestPauseKind::Registration).await;
        guard.start(
            admission,
            handle,
            self.completed_tx.clone(),
            Arc::clone(&self.completion_state_changed),
        );
        guard
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn pause_next(
        &self,
        kind: TestPauseKind,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.test_pauses.arm(kind)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn registered_guard_count(&self, parent_sid: &SessionId) -> usize {
        self.by_parent.lock().get(parent_sid).map_or(0, Vec::len)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn completed_guard_count(&self, parent_sid: &SessionId) -> usize {
        self.completed_guard_candidates(parent_sid).len()
    }

    fn completed_guard_candidates(&self, parent_sid: &SessionId) -> CompletionGuards {
        self.by_parent
            .lock()
            .get(parent_sid)
            .map(|guards| {
                guards
                    .iter()
                    .filter(|guard| guard.is_complete())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn guard_candidates(&self, parent_sid: &SessionId) -> CompletionGuards {
        self.by_parent
            .lock()
            .get(parent_sid)
            .cloned()
            .unwrap_or_default()
    }

    fn registered_child_ids(&self) -> HashSet<SessionId> {
        self.by_parent
            .lock()
            .values()
            .flatten()
            .map(|guard| guard.child_session_id().clone())
            .collect()
    }

    fn claim_completion_guard(
        &self,
        parent_sid: &SessionId,
        expected: &Arc<ChildSessionCompletionGuard>,
    ) -> Option<(Arc<ChildSessionCompletionGuard>, CompletionClaimLease)> {
        let mut by_parent = self.by_parent.lock();
        let (guard, remove_parent) = {
            let guards = by_parent.get_mut(parent_sid)?;
            let index = guards
                .iter()
                .position(|guard| Arc::ptr_eq(guard, expected))?;
            let guard = guards.remove(index);
            (guard, guards.is_empty())
        };
        if remove_parent {
            by_parent.remove(parent_sid);
        }
        let claim = self.completion_claim_for_guard(&guard);
        Some((guard, claim))
    }

    fn completion_claim_for_guard(
        &self,
        guard: &Arc<ChildSessionCompletionGuard>,
    ) -> CompletionClaimLease {
        let mut claim = self.completion_claims.acquire(1);
        claim.restore = Some(CompletionClaimRestore {
            by_parent: Arc::clone(&self.by_parent),
            completed_tx: self.completed_tx.clone(),
            guard: Arc::clone(guard),
        });
        claim
    }

    fn remove_completion_guard(
        &self,
        parent_sid: &SessionId,
        target: &Arc<ChildSessionCompletionGuard>,
    ) {
        let mut by_parent = self.by_parent.lock();
        let remove_parent = if let Some(guards) = by_parent.get_mut(parent_sid) {
            guards.retain(|guard| !Arc::ptr_eq(guard, target));
            guards.is_empty()
        } else {
            false
        };
        if remove_parent {
            by_parent.remove(parent_sid);
        }
        drop(by_parent);
        self.completion_state_changed.notify_waiters();
    }

    fn restore_completion_guard(&self, guard: Arc<ChildSessionCompletionGuard>) {
        let parent_session_id = guard.parent_session_id().clone();
        self.by_parent
            .lock()
            .entry(parent_session_id)
            .or_default()
            .push(Arc::clone(&guard));
        if !self.schedule_completion_retry(&guard) {
            self.remove_completion_guard(guard.parent_session_id(), &guard);
        }
    }

    fn schedule_completion_retry(&self, guard: &Arc<ChildSessionCompletionGuard>) -> bool {
        let (delay, attempt, slot) = match guard.begin_completion_retry() {
            CompletionRetrySchedule::Scheduled {
                delay,
                attempt,
                slot,
            } => (delay, attempt, slot),
            CompletionRetrySchedule::AlreadyScheduled => return true,
            CompletionRetrySchedule::Exhausted { attempts } => {
                tracing::error!(
                    parent_session_id = %guard.parent_session_id(),
                    child_session_id = %guard.child_session_id(),
                    turn_id = %guard.turn_id(),
                    attempts,
                    "abandoning child completion guard after exhausting retry cap"
                );
                guard.finish_terminal(Err(format!(
                    "child completion retry cap ({attempts}) exhausted"
                )));
                self.completion_state_changed.notify_waiters();
                return false;
            },
        };
        let parent_session_id = guard.parent_session_id().clone();
        let completed_tx = self.completed_tx.clone();
        let shutdown = self.watcher_shutdown.clone();
        if self
            .session_manager
            .owned_tasks()
            .spawn_named("child_completion_retry", async move {
                let _slot = slot;
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {
                        let _ = completed_tx.send(parent_session_id);
                    },
                    _ = shutdown.cancelled() => {},
                }
            })
            .is_err()
        {
            tracing::debug!(attempt, "child completion retry rejected during shutdown");
        }
        true
    }

    fn restore_claimed_guards(&self, guards: Vec<ClaimedCompletionGuard>) {
        for mut claimed in guards {
            claimed.claim.retry(self);
        }
    }

    fn release_claim_on_error(
        &self,
        guard: &ChildSessionCompletionGuard,
        claim: &mut CompletionClaimLease,
        discard_guard: bool,
        error: &str,
    ) {
        if discard_guard {
            claim.commit();
        } else {
            claim.retry(self);
        }
        guard.finish_terminal(Err(error.to_owned()));
    }

    async fn settle_claimed_guard(
        &self,
        guard: &Arc<ChildSessionCompletionGuard>,
        claim: &mut CompletionClaimLease,
        ctx: ClaimedGuardContext<'_>,
    ) -> Result<(), TurnScheduleError> {
        let completion = guard.completion().await;
        self.ensure_guard_child_settled(guard, claim, &completion, &ctx)
            .await?;
        self.persist_guard_terminal(guard, claim, &completion, &ctx)
            .await?;
        match ctx {
            ClaimedGuardContext::Drain {
                scheduler,
                operation,
            } => {
                self.advance_or_recycle_after_settle(
                    guard,
                    claim,
                    scheduler,
                    operation,
                    ClaimedCompletionAction::DrainCompleted,
                )
                .await?;
            },
            ClaimedGuardContext::Cascade {
                scheduler,
                operation,
                action,
            } => {
                self.advance_or_recycle_after_settle(guard, claim, scheduler, operation, action)
                    .await?;
            },
            ClaimedGuardContext::TreeShutdown { .. } => {},
        }
        guard.finish_terminal(Ok(()));
        claim.commit();
        Ok(())
    }

    async fn ensure_guard_child_settled(
        &self,
        guard: &ChildSessionCompletionGuard,
        claim: &mut CompletionClaimLease,
        completion: &ChildCompletion,
        ctx: &ClaimedGuardContext<'_>,
    ) -> Result<(), TurnScheduleError> {
        if guard.child_is_settled() {
            return Ok(());
        }
        match ctx {
            ClaimedGuardContext::TreeShutdown { settled_sessions } => {
                if settled_sessions.contains(guard.child_session_id())
                    || self.completion_turn_is_durably_settled(guard).await
                {
                    guard.mark_child_settled();
                    return Ok(());
                }
                let error = TurnScheduleError::CompletionOwnershipLost {
                    session_id: guard.child_session_id().clone(),
                    turn_id: guard.turn_id().clone(),
                };
                self.release_claim_on_error(guard, claim, false, &error.to_string());
                Err(error)
            },
            ClaimedGuardContext::Drain {
                scheduler,
                operation,
            }
            | ClaimedGuardContext::Cascade {
                scheduler,
                operation,
                ..
            } => {
                let is_drain = matches!(ctx, ClaimedGuardContext::Drain { .. });
                match scheduler
                    .release_completed_execution_in_operation(
                        operation,
                        guard.turn_id(),
                        completion.finalization.as_ref(),
                    )
                    .await
                {
                    Ok(true) => {
                        guard.mark_child_settled();
                        #[cfg(any(test, feature = "testing"))]
                        if is_drain && guard.has_terminal_waiter() {
                            self.test_pauses.wait(TestPauseKind::SyncSettled).await;
                        }
                        Ok(())
                    },
                    Ok(false) => {
                        if self.completion_turn_is_durably_settled(guard).await {
                            guard.mark_child_settled();
                            #[cfg(any(test, feature = "testing"))]
                            if is_drain && guard.has_terminal_waiter() {
                                self.test_pauses.wait(TestPauseKind::SyncSettled).await;
                            }
                            return Ok(());
                        }
                        let superseded =
                            is_drain && self.completion_was_superseded_by_close(guard).await;
                        let error = TurnScheduleError::CompletionOwnershipLost {
                            session_id: guard.child_session_id().clone(),
                            turn_id: guard.turn_id().clone(),
                        };
                        self.release_claim_on_error(guard, claim, superseded, &error.to_string());
                        if is_drain {
                            tracing::warn!(
                                child_session_id = %guard.child_session_id(),
                                turn_id = %guard.turn_id(),
                                superseded,
                                "child completion lost registry ownership"
                            );
                        }
                        Err(error)
                    },
                    Err(error) => {
                        let superseded =
                            is_drain && self.completion_was_superseded_by_close(guard).await;
                        self.release_claim_on_error(guard, claim, superseded, &error.to_string());
                        if is_drain {
                            tracing::error!(
                                child_session_id = %guard.child_session_id(),
                                turn_id = %guard.turn_id(),
                                %error,
                                superseded,
                                "failed to settle child completion"
                            );
                        }
                        Err(error)
                    },
                }
            },
        }
    }

    async fn persist_guard_terminal(
        &self,
        guard: &ChildSessionCompletionGuard,
        claim: &mut CompletionClaimLease,
        completion: &ChildCompletion,
        ctx: &ClaimedGuardContext<'_>,
    ) -> Result<(), TurnScheduleError> {
        let action = match ctx {
            ClaimedGuardContext::Cascade { action, .. } => *action,
            _ => ClaimedCompletionAction::DrainCompleted,
        };
        let result = if action == ClaimedCompletionAction::DrainCompleted {
            self.write_terminal_for_guard(guard, completion).await
        } else {
            let terminal_error = if completion.outcome == ChildOutcome::TimedOut {
                "abort timed out"
            } else {
                "aborted"
            };
            self.record_failed(
                guard.parent_session_id(),
                guard.child_session_id(),
                terminal_error,
            )
            .await
        };
        if let Err(error) = result {
            let is_drain = matches!(ctx, ClaimedGuardContext::Drain { .. });
            let discard =
                is_drain && matches!(&error, TurnScheduleError::ChildRelationConflict { .. });
            self.release_claim_on_error(guard, claim, discard, &error.to_string());
            if is_drain {
                tracing::warn!(
                    parent_session_id = %guard.parent_session_id(),
                    child_session_id = %guard.child_session_id(),
                    %error,
                    conflict = discard,
                    "failed to persist child terminal"
                );
            }
            return Err(error);
        }
        Ok(())
    }

    async fn advance_or_recycle_after_settle(
        &self,
        guard: &ChildSessionCompletionGuard,
        claim: &mut CompletionClaimLease,
        scheduler: &TurnScheduler,
        operation: SessionOperationGuard,
        action: ClaimedCompletionAction,
    ) -> Result<(), TurnScheduleError> {
        if action == ClaimedCompletionAction::DrainCompleted
            && guard.cleanup_policy() == ChildCleanup::Keep
        {
            match scheduler
                .start_next_after_settle_in_operation(operation)
                .await
            {
                Ok(next) => {
                    scheduler.watch_queued_if_any(guard.child_session_id().clone(), next);
                    Ok(())
                },
                Err(error) => {
                    self.release_claim_on_error(guard, claim, false, &error.to_string());
                    tracing::warn!(
                        parent_session_id = %guard.parent_session_id(),
                        child_session_id = %guard.child_session_id(),
                        %error,
                        "failed to start queued child input; guard ownership retained"
                    );
                    Err(error)
                },
            }
        } else if let Err(error) =
            Box::pin(scheduler.recycle_settled_session_in_operation(operation)).await
        {
            guard.force_recycle_on_completion();
            self.release_claim_on_error(guard, claim, false, &error.to_string());
            tracing::warn!(
                parent_session_id = %guard.parent_session_id(),
                session_id = %guard.child_session_id(),
                %error,
                "failed to recycle settled child session; guard ownership retained"
            );
            Err(error)
        } else {
            Ok(())
        }
    }

    pub(crate) async fn cascade_abort_children(
        &self,
        scheduler: &TurnScheduler,
        parent_sid: &SessionId,
    ) -> Result<bool, TurnScheduleError> {
        let ClaimedCompletionGuards {
            guards,
            error,
            shutdown_requested_by_cascade,
        } = self
            .claim_guards_deep(scheduler, parent_sid, Duration::from_secs(10))
            .await;
        let cancelled_guarded_child = shutdown_requested_by_cascade
            || guards
                .iter()
                .any(|claimed| claimed.action == ClaimedCompletionAction::AbortRunning);
        let mut guarded_children: HashSet<SessionId> = guards
            .iter()
            .map(|claimed| claimed.guard.child_session_id().clone())
            .collect();
        if let Some(error) = error {
            self.restore_claimed_guards(guards);
            return Err(error);
        }
        if !guards.is_empty() {
            self.finalize_claimed_children(scheduler, guards).await?;
        }
        guarded_children.extend(self.registered_child_ids());
        let cancelled_unguarded_child = self
            .abort_unguarded_running_children(scheduler, parent_sid, &guarded_children)
            .await?;
        Ok(cancelled_guarded_child || cancelled_unguarded_child)
    }

    pub(crate) fn begin_tree_shutdown(&self, session_ids: &[SessionId]) -> ChildTreeShutdown {
        let closing_sessions: HashSet<_> = session_ids.iter().cloned().collect();
        let mut selected = Vec::new();
        let mut by_parent = self.by_parent.lock();
        let parent_ids: Vec<_> = by_parent.keys().cloned().collect();

        for parent_id in parent_ids {
            let guards = by_parent.remove(&parent_id).unwrap_or_default();
            let (mut closing, remaining): (CompletionGuards, CompletionGuards) =
                guards.into_iter().partition(|guard| {
                    closing_sessions.contains(&parent_id)
                        || closing_sessions.contains(guard.child_session_id())
                });
            selected.append(&mut closing);
            if !remaining.is_empty() {
                by_parent.insert(parent_id, remaining);
            }
        }
        let selected: Vec<_> = selected
            .into_iter()
            .map(|guard| TreeCompletionClaim {
                claim: self.completion_claim_for_guard(&guard),
                guard,
            })
            .collect();
        drop(by_parent);

        for claimed in &selected {
            claimed.guard.request_shutdown();
        }
        ChildTreeShutdown { guards: selected }
    }

    pub(crate) async fn finish_tree_shutdown(
        &self,
        mut shutdown: ChildTreeShutdown,
        settled_sessions: &HashSet<SessionId>,
    ) -> Result<HashSet<SessionId>, TurnScheduleError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        for claimed in shutdown.guards.iter().rev() {
            let guard = &claimed.guard;
            if tokio::time::timeout_at(deadline, guard.outcome())
                .await
                .is_err()
            {
                tracing::warn!(
                    child_session_id = %guard.child_session_id(),
                    "session tree shutdown: child session timed out"
                );
                guard.force_timeout();
            }
        }

        let guarded_children: HashSet<_> = shutdown
            .guards
            .iter()
            .map(|claimed| claimed.guard.child_session_id().clone())
            .collect();
        let mut first_error = None;
        for claimed in shutdown.guards.iter_mut().rev() {
            let guard = &claimed.guard;
            if let Err(error) = self
                .settle_claimed_guard(
                    guard,
                    &mut claimed.claim,
                    ClaimedGuardContext::TreeShutdown { settled_sessions },
                )
                .await
            {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    tracing::warn!(
                        parent_session_id = %guard.parent_session_id(),
                        child_session_id = %guard.child_session_id(),
                        %error,
                        "additional child settlement failure during session tree shutdown"
                    );
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(guarded_children)
    }

    async fn write_terminal_for_guard(
        &self,
        guard: &ChildSessionCompletionGuard,
        completion: &ChildCompletion,
    ) -> Result<(), TurnScheduleError> {
        let parent_sid = guard.parent_session_id();
        let child_sid = guard.child_session_id();
        match &completion.outcome {
            ChildOutcome::Completed { output, .. } => {
                self.record_completed(parent_sid, child_sid, output).await
            },
            ChildOutcome::Failed { error } => {
                self.record_failed(parent_sid, child_sid, error).await
            },
            ChildOutcome::Aborted => self.record_failed(parent_sid, child_sid, "aborted").await,
            ChildOutcome::TimedOut => self.record_failed(parent_sid, child_sid, "timed out").await,
        }
    }

    async fn completion_was_superseded_by_close(
        &self,
        guard: &ChildSessionCompletionGuard,
    ) -> bool {
        match self
            .session_manager
            .read_model(guard.parent_session_id())
            .await
        {
            Ok(model) => !model.agent_sessions.iter().any(|link| {
                link.child_session_id == *guard.child_session_id()
                    && link.status == AgentSessionStatus::Running
            }),
            Err(error) if error.is_not_found() => true,
            Err(_) => false,
        }
    }

    async fn completion_turn_is_durably_settled(
        &self,
        guard: &ChildSessionCompletionGuard,
    ) -> bool {
        match self
            .session_manager
            .has_durable_turn_completion(guard.child_session_id(), guard.turn_id())
            .await
        {
            Ok(settled) => settled,
            Err(error) => {
                tracing::warn!(
                    child_session_id = %guard.child_session_id(),
                    turn_id = %guard.turn_id(),
                    %error,
                    "failed to check durable child turn completion; treating as unsettled"
                );
                false
            },
        }
    }

    async fn claim_guards_deep(
        &self,
        scheduler: &TurnScheduler,
        root_sid: &SessionId,
        timeout: Duration,
    ) -> ClaimedCompletionGuards {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut claimed = Vec::new();
        let mut first_error = None;
        let mut any_shutdown_requested_by_cascade = false;
        let mut stack: Vec<SessionId> = vec![root_sid.clone()];
        let mut visited = HashSet::from([root_sid.clone()]);

        while let Some(sid) = stack.pop() {
            for candidate in self.guard_candidates(&sid) {
                let child_session_id = candidate.child_session_id().clone();
                let shutdown_requested_by_cascade = !candidate.is_complete();
                if shutdown_requested_by_cascade {
                    any_shutdown_requested_by_cascade = true;
                    candidate.request_shutdown();
                    #[cfg(any(test, feature = "testing"))]
                    self.test_pauses.wait(TestPauseKind::Claim).await;
                }
                if visited.insert(child_session_id.clone()) {
                    stack.push(child_session_id.clone());
                }
                let operation = match tokio::time::timeout_at(
                    deadline,
                    scheduler.begin_session_operation(&child_session_id),
                )
                .await
                {
                    Ok(Ok(operation)) => operation,
                    Ok(Err(error)) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                        continue;
                    },
                    Err(_) => {
                        if first_error.is_none() {
                            first_error = Some(TurnScheduleError::CompletionOwnershipLost {
                                session_id: child_session_id,
                                turn_id: candidate.turn_id().clone(),
                            });
                        }
                        continue;
                    },
                };
                let Some((guard, claim)) = self.claim_completion_guard(&sid, &candidate) else {
                    drop(operation);
                    continue;
                };
                let action = if shutdown_requested_by_cascade {
                    guard.force_recycle_on_completion();
                    ClaimedCompletionAction::AbortRunning
                } else {
                    ClaimedCompletionAction::DrainCompleted
                };
                claimed.push(ClaimedCompletionGuard {
                    guard,
                    operation,
                    claim,
                    action,
                });
            }
        }

        // 反向迭代：子 session 先于父 session 被等待，避免父节点提前结束而子节点仍悬挂。
        for claimed_guard in claimed.iter().rev() {
            if tokio::time::timeout_at(deadline, claimed_guard.guard.outcome())
                .await
                .is_err()
            {
                tracing::warn!(
                    child_session_id = %claimed_guard.guard.child_session_id(),
                    timeout_ms = timeout.as_millis(),
                    "cascade abort: child session timed out"
                );
                claimed_guard.guard.force_timeout();
            }
        }

        ClaimedCompletionGuards {
            guards: claimed,
            error: first_error,
            shutdown_requested_by_cascade: any_shutdown_requested_by_cascade,
        }
    }

    async fn finalize_claimed_children(
        &self,
        scheduler: &TurnScheduler,
        mut guards: Vec<ClaimedCompletionGuard>,
    ) -> Result<(), TurnScheduleError> {
        while let Some(claimed) = guards.pop() {
            let ClaimedCompletionGuard {
                guard,
                operation,
                mut claim,
                action,
            } = claimed;
            if let Err(error) = self
                .settle_claimed_guard(
                    &guard,
                    &mut claim,
                    ClaimedGuardContext::Cascade {
                        scheduler,
                        operation,
                        action,
                    },
                )
                .await
            {
                self.restore_claimed_guards(guards);
                return Err(error);
            }

            if action == ClaimedCompletionAction::DrainCompleted && guard.notify_text().is_some() {
                let message = build_background_agent_notification(&guard).await;
                let notification_scheduler = TurnScheduler::clone(scheduler);
                let parent_session_id = guard.parent_session_id().clone();
                let child_session_id = guard.child_session_id().clone();
                let parent_sid = parent_session_id.clone();
                let child_sid = child_session_id.clone();
                if let Err(error) =
                    scheduler.spawn_owned_named("child_completion_notification", async move {
                        if let Err(error) = notification_scheduler
                            .deliver_child_completion_notification(
                                parent_session_id.clone(),
                                astrcode_core::user_input::UserInput::text_only(message),
                            )
                            .await
                        {
                            tracing::warn!(
                                parent_session_id = %parent_session_id,
                                child_session_id = %child_session_id,
                                %error,
                                "failed to deliver deferred child completion notification"
                            );
                        }
                    })
                {
                    tracing::warn!(
                        parent_session_id = %parent_sid,
                        child_session_id = %child_sid,
                        %error,
                        "failed to schedule deferred child completion notification"
                    );
                }
            }
        }
        Ok(())
    }

    /// 处理没有 completion guard 的 running child（例如恢复的旧状态）。
    async fn abort_unguarded_running_children(
        &self,
        scheduler: &TurnScheduler,
        root_sid: &SessionId,
        guarded_children: &HashSet<SessionId>,
    ) -> Result<bool, TurnScheduleError> {
        let mut pending: Vec<(SessionId, SessionId)> = Vec::new();
        let mut stack = vec![root_sid.clone()];
        let mut visited = HashSet::from([root_sid.clone()]);

        while let Some(current) = stack.pop() {
            let Ok(model) = self.session_manager.read_model(&current).await else {
                continue;
            };
            for link in model
                .agent_sessions
                .iter()
                .filter(|link| link.status == AgentSessionStatus::Running)
            {
                let child_sid = link.child_session_id.clone();
                if guarded_children.contains(&child_sid) || !visited.insert(child_sid.clone()) {
                    continue;
                }
                stack.push(child_sid.clone());
                pending.push((current.clone(), child_sid));
            }
        }

        let mut cancelled = false;
        for (parent_sid, child_sid) in pending.into_iter().rev() {
            let operation = match scheduler.begin_session_operation(&child_sid).await {
                Ok(operation) => operation,
                Err(_) => continue,
            };
            if guarded_children.contains(&child_sid)
                || self.registered_child_ids().contains(&child_sid)
            {
                drop(operation);
                continue;
            }
            let parent_model = self.session_manager.read_model(&parent_sid).await?;
            if !parent_model.agent_sessions.iter().any(|link| {
                link.child_session_id == child_sid && link.status == AgentSessionStatus::Running
            }) {
                drop(operation);
                continue;
            }
            scheduler.abort_current_in_operation(&child_sid).await?;
            self.record_failed(&parent_sid, &child_sid, "aborted")
                .await?;
            scheduler
                .recycle_settled_session_in_operation(operation)
                .await?;
            cancelled = true;
        }
        Ok(cancelled)
    }
}

/// 提取父会话中已完整结算的消息前缀供 `forkContext` 子会话继承。
///
/// 子会话通常在父会话的 `agent` tool call 执行期间被派生，此时父 transcript 尾部包含尚未产生
/// 全部 `ToolResult` 的 `Assistant(ToolCall)` 批次。本函数剥离尾部未闭合的工具调用批次，
/// 避免把悬空 `tool_use` 送给 provider 导致协议拒绝，同时保留此前完整前缀以命中 KV cache。
pub(crate) fn completed_fork_prefix(
    entries: &[astrcode_session_projection::SequencedLlmMessage],
) -> Vec<astrcode_core::llm::TranscriptMessage> {
    use astrcode_core::llm::{LlmContent, LlmRole, TranscriptMessage};

    let mut end = entries.len();
    while end > 0 {
        // 收集尾部连续的 ToolResult 消息及其对应的 tool_call_id。
        let mut trailing_tools_start = end;
        let mut resolved_call_ids: HashSet<&str> = HashSet::new();
        while trailing_tools_start > 0
            && entries[trailing_tools_start - 1].message.role == LlmRole::Tool
        {
            trailing_tools_start -= 1;
            for block in &entries[trailing_tools_start].message.content {
                if let LlmContent::ToolResult { tool_call_id, .. } = block {
                    resolved_call_ids.insert(tool_call_id.as_str());
                }
            }
        }

        if trailing_tools_start == 0 {
            // 全是孤立 Tool 消息，截断。
            end = 0;
            break;
        }

        let prev = &entries[trailing_tools_start - 1].message;
        if prev.role == LlmRole::Assistant {
            let tool_call_ids: Vec<&str> = prev
                .content
                .iter()
                .filter_map(|block| match block {
                    LlmContent::ToolCall { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            if !tool_call_ids.is_empty() {
                let all_resolved = tool_call_ids
                    .iter()
                    .all(|id| resolved_call_ids.contains(id));
                if !all_resolved {
                    // 存在未完成的并行工具调用，整批剥离并继续检查之前边界。
                    end = trailing_tools_start - 1;
                    continue;
                }
            } else if trailing_tools_start < end {
                // 孤立 ToolResult 没有对应的 ToolCall，剥离尾部 ToolResult。
                end = trailing_tools_start;
                continue;
            }
        } else if trailing_tools_start < end {
            end = trailing_tools_start;
            continue;
        }
        break;
    }

    entries[..end]
        .iter()
        .map(|entry| TranscriptMessage {
            message_id: entry.message_id.clone(),
            message: (*entry.message).clone(),
            origin: entry.origin,
        })
        .collect()
}

/// 谱系遍历错误映射到鉴权 API 错误:环是元数据损坏(internal),parent 解析错误原样透传。
fn parent_chain_walk_api_error(error: ParentChainWalkError<SessionApiError>) -> SessionApiError {
    match error {
        ParentChainWalkError::Cycle(cycle) => SessionApiError::internal_msg(cycle.to_string()),
        ParentChainWalkError::Resolve(error) => error,
    }
}

pub(crate) fn map_turn_schedule_error(error: TurnScheduleError) -> SessionApiError {
    match error {
        TurnScheduleError::TurnAlreadyRunning | TurnScheduleError::QueueFull { .. } => {
            SessionApiError::SessionBusy(error.to_string())
        },
        TurnScheduleError::NoActiveTurn => SessionApiError::NoActiveTurn(error.to_string()),
        TurnScheduleError::EmptyInput | TurnScheduleError::InputTooLarge { .. } => {
            SessionApiError::InvalidInput(error.to_string())
        },
        TurnScheduleError::SessionNotFound(message) => SessionApiError::NotFound(message),
        TurnScheduleError::SessionManager(error) => map_session_storage_error(error),
        error => SessionApiError::internal(error),
    }
}

pub(crate) fn map_session_storage_error(error: SessionManagerError) -> SessionApiError {
    match error {
        error if error.is_not_found() => SessionApiError::NotFound(error.to_string()),
        SessionManagerError::InvalidCursor(message)
        | SessionManagerError::InvalidRequest(message) => SessionApiError::InvalidInput(message),
        SessionManagerError::Storage(astrcode_storage::StorageError::Unsupported(reason)) => {
            SessionApiError::Unsupported(reason)
        },
        error => SessionApiError::internal(error),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::{LlmContent, LlmMessage, LlmRole};
    use astrcode_session_projection::SequencedLlmMessage;

    use super::*;

    fn shared(message: LlmMessage) -> SequencedLlmMessage {
        SequencedLlmMessage {
            updated_seq: 1,
            message_id: None,
            message: Arc::new(message),
            origin: None,
        }
    }

    #[test]
    fn completed_fork_prefix_strips_in_flight_tool_batch_and_keeps_completed_history() {
        let entries = vec![
            shared(LlmMessage::user("inspect repo")),
            shared(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "read-1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({ "path": "Cargo.toml" }),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            shared(LlmMessage::tool("read", "read-1", "[workspace]", false)),
            shared(LlmMessage::assistant("ready to delegate")),
            shared(LlmMessage::user("delegate deep check")),
            shared(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "agent-1".into(),
                        name: "agent".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "agent-2".into(),
                        name: "agent".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                ],
                name: None,
                reasoning_content: None,
            }),
            // Only agent-1 has settled; agent-2 is still in flight.
            shared(LlmMessage::tool("agent", "agent-1", "done", false)),
        ];

        let prefix = completed_fork_prefix(&entries);
        assert_eq!(prefix.len(), 5);
        assert_eq!(prefix[0].message.role, LlmRole::User);
        assert_eq!(prefix[4].message.role, LlmRole::User);
    }

    #[test]
    fn terminal_payload_keeps_child_identity_and_outcome() {
        let child = SessionId::from("child-session");
        match astrcode_session::payload::agent_session_completed_payload(
            child.clone(),
            "done".into(),
        ) {
            DurableEventPayload::AgentSessionSettled {
                child_session_id,
                outcome: astrcode_core::event::AgentSessionOutcome::Completed { summary },
            } => {
                assert_eq!(child_session_id, child);
                assert_eq!(summary, "done");
            },
            _ => panic!("expected completed child settlement"),
        }
    }

    #[test]
    fn map_turn_schedule_error_preserves_structured_api_error_variants() {
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::TurnAlreadyRunning),
            SessionApiError::SessionBusy(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::QueueFull { max: 32 }),
            SessionApiError::SessionBusy(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::NoActiveTurn),
            SessionApiError::NoActiveTurn(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::EmptyInput),
            SessionApiError::InvalidInput(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::InputTooLarge { actual: 2, max: 1 }),
            SessionApiError::InvalidInput(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::SessionNotFound("s1".into())),
            SessionApiError::NotFound(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::SessionManager(
                SessionManagerError::InvalidRequest("bad".into())
            )),
            SessionApiError::InvalidInput(_)
        ));
    }
}
