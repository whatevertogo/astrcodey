//! TurnRegistry — 统一的活跃 turn 进程控制索引（唯一状态源为 `Reserved → Running → Settling`）。
//!
//! 只存进程控制句柄、子会话绑定策略与收口协调原语，不存业务 transcript。
//! 进程重启后 registry 为空，由 `TurnScheduler::repair_stale()` 从 durable 事件重建一致性。

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use astrcode_core::types::{SessionId, TurnId};
use astrcode_session::{Session, TurnShutdownHandle};
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};

use crate::child_session::ChildCleanup;

/// 绑定在活跃 turn 上的子会话收口策略。
#[derive(Debug, Clone)]
pub(crate) struct ChildTurnPolicy {
    pub(crate) parent_session_id: SessionId,
    pub(crate) cleanup: ChildCleanup,
    pub(crate) notify_parent_on_complete: Option<String>,
    pub(crate) tool_call_id: Option<String>,
}

/// `TurnOwner` 的收口进度广播。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettlementSignal {
    InProgress,
    /// 单次持久收口失败（`TurnOwner` 将在后台退避重试，调用方可即时感知或触发重试）。
    AttemptFailed {
        attempt: u64,
        error: String,
    },
    /// `TurnOwner` 已完成持久收口并退出 `TurnRegistry`。
    Settled {
        parent_terminal_persisted: bool,
    },
}

/// 活跃 turn 与外部控制方（`abort` / `InterruptAndStart` / `close_session_tree` / `deliver_input`）
/// 共享的收口协调原语。
pub(crate) struct TurnControl {
    takeover_count: AtomicUsize,
    takeover_notify: Notify,
    retry_now: Notify,
    suppress_notification: AtomicBool,
    failed_attempts: AtomicU64,
    settlement_tx: watch::Sender<SettlementSignal>,
    settlement_rx: watch::Receiver<SettlementSignal>,
}

impl TurnControl {
    pub(crate) fn new() -> Arc<Self> {
        let (settlement_tx, settlement_rx) = watch::channel(SettlementSignal::InProgress);
        Arc::new(Self {
            takeover_count: AtomicUsize::new(0),
            takeover_notify: Notify::new(),
            retry_now: Notify::new(),
            suppress_notification: AtomicBool::new(false),
            failed_attempts: AtomicU64::new(0),
            settlement_tx,
            settlement_rx,
        })
    }

    pub(crate) fn suppress_parent_notification(&self) {
        self.suppress_notification.store(true, Ordering::Release);
    }

    pub(crate) fn is_parent_notification_suppressed(&self) -> bool {
        self.suppress_notification.load(Ordering::Acquire)
    }

    /// 声明外部调用方已持有该 session 的 `SessionOperationGuard`（或 `SessionClosure`），
    /// 指示 `TurnOwner` 在持久收口完成后跳过锁 gate、直接摘表交权；Drop 时自动解除。
    pub(crate) fn arm_external_takeover(self: &Arc<Self>) -> ExternalTakeoverGuard {
        self.takeover_count.fetch_add(1, Ordering::AcqRel);
        self.takeover_notify.notify_waiters();
        ExternalTakeoverGuard {
            control: Arc::clone(self),
        }
    }

    pub(crate) fn is_external_takeover_active(&self) -> bool {
        self.takeover_count.load(Ordering::Acquire) > 0
    }

    pub(crate) async fn wait_external_takeover(&self) {
        loop {
            let notified = self.takeover_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_external_takeover_active() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn trigger_retry_now(&self) {
        self.retry_now.notify_one();
    }

    pub(crate) fn retry_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.retry_now.notified()
    }

    pub(crate) fn subscribe_settlement(&self) -> watch::Receiver<SettlementSignal> {
        self.settlement_rx.clone()
    }

    #[cfg(test)]
    pub(crate) fn settlement_snapshot(&self) -> SettlementSignal {
        self.settlement_rx.borrow().clone()
    }

    pub(crate) fn failed_attempts(&self) -> u64 {
        self.failed_attempts.load(Ordering::Acquire)
    }

    pub(crate) fn mark_attempt_failed(&self, error: String) {
        let attempt = self.failed_attempts.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self
            .settlement_tx
            .send(SettlementSignal::AttemptFailed { attempt, error });
    }

    pub(crate) fn mark_settled(&self, parent_terminal_persisted: bool) {
        let _ = self.settlement_tx.send(SettlementSignal::Settled {
            parent_terminal_persisted,
        });
    }
}

/// 外部持 gate 等待 `TurnOwner` 收口时的作用域守卫；Drop 自动解除接管标记。
pub(crate) struct ExternalTakeoverGuard {
    control: Arc<TurnControl>,
}

impl Drop for ExternalTakeoverGuard {
    fn drop(&mut self) {
        self.control.takeover_count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `deliver_input` 看到的单次快照分类。
pub(crate) enum ActiveDeliveryState {
    Idle,
    Reserved,
    Running {
        turn_id: TurnId,
        session: Arc<Session>,
    },
    Settling {
        control: Arc<TurnControl>,
    },
}

/// 外部停机/中止操作看到的活跃 turn 控制视图。
pub(crate) struct ActiveTurnControl {
    pub(crate) turn_id: TurnId,
    pub(crate) control: Arc<TurnControl>,
    pub(crate) is_settling: bool,
}

/// 父 `abort` 原子分类后的子会话目标。
pub(crate) struct CascadeAbortTarget {
    pub(crate) session_id: SessionId,
    pub(crate) turn_id: TurnId,
    pub(crate) child: ChildTurnPolicy,
    /// 分类瞬间已观测到的历史失败次数，用于区分“本次中止触发的新失败”与“上次重试残留的旧失败”。
    pub(crate) initial_failure_attempt: u64,
    /// `true` 表示该子会话在被父级 `abort` 分类时仍在运行（或前次 cascade 尚未收口），
    /// 应按 `aborted` + `Recycle` 结算并计入 cancelled；`false` 表示此前已进入自然收口。
    pub(crate) cancelled: bool,
}

struct TurnSlot {
    turn_id: TurnId,
    child: Option<ChildTurnPolicy>,
    control: Arc<TurnControl>,
    state: TurnSlotState,
}

enum TurnSlotState {
    Reserved {
        cancel_requested: bool,
        cascade_aborted: bool,
    },
    Running {
        shutdown: TurnShutdownHandle,
        session: Arc<Session>,
        cascade_aborted: bool,
    },
    Settling {
        cascade_aborted: bool,
    },
}

pub(crate) struct TurnReservation {
    registry: Arc<TurnRegistry>,
    session_id: SessionId,
    turn_id: TurnId,
    control: Arc<TurnControl>,
    armed: bool,
}

#[derive(Default)]
pub struct TurnRegistry {
    entries: Mutex<HashMap<SessionId, TurnSlot>>,
    state_changed: Notify,
}

impl TurnRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            state_changed: Notify::new(),
        }
    }

    pub(crate) fn notified_change(&self) -> tokio::sync::futures::Notified<'_> {
        self.state_changed.notified()
    }

    /// 在任何 session I/O 前预留 turn ownership。
    pub(crate) fn reserve(
        self: &Arc<Self>,
        session_id: SessionId,
        turn_id: TurnId,
        child: Option<ChildTurnPolicy>,
    ) -> Option<(TurnReservation, Arc<TurnControl>)> {
        let control = TurnControl::new();
        {
            let mut entries = self.entries.lock();
            if entries.contains_key(&session_id) {
                return None;
            }
            entries.insert(
                session_id.clone(),
                TurnSlot {
                    turn_id: turn_id.clone(),
                    child,
                    control: Arc::clone(&control),
                    state: TurnSlotState::Reserved {
                        cancel_requested: false,
                        cascade_aborted: false,
                    },
                },
            );
        }
        self.state_changed.notify_waiters();
        Some((
            TurnReservation {
                registry: Arc::clone(self),
                session_id,
                turn_id,
                control: Arc::clone(&control),
                armed: true,
            },
            control,
        ))
    }

    /// 将活跃 turn 从 `Running` 原子切换到 `Settling`，并返回是否已被父级 cascade abort 分类。
    ///
    /// 该切换与 [`Self::request_cascade_abort`] 在同一把锁下互斥：谁先执行，谁定格分类。
    pub(crate) fn begin_settling(&self, session_id: &SessionId, turn_id: &TurnId) -> Option<bool> {
        let cascade_aborted = {
            let mut entries = self.entries.lock();
            let slot = entries
                .get_mut(session_id)
                .filter(|slot| &slot.turn_id == turn_id)?;
            let cascade_aborted = match slot.state {
                TurnSlotState::Reserved {
                    cascade_aborted, ..
                }
                | TurnSlotState::Running {
                    cascade_aborted, ..
                }
                | TurnSlotState::Settling { cascade_aborted } => cascade_aborted,
            };
            slot.state = TurnSlotState::Settling { cascade_aborted };
            cascade_aborted
        };
        self.state_changed.notify_waiters();
        Some(cascade_aborted)
    }

    /// 仅在 `turn_id` 匹配时移除。
    pub(crate) fn remove_if_matches(&self, session_id: &SessionId, turn_id: &TurnId) -> Option<()> {
        let removed = {
            let mut entries = self.entries.lock();
            if entries
                .get(session_id)
                .is_some_and(|slot| &slot.turn_id == turn_id)
            {
                entries.remove(session_id).map(|_| ())
            } else {
                None
            }
        };
        if removed.is_some() {
            self.state_changed.notify_waiters();
        }
        removed
    }

    /// 请求活跃 turn 协作式 shutdown，不移除 registry。
    pub(crate) fn request_shutdown(&self, session_id: &SessionId) -> Option<TurnId> {
        let (turn_id, shutdown) = {
            let mut entries = self.entries.lock();
            let slot = entries.get_mut(session_id)?;
            match &mut slot.state {
                TurnSlotState::Reserved {
                    cancel_requested, ..
                } => {
                    *cancel_requested = true;
                    return Some(slot.turn_id.clone());
                },
                TurnSlotState::Running { shutdown, .. } => (slot.turn_id.clone(), shutdown.clone()),
                TurnSlotState::Settling { .. } => return None,
            }
        };
        shutdown.request_shutdown();
        Some(turn_id)
    }

    /// 强制终止内层 `TurnLoop` task；外层 `TurnOwner` 保留 registry 所有权并完成收口。
    pub(crate) fn force_kill_if_running(
        &self,
        session_id: &SessionId,
        expected_turn_id: &TurnId,
    ) -> bool {
        let shutdown = {
            let entries = self.entries.lock();
            let Some(slot) = entries.get(session_id) else {
                return false;
            };
            if &slot.turn_id != expected_turn_id {
                return false;
            }
            match &slot.state {
                TurnSlotState::Running { shutdown, .. } => shutdown.clone(),
                TurnSlotState::Reserved { .. } | TurnSlotState::Settling { .. } => return false,
            }
        };
        shutdown.force_kill();
        true
    }

    /// 对单个子会话执行原子 cascade-abort 分类：
    /// - `Reserved` / `Running`：置位 `cascade_aborted = true` 并触发协作 cancel，`cancelled =
    ///   true`；
    /// - `Settling`：保持已有分类（自然收口不覆写，前次未完结的 cascade 维持 `cancelled = true`）。
    pub(crate) fn request_cascade_abort(
        &self,
        session_id: &SessionId,
    ) -> Option<CascadeAbortTarget> {
        let (target, shutdown_to_cancel) = {
            let mut entries = self.entries.lock();
            let slot = entries.get_mut(session_id)?;
            let child = slot.child.clone()?;
            let (cancelled, shutdown_to_cancel) = match &mut slot.state {
                TurnSlotState::Reserved {
                    cancel_requested,
                    cascade_aborted,
                } => {
                    *cancel_requested = true;
                    *cascade_aborted = true;
                    (true, None)
                },
                TurnSlotState::Running {
                    shutdown,
                    cascade_aborted,
                    ..
                } => {
                    *cascade_aborted = true;
                    (true, Some(shutdown.clone()))
                },
                TurnSlotState::Settling { cascade_aborted } => (*cascade_aborted, None),
            };
            (
                CascadeAbortTarget {
                    session_id: session_id.clone(),
                    turn_id: slot.turn_id.clone(),
                    child,
                    initial_failure_attempt: slot.control.failed_attempts(),
                    cancelled,
                },
                shutdown_to_cancel,
            )
        };
        if let Some(shutdown) = shutdown_to_cancel {
            shutdown.request_shutdown();
        }
        Some(target)
    }

    /// 列出内存中绑定到指定父会话的直接活跃子会话 ID。
    pub(crate) fn active_children_of(&self, parent_session_id: &SessionId) -> Vec<SessionId> {
        self.entries
            .lock()
            .iter()
            .filter_map(|(sid, slot)| {
                slot.child
                    .as_ref()
                    .filter(|child| &child.parent_session_id == parent_session_id)
                    .map(|_| sid.clone())
            })
            .collect()
    }

    pub(crate) fn delivery_state(&self, session_id: &SessionId) -> ActiveDeliveryState {
        let entries = self.entries.lock();
        let Some(slot) = entries.get(session_id) else {
            return ActiveDeliveryState::Idle;
        };
        match &slot.state {
            TurnSlotState::Reserved { .. } => ActiveDeliveryState::Reserved,
            TurnSlotState::Running { session, .. } => ActiveDeliveryState::Running {
                turn_id: slot.turn_id.clone(),
                session: Arc::clone(session),
            },
            TurnSlotState::Settling { .. } => ActiveDeliveryState::Settling {
                control: Arc::clone(&slot.control),
            },
        }
    }

    pub(crate) fn active_control(&self, session_id: &SessionId) -> Option<ActiveTurnControl> {
        let entries = self.entries.lock();
        let slot = entries.get(session_id)?;
        Some(ActiveTurnControl {
            turn_id: slot.turn_id.clone(),
            control: Arc::clone(&slot.control),
            is_settling: matches!(slot.state, TurnSlotState::Settling { .. }),
        })
    }

    pub fn has_active(&self, session_id: &SessionId) -> bool {
        self.entries.lock().contains_key(session_id)
    }

    /// 获取指定 session 的活跃 `turn_id`。
    pub fn active_turn_id(&self, session_id: &SessionId) -> Option<TurnId> {
        self.entries
            .lock()
            .get(session_id)
            .map(|slot| slot.turn_id.clone())
    }

    pub(crate) fn active_session_ids(&self) -> Vec<SessionId> {
        self.entries.lock().keys().cloned().collect()
    }
}

impl TurnReservation {
    pub(crate) fn activate(mut self, shutdown: TurnShutdownHandle, session: Arc<Session>) -> bool {
        let cancel_immediately = {
            let mut entries = self.registry.entries.lock();
            let Some(slot) = entries
                .get_mut(&self.session_id)
                .filter(|slot| slot.turn_id == self.turn_id)
            else {
                return false;
            };
            let TurnSlotState::Reserved {
                cancel_requested,
                cascade_aborted,
            } = slot.state
            else {
                return false;
            };
            slot.state = TurnSlotState::Running {
                shutdown: shutdown.clone(),
                session,
                cascade_aborted,
            };
            cancel_requested
        };
        self.armed = false;
        if cancel_immediately {
            shutdown.request_shutdown();
        }
        self.registry.state_changed.notify_waiters();
        true
    }
}

impl Drop for TurnReservation {
    fn drop(&mut self) {
        if self.armed {
            self.registry
                .remove_if_matches(&self.session_id, &self.turn_id);
            self.control.mark_settled(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        config::{
            EffectiveConfig, ExtensionSettings, LlmSettings, ProviderAuthScheme, ProviderWireFormat,
        },
        llm::LlmProvider,
    };
    use astrcode_extensions::runner::ExtensionRunner;
    use astrcode_session::SessionCreateParams;
    use astrcode_storage::{SessionStore, in_memory::InMemoryEventStore};
    use tokio_util::sync::CancellationToken;

    use super::*;

    fn test_runtime_services() -> Arc<astrcode_session::SessionRuntimeServices> {
        let llm: Arc<dyn LlmProvider> = Arc::new(astrcode_core::llm::testing::PendingLlm);
        let extension_runner = Arc::new(ExtensionRunner::new(std::time::Duration::from_secs(1)));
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
        crate::config_manager::assemble_session_runtime_services(llm, effective, extension_runner)
    }

    async fn make_session(sid: &str) -> Arc<Session> {
        let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::from(sid);
        let runtime = Arc::new(astrcode_session::SessionRuntimeState::new(
            session_id, store,
        ));
        Arc::new(
            Session::create_with_params(SessionCreateParams {
                working_dir: ".".into(),
                model_id: "mock".into(),
                model_override: None,
                parent_session_id: None,
                tool_selection: None,
                source_extension: None,
                extra_system_prompt: None,
                initial_system_prompt: None,
                runtime,
                runtime_services: test_runtime_services(),
            })
            .await
            .unwrap(),
        )
    }

    fn test_shutdown_handle() -> (CancellationToken, TurnShutdownHandle) {
        let token = CancellationToken::new();
        let handle =
            tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(60)).await })
                .abort_handle();
        (token.clone(), TurnShutdownHandle::new(token, handle))
    }

    #[test]
    fn reservation_blocks_duplicate_start_and_rolls_back_on_drop() {
        let registry = Arc::new(TurnRegistry::new());
        let session_id = SessionId::from("session-reserved");
        let (reservation, control) = registry
            .reserve(session_id.clone(), TurnId::from("turn-1"), None)
            .unwrap();

        assert!(registry.has_active(&session_id));
        assert!(
            registry
                .reserve(session_id.clone(), TurnId::from("turn-2"), None)
                .is_none()
        );

        drop(reservation);
        assert!(!registry.has_active(&session_id));
        assert_eq!(
            control.settlement_snapshot(),
            SettlementSignal::Settled {
                parent_terminal_persisted: false
            }
        );
    }

    #[tokio::test]
    async fn cascade_abort_classification_is_atomic_against_settling() {
        let registry = Arc::new(TurnRegistry::new());
        let parent_id = SessionId::from("parent");
        let child_running = SessionId::from("child-running");
        let child_settling = SessionId::from("child-settling");
        let policy = ChildTurnPolicy {
            parent_session_id: parent_id.clone(),
            cleanup: ChildCleanup::Keep,
            notify_parent_on_complete: None,
            tool_call_id: None,
        };

        // Case 1: Running -> cascade abort wins before begin_settling
        let (res1, _) = registry
            .reserve(
                child_running.clone(),
                TurnId::from("t1"),
                Some(policy.clone()),
            )
            .unwrap();
        let (token1, shutdown1) = test_shutdown_handle();
        assert!(res1.activate(shutdown1, make_session("child-running").await));
        let target1 = registry.request_cascade_abort(&child_running).unwrap();
        assert!(target1.cancelled);
        assert!(token1.is_cancelled());
        assert_eq!(
            registry.begin_settling(&child_running, &TurnId::from("t1")),
            Some(true)
        );

        // Case 2: begin_settling wins before cascade abort
        let (res2, _) = registry
            .reserve(child_settling.clone(), TurnId::from("t2"), Some(policy))
            .unwrap();
        let (token2, shutdown2) = test_shutdown_handle();
        assert!(res2.activate(shutdown2, make_session("child-settling").await));
        assert_eq!(
            registry.begin_settling(&child_settling, &TurnId::from("t2")),
            Some(false)
        );
        let target2 = registry.request_cascade_abort(&child_settling).unwrap();
        assert!(!target2.cancelled);
        assert!(!token2.is_cancelled());
    }

    #[tokio::test]
    async fn remove_if_matches_only_removes_matching_turn() {
        let registry = Arc::new(TurnRegistry::new());
        let sid = SessionId::from("session-1");
        let turn_id = TurnId::from("turn-1");
        let session = make_session("session-1").await;

        let (reservation, _) = registry
            .reserve(sid.clone(), turn_id.clone(), None)
            .unwrap();
        let (_, shutdown) = test_shutdown_handle();
        assert!(reservation.activate(shutdown, session));
        assert!(registry.has_active(&sid));

        assert!(
            registry
                .remove_if_matches(&sid, &TurnId::from("other"))
                .is_none()
        );
        assert!(registry.has_active(&sid));
        assert!(registry.remove_if_matches(&sid, &turn_id).is_some());
        assert!(!registry.has_active(&sid));
    }
}
