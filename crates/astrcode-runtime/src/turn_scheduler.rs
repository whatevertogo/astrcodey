//! Active execution 唯一 owner：输入投递、队列、registry、统一 `TurnOwner` 收口与 stale repair。
//!
//! # 输入投递（[`InputDelivery`]）
//!
//! 所有用户输入进入运行中的 session，应经 [`Self::deliver_input`] 并显式选择策略：
//!
//! | 策略 | running | settling | idle | 典型调用方 |
//! |------|---------|----------|------|------------|
//! | [`InputDelivery::StartNew`] | busy | busy | 开 turn | 测试、必须独占 turn 的路径 |
//! | [`InputDelivery::InjectOnly`] | durable `UserInputAccepted`（归属活跃 `turn_id`） | no active turn | no active turn | HTTP `POST .../inject`、扩展 `defer_context` |
//! | [`InputDelivery::InjectIfRunningElseStart`] | durable `UserInputAccepted`（归属活跃 `turn_id`） | 等待收口后开新 turn | 开 turn | `SessionOperations::inject_message`、子 session 完成通知 |
//! | [`InputDelivery::QueueIfRunningElseStart`] | durable pending FIFO | durable pending FIFO（由收口中的 `TurnOwner` 紧接着拉起） | 开 turn | HTTP/ACP `submit_input`、扩展 `queue_or_start` |
//! | [`InputDelivery::InterruptAndStart`] | 中止当前 turn 后开新 turn | 等待收口后开新 turn | 开 turn | 打断并重新提问 |
//!
//! **Steer** 不是独立策略：inject 与 queue 共用 accepted→absorbed 管线——接受时只落
//! `UserInputAccepted`（不进 transcript），由被归属的 turn 在 agent step 边界按
//! `accepted_seq` 吸收为 `UserMessage`（见 `astrcode_session::steer`）。
//!
//! 所有活跃 turn（普通会话与子会话、同步与后台、队列续跑与崩溃恢复）均由唯一
//! `TurnOwner` 驱动直至 durable 收口完成。

mod delivery;
mod lifecycle;
mod queue;
mod runner;

use std::{future::Future, sync::Arc};

use astrcode_core::{event::Phase, types::*, user_input::UserInput};
use astrcode_session::{SessionError, TurnOutput};
use thiserror::Error;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    delivery_gates::{SessionDeliveryGates, SessionOperationGuard, SessionStartLease},
    queue_drains::QueueDrainTracker,
    session_manager::{SessionManager, SessionManagerError},
    task_utils::{OwnedTaskAdmission, OwnedTaskSet},
    turn_registry::{ChildTurnPolicy, TurnControl, TurnRegistry, TurnReservation},
};

/// Turn 调度层错误（会话是否存在、是否已有 turn 在跑等）。
#[derive(Debug, Error)]
pub enum TurnScheduleError {
    #[error("A turn is already running")]
    TurnAlreadyRunning,
    #[error("No active turn")]
    NoActiveTurn,
    #[error("pending input queue is full ({max} items)")]
    QueueFull { max: usize },
    #[error("prompt must contain text or an attachment")]
    EmptyInput,
    #[error("prompt text is too large ({actual} bytes, max {max} bytes)")]
    InputTooLarge { actual: usize, max: usize },
    #[error("Session not found: {0}")]
    SessionNotFound(String),
    #[error(transparent)]
    SessionManager(#[from] crate::session_manager::SessionManagerError),
    #[error(transparent)]
    Session(SessionError),
    #[error(transparent)]
    Turn(#[from] astrcode_session::TurnError),
    #[error("event emit failed")]
    EventEmit(#[source] SessionError),
    #[error("turn settlement failed: {0}")]
    SettlementFailed(String),
    #[error(
        "session {session_id} was recycled, but updating its parent relation failed \
         ({relation_error}) and restoring the session also failed ({restore_error})"
    )]
    RecycleRelationRollbackFailed {
        session_id: SessionId,
        relation_error: String,
        restore_error: String,
    },
    #[error(
        "session {session_id} was deleted, but updating its parent {parent_session_id} failed: \
         {relation_error}"
    )]
    DeleteRelationUpdateFailed {
        session_id: SessionId,
        parent_session_id: SessionId,
        relation_error: String,
    },
    #[error(
        "parent session {parent_session_id} has a conflicting relation for child \
         {child_session_id}: expected {expected}, found {actual}"
    )]
    ChildRelationConflict {
        parent_session_id: SessionId,
        child_session_id: SessionId,
        expected: String,
        actual: String,
    },
    #[error("completion ownership was lost for session {session_id}, turn {turn_id}")]
    CompletionOwnershipLost {
        session_id: SessionId,
        turn_id: TurnId,
    },
    #[error("server background tasks are shutting down")]
    BackgroundTasksClosed,
}

/// 输入投递策略（见模块文档「输入投递」表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDelivery {
    /// 必须 idle；否则 busy。
    StartNew,
    /// 必须处于 `Running`；否则返回 [`TurnScheduleError::NoActiveTurn`]。
    InjectOnly,
    /// `Running` 时落归属当前 turn 的 durable `UserInputAccepted`（mid-turn steer）；
    /// `Settling` 时等待收口后开新 turn；`Idle` 时开 turn。
    InjectIfRunningElseStart,
    /// `Running` / `Settling` / `Reserved` 时入队，当前 turn 收口后 FIFO 开新 turn；`Idle` 时开
    /// turn。
    QueueIfRunningElseStart,
    /// 先中止当前 turn，再以新输入启动 turn。
    InterruptAndStart,
}

/// 输入投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Started {
        turn_id: TurnId,
    },
    /// 输入已 durable 接受并归属该 turn（`UserInputAccepted`）；进入 transcript 的
    /// `UserMessage` 由该 turn 在下一 step 边界吸收时提交。
    Injected {
        turn_id: TurnId,
    },
    Queued {
        queue_len: usize,
    },
}

/// 启动子会话 turn 后的返回句柄。
pub(crate) enum ChildTurnLaunch {
    Backgrounded {
        turn_id: TurnId,
    },
    AwaitingOutput {
        output_rx: oneshot::Receiver<Result<TurnOutput, TurnScheduleError>>,
    },
}

pub(super) struct ReservedExecution {
    pub(super) session_id: SessionId,
    pub(super) turn_id: TurnId,
    pub(super) input: UserInput,
    pub(super) accepted_seq: Option<u64>,
    pub(super) child: Option<ChildTurnPolicy>,
    pub(super) control: Arc<TurnControl>,
    pub(super) reservation: TurnReservation,
    pub(super) _start_lease: SessionStartLease,
}

pub(super) struct StartExecutionFailure {
    pub(super) error: TurnScheduleError,
    pub(super) _reservation: Option<TurnReservation>,
    pub(super) _start_lease: SessionStartLease,
}

pub(super) struct CompletionWatch {
    pub(super) source: &'static str,
    pub(super) completion_tx: Option<oneshot::Sender<TurnCompletion>>,
    pub(super) output_tx: Option<oneshot::Sender<Result<TurnOutput, TurnScheduleError>>>,
}

impl CompletionWatch {
    pub(super) fn detached(source: &'static str) -> Self {
        Self {
            source,
            completion_tx: None,
            output_tx: None,
        }
    }
}

/// Turn 完成结果，供等待请求完成的传输层与空闲 recap 监听器使用。
#[derive(Debug, Clone)]
pub enum TurnCompletion {
    Completed {
        finish_reason: String,
    },
    Cancelled,
    Failed {
        error: String,
    },
    /// completion 通道关闭或 task 异常，未拿到 turn 结果。
    Dropped,
}

/// 对外 execution 查询视图（durable session snapshot + 热路径 registry + 队列深度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionExecutionView {
    pub phase: Phase,
    pub active_turn_id: Option<TurnId>,
    pub queued_inputs: usize,
    pub message_count: usize,
}

pub const MAX_PENDING_INPUTS_PER_SESSION: usize = 32;
pub const MAX_PROMPT_TEXT_BYTES: usize = 1024 * 1024;
pub(super) const FORCE_KILL_GRACE_MS: u64 = 1500;
pub(super) const FINALIZATION_RETRY_INITIAL_MS: u64 = 100;
pub(super) const FINALIZATION_RETRY_MAX_MS: u64 = 5_000;
pub(super) const MAX_NON_TRANSIENT_FINALIZATION_RETRIES: u32 = 5;

#[derive(Clone)]
pub struct TurnScheduler {
    pub(super) session_manager: Arc<SessionManager>,
    pub(super) registry: Arc<TurnRegistry>,
    pub(super) queue_drains: Arc<QueueDrainTracker>,
    pub(super) delivery_gates: Arc<SessionDeliveryGates>,
    owned_tasks: Arc<OwnedTaskSet>,
    pub(super) background_shutdown: CancellationToken,
}

impl TurnScheduler {
    pub fn new(session_manager: Arc<SessionManager>) -> Arc<Self> {
        Arc::new(Self {
            owned_tasks: Arc::clone(session_manager.owned_tasks()),
            session_manager,
            registry: Arc::new(TurnRegistry::new()),
            queue_drains: Arc::new(QueueDrainTracker::default()),
            delivery_gates: Arc::new(SessionDeliveryGates::default()),
            background_shutdown: CancellationToken::new(),
        })
    }

    pub(crate) fn admit_owned(&self) -> Result<OwnedTaskAdmission, TurnScheduleError> {
        self.owned_tasks
            .admit()
            .map_err(|_| TurnScheduleError::BackgroundTasksClosed)
    }

    pub(crate) fn spawn_owned_named(
        &self,
        name: &'static str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<()>, TurnScheduleError> {
        self.owned_tasks
            .spawn_named(name, task)
            .map_err(|_| TurnScheduleError::BackgroundTasksClosed)
    }

    fn stop_task_admission(&self) {
        self.owned_tasks.stop_accepting();
    }

    async fn wait_for_task_admissions(&self) {
        self.owned_tasks.wait_for_admissions().await;
    }

    pub(crate) async fn close_and_wait(&self) {
        self.owned_tasks.close_and_wait().await;
    }

    pub async fn shutdown_background_tasks(&self) {
        self.stop_task_admission();
        self.background_shutdown.cancel();
        self.request_all_turn_shutdowns();

        self.wait_for_task_admissions().await;
        self.request_all_turn_shutdowns();

        if !self.registry.active_session_ids().is_empty() {
            let grace_deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(FORCE_KILL_GRACE_MS);
            loop {
                let notified = self.registry.notified_change();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.registry.active_session_ids().is_empty() {
                    break;
                }
                if tokio::time::timeout_at(grace_deadline, notified)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            for session_id in self.registry.active_session_ids() {
                if let Some(turn_id) = self.registry.active_turn_id(&session_id) {
                    self.registry.force_kill_if_running(&session_id, &turn_id);
                }
            }
        }

        // 所有 TurnOwner（含普通与子会话收口、瞬态重试）均归属 owned_tasks，统一等待排空。
        self.close_and_wait().await;
        if !self.registry.active_session_ids().is_empty() {
            tracing::error!(
                remaining = self.registry.active_session_ids().len(),
                "shutdown completed with unfinished session owners"
            );
        }
    }

    fn request_all_turn_shutdowns(&self) {
        for session_id in self.registry.active_session_ids() {
            self.registry.request_shutdown(&session_id);
        }
    }

    pub fn has_active_turn(&self, session_id: &SessionId) -> bool {
        self.registry.has_active(session_id)
    }

    pub(crate) async fn sync_durable_events_required(
        &self,
        session_id: &SessionId,
    ) -> Result<(), TurnScheduleError> {
        self.session_manager
            .sync_durable_events_required(session_id)
            .await
            .map_err(TurnScheduleError::SessionManager)
    }

    /// 统一的 execution 状态查询。
    pub(crate) async fn execution_view(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionExecutionView, TurnScheduleError> {
        let active_turn_id = self.registry.active_turn_id(session_id);
        let state = self
            .session_manager
            .read_model(session_id)
            .await
            .map_err(|error| map_session_lookup_error(session_id, error))?;
        let queued_inputs = state.execution.pending_inputs.len();
        Ok(SessionExecutionView {
            phase: state.execution.phase,
            active_turn_id,
            queued_inputs,
            message_count: state.model_context.messages.len(),
        })
    }

    /// 启动由 `TurnOwner` 托管的 turn，并返回首轮完成通知。
    pub(crate) async fn start_tracked_with_completion(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<(TurnId, oneshot::Receiver<TurnCompletion>), TurnScheduleError> {
        let operation = self.begin_session_operation(&session_id).await?;
        self.start_tracked_with_completion_in_operation(operation, input)
            .await
    }

    /// 在调用方已持有 [`SessionOperationGuard`] 时启动由 `TurnOwner` 托管的 turn。
    pub(crate) async fn start_tracked_with_completion_in_operation(
        &self,
        operation: SessionOperationGuard,
        input: UserInput,
    ) -> Result<(TurnId, oneshot::Receiver<TurnCompletion>), TurnScheduleError> {
        let (completion_tx, completion_rx) = oneshot::channel();
        let turn_id = self
            .launch_turn_in_operation(
                operation,
                input,
                None,
                CompletionWatch {
                    source: "tracked",
                    completion_tx: Some(completion_tx),
                    output_tx: None,
                },
            )
            .await?;
        Ok((turn_id, completion_rx))
    }

    /// 启动由 `TurnOwner` 托管的 turn，并在 durable 收口后返回 turn 输出。
    pub(crate) async fn start_tracked_with_output(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<
        (
            TurnId,
            oneshot::Receiver<Result<TurnOutput, TurnScheduleError>>,
        ),
        TurnScheduleError,
    > {
        let operation = self.begin_session_operation(&session_id).await?;
        let (output_tx, output_rx) = oneshot::channel();
        let turn_id = self
            .launch_turn_in_operation(
                operation,
                input,
                None,
                CompletionWatch {
                    source: "tracked-output",
                    completion_tx: None,
                    output_tx: Some(output_tx),
                },
            )
            .await?;
        Ok((turn_id, output_rx))
    }

    /// 统一的子会话 turn 启动入口（同步 / 后台共用唯一 `TurnOwner` 收口路径）。
    pub(crate) async fn start_child_turn(
        &self,
        target_session_id: SessionId,
        input: UserInput,
        policy: ChildTurnPolicy,
        wait_for_result: bool,
    ) -> Result<ChildTurnLaunch, TurnScheduleError> {
        let operation = self.begin_session_operation(&target_session_id).await?;
        if wait_for_result {
            let (output_tx, output_rx) = oneshot::channel();
            let _turn_id = self
                .launch_turn_in_operation(
                    operation,
                    input,
                    Some(policy),
                    CompletionWatch {
                        source: "child-sync",
                        completion_tx: None,
                        output_tx: Some(output_tx),
                    },
                )
                .await?;
            Ok(ChildTurnLaunch::AwaitingOutput { output_rx })
        } else {
            let turn_id = self
                .launch_turn_in_operation(
                    operation,
                    input,
                    Some(policy),
                    CompletionWatch::detached("child-background"),
                )
                .await?;
            Ok(ChildTurnLaunch::Backgrounded { turn_id })
        }
    }

    /// 所有 turn 启动的唯一内部入口：gate 内校验并预留，gate 外 submit 并挂起唯一 `TurnOwner`。
    pub(super) async fn launch_turn_in_operation(
        &self,
        operation: SessionOperationGuard,
        input: UserInput,
        child: Option<ChildTurnPolicy>,
        watch: CompletionWatch,
    ) -> Result<TurnId, TurnScheduleError> {
        let admission = self.admit_owned()?;
        let reserved = self.reserve_new_execution(&operation, input, child).await?;
        drop(operation);
        self.start_reserved_and_spawn_owner(admission, reserved, watch)
            .await
            .map_err(|failure| failure.error)
    }

    async fn reserve_new_execution(
        &self,
        operation: &SessionOperationGuard,
        input: UserInput,
        child: Option<ChildTurnPolicy>,
    ) -> Result<ReservedExecution, TurnScheduleError> {
        validate_user_input(&input)?;
        let session_id = operation.session_id();
        self.ensure_no_pending_inputs(session_id).await?;
        self.reserve_execution(operation, input, None, child)
    }

    pub(super) fn reserve_execution(
        &self,
        operation: &SessionOperationGuard,
        input: UserInput,
        accepted_seq: Option<u64>,
        child: Option<ChildTurnPolicy>,
    ) -> Result<ReservedExecution, TurnScheduleError> {
        let session_id = operation.session_id().clone();
        if self.registry.has_active(&session_id) {
            return Err(TurnScheduleError::TurnAlreadyRunning);
        }
        let turn_id = new_turn_id();
        let (reservation, control) = self
            .registry
            .reserve(session_id.clone(), turn_id.clone(), child.clone())
            .ok_or(TurnScheduleError::TurnAlreadyRunning)?;
        Ok(ReservedExecution {
            session_id,
            turn_id,
            input,
            accepted_seq,
            child,
            control,
            reservation,
            _start_lease: operation.start_lease(),
        })
    }

    async fn start_reserved_seed(
        &self,
        reserved: ReservedExecution,
        watch: CompletionWatch,
    ) -> Result<(runner::TurnOwnerSeed, SessionStartLease), Box<StartExecutionFailure>> {
        let ReservedExecution {
            session_id,
            turn_id,
            input,
            accepted_seq,
            child,
            control,
            reservation,
            _start_lease,
        } = reserved;

        tracing::info!(
            session_id = %session_id,
            text_len = input.text.len(),
            attachment_count = input.attachments.len(),
            "scheduler: submit turn"
        );

        let session = match self.session_manager.open(session_id.clone()).await {
            Ok(session) => session,
            Err(error) => {
                return Err(Box::new(StartExecutionFailure {
                    error: map_session_lookup_error(&session_id, error),
                    _reservation: Some(reservation),
                    _start_lease,
                }));
            },
        };

        let handle = match session.submit(input, turn_id.clone(), accepted_seq).await {
            Ok(handle) => handle,
            Err(error) => {
                tracing::error!(session_id = %session_id, %error, "session.submit failed");
                return Err(Box::new(StartExecutionFailure {
                    error: TurnScheduleError::Turn(error),
                    _reservation: Some(reservation),
                    _start_lease,
                }));
            },
        };

        let session_arc = Arc::new(session);
        if !reservation.activate(handle.shutdown_handle(), session_arc) {
            handle.force_kill();
            return Err(Box::new(StartExecutionFailure {
                error: TurnScheduleError::TurnAlreadyRunning,
                _reservation: None,
                _start_lease,
            }));
        }

        Ok((
            runner::TurnOwnerSeed {
                session_id,
                turn_id,
                handle,
                control,
                child,
                watch,
            },
            _start_lease,
        ))
    }

    pub(super) async fn start_reserved_and_spawn_owner(
        &self,
        admission: OwnedTaskAdmission,
        reserved: ReservedExecution,
        watch: CompletionWatch,
    ) -> Result<TurnId, Box<StartExecutionFailure>> {
        let (seed, start_lease) = self.start_reserved_seed(reserved, watch).await?;
        let turn_id = seed.turn_id.clone();
        self.spawn_turn_owner(admission, seed);
        // `SessionStartLease` 在 `TurnOwner` 成功注册并拉起后才释放，保证 `wait_for_starts`
        // 结束后不会出现无 owner 的活跃 turn。
        drop(start_lease);
        Ok(turn_id)
    }

    fn spawn_turn_owner(&self, admission: OwnedTaskAdmission, seed: runner::TurnOwnerSeed) {
        let scheduler = self.clone();
        let source = seed.watch.source;
        admission.spawn_named(source, async move {
            scheduler.run_turn_owner(seed).await;
        });
    }
}

pub(super) fn is_session_not_found_error(error: &TurnScheduleError) -> bool {
    match error {
        TurnScheduleError::SessionNotFound(_) => true,
        TurnScheduleError::SessionManager(err) => err.is_not_found(),
        TurnScheduleError::Session(err) | TurnScheduleError::EventEmit(err) => {
            crate::session_manager::is_session_error_not_found(err)
        },
        _ => false,
    }
}

fn is_transient_storage_error(error: &astrcode_storage::StorageError) -> bool {
    error.is_retryable()
        || matches!(
            error,
            astrcode_storage::StorageError::LockError(_)
                | astrcode_storage::StorageError::DurabilityUncertain { .. }
        )
}

fn is_transient_session_error(error: &SessionError) -> bool {
    error.is_retryable()
        || match error {
            SessionError::Storage(storage) => is_transient_storage_error(storage),
            SessionError::EventPublish(astrcode_session::SessionEventPublishError::Storage(
                storage,
            )) => is_transient_storage_error(storage),
            SessionError::RuntimeUnstable { .. } => true,
            _ => false,
        }
}

pub(super) fn is_transient_finalization_error(error: &TurnScheduleError) -> bool {
    match error {
        TurnScheduleError::Session(err) | TurnScheduleError::EventEmit(err) => {
            is_transient_session_error(err)
        },
        TurnScheduleError::SessionManager(SessionManagerError::Session(err)) => {
            is_transient_session_error(err)
        },
        TurnScheduleError::SessionManager(SessionManagerError::Storage(storage)) => {
            is_transient_storage_error(storage)
        },
        _ => false,
    }
}

pub(super) fn map_session_lookup_error(
    session_id: &SessionId,
    error: SessionManagerError,
) -> TurnScheduleError {
    if error.is_not_found() {
        TurnScheduleError::SessionNotFound(format!("{session_id}: {error}"))
    } else {
        TurnScheduleError::SessionManager(error)
    }
}

pub(super) fn validate_user_input(input: &UserInput) -> Result<(), TurnScheduleError> {
    if !input.can_submit() {
        return Err(TurnScheduleError::EmptyInput);
    }
    let len = input.text.len();
    if len > MAX_PROMPT_TEXT_BYTES {
        return Err(TurnScheduleError::InputTooLarge {
            actual: len,
            max: MAX_PROMPT_TEXT_BYTES,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_session_lookup_error_preserves_non_not_found_storage_errors() {
        let session_id = SessionId::from("s1");
        let not_found = SessionManagerError::Storage(astrcode_storage::StorageError::NotFound(
            session_id.clone(),
        ));
        assert!(matches!(
            map_session_lookup_error(&session_id, not_found),
            TurnScheduleError::SessionNotFound(_)
        ));

        let io_error = SessionManagerError::Storage(astrcode_storage::StorageError::Io(
            std::io::Error::other("disk error"),
        ));
        assert!(matches!(
            map_session_lookup_error(&session_id, io_error),
            TurnScheduleError::SessionManager(SessionManagerError::Storage(
                astrcode_storage::StorageError::Io(_)
            ))
        ));
    }
}
