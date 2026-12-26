use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use astrcode_core::{
    event::{DurableEventPayload, Phase, StepEndReason, TurnEndReason},
    types::{SessionId, TurnId},
    user_input::UserInput,
};
use astrcode_session::{
    InterruptedToolOutcome, Session, TurnFinalization, emit_interrupted_tool_results,
    emit_turn_aborted_context, finalize_turn,
    payload::{agent_run_completed_payload, turn_ended_payload},
};
use astrcode_session_projection::{AgentSessionStatus, SessionReadModel};

use super::{
    CompletionWatch, FORCE_KILL_GRACE_MS, TurnScheduleError, TurnScheduler, runner::TurnOwnerSeed,
};
use crate::{
    child_session::{self, ChildCleanup},
    delivery_gates::{SessionClosure, SessionOperationGuard},
    session_manager::SessionManagerError,
    turn_registry::{CascadeAbortTarget, SettlementSignal},
};

#[derive(Clone, Copy)]
enum SessionTreeCloseAction {
    Delete,
    Recycle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettleWaitPolicy {
    /// 单次持久收口失败时立即返回错误（供 `abort` 上抛给调用方重试）。
    FailFast,
    /// 等待 `TurnOwner` 完成瞬态重试直至真正退出（供 `delete`/`recycle` 串行化）。
    WaitUntilSettled,
}

struct StopTurnOutcome {
    had_active: bool,
    parent_terminal_persisted: bool,
}

struct FrozenSessionNode {
    session_id: SessionId,
    parent_session_id: Option<SessionId>,
    exists: bool,
    closure: SessionClosure,
}

struct FrozenSessionTree {
    nodes: Vec<FrozenSessionNode>,
    running_children: Vec<(SessionId, SessionId)>,
    visited: HashSet<SessionId>,
}

impl FrozenSessionTree {
    fn new(root_session_id: SessionId, root_closure: SessionClosure) -> Self {
        Self {
            nodes: vec![FrozenSessionNode {
                session_id: root_session_id.clone(),
                parent_session_id: None,
                exists: true,
                closure: root_closure,
            }],
            running_children: Vec::new(),
            visited: HashSet::from([root_session_id]),
        }
    }

    fn finish(self) {
        for node in self.nodes {
            node.closure.finish();
        }
    }
}

impl TurnScheduler {
    /// 中止活跃 turn（含级联子 session）。
    pub async fn abort(&self, session_id: &SessionId) -> Result<bool, TurnScheduleError> {
        let operation = self.begin_session_operation(session_id).await?;
        operation.wait_for_starts().await;
        let had_active = self.registry.has_active(session_id);
        let cancelled_descendant = self.abort_in_operation(session_id).await?;
        let next = self.reserve_next_pending(&operation).await?;
        drop(operation);
        if let Some((reserved, entry)) = next {
            self.start_reserved_pending_detached(reserved, entry, "abort-queue-drain")
                .await?;
        }
        Ok(had_active || cancelled_descendant)
    }

    pub(crate) async fn abort_in_operation(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, TurnScheduleError> {
        let cancelled_descendant = self.cascade_abort_children(session_id).await?;
        self.abort_current_in_operation(session_id).await?;
        Ok(cancelled_descendant)
    }

    pub(crate) async fn abort_current_in_operation(
        &self,
        session_id: &SessionId,
    ) -> Result<(), TurnScheduleError> {
        self.stop_active_turn_in_operation(
            session_id,
            Duration::from_millis(FORCE_KILL_GRACE_MS),
            false,
            false,
            SettleWaitPolicy::FailFast,
            None,
        )
        .await?;

        let session = self
            .session_manager
            .open(session_id.clone())
            .await
            .map_err(|error| super::map_session_lookup_error(session_id, error))?;
        let state = session
            .read_model()
            .await
            .map_err(TurnScheduleError::Session)?;
        if matches!(state.execution.phase, Phase::Idle | Phase::Error) {
            return Ok(());
        }

        self.repair_stale_locked(session_id).await
    }

    /// 统一的“停 turn 并等待唯一 `TurnOwner` 完成收口”原语。
    ///
    /// 调用方必须已持有该 session 的 `SessionOperationGuard` 或 `SessionClosure`；本函数通过
    /// `ExternalTakeoverGuard` 通知 `TurnOwner` 在持久收口后直接摘表交权，绝不与调用方互等 gate。
    async fn stop_active_turn_in_operation(
        &self,
        session_id: &SessionId,
        grace: Duration,
        force_immediately: bool,
        suppress_notification: bool,
        wait_policy: SettleWaitPolicy,
        prior_failure_attempt: Option<u64>,
    ) -> Result<StopTurnOutcome, TurnScheduleError> {
        let Some(active) = self.registry.active_control(session_id) else {
            return Ok(StopTurnOutcome {
                had_active: false,
                parent_terminal_persisted: false,
            });
        };

        if suppress_notification {
            active.control.suppress_parent_notification();
        }
        let _takeover = active.control.arm_external_takeover();
        let mut settlement_rx = active.control.subscribe_settlement();
        let mut last_seen_failure_attempt =
            prior_failure_attempt.unwrap_or_else(|| active.control.failed_attempts());
        match settlement_rx.borrow().clone() {
            SettlementSignal::Settled {
                parent_terminal_persisted,
            } => {
                return Ok(StopTurnOutcome {
                    had_active: true,
                    parent_terminal_persisted,
                });
            },
            SettlementSignal::AttemptFailed { attempt, error } => {
                if attempt > last_seen_failure_attempt {
                    last_seen_failure_attempt = attempt;
                    match wait_policy {
                        SettleWaitPolicy::FailFast => {
                            return Err(TurnScheduleError::SettlementFailed(error));
                        },
                        SettleWaitPolicy::WaitUntilSettled => {
                            active.control.trigger_retry_now();
                        },
                    }
                } else {
                    active.control.trigger_retry_now();
                }
            },
            SettlementSignal::InProgress => {},
        }

        if !active.is_settling {
            if force_immediately {
                self.registry
                    .force_kill_if_running(session_id, &active.turn_id);
            } else {
                self.registry.request_shutdown(session_id);
                let grace_deadline = tokio::time::Instant::now() + grace;
                loop {
                    let notified = self.registry.notified_change();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let Some(current) = self.registry.active_control(session_id) else {
                        break;
                    };
                    if current.turn_id != active.turn_id || current.is_settling {
                        break;
                    }
                    if tokio::time::timeout_at(grace_deadline, notified)
                        .await
                        .is_err()
                    {
                        if self
                            .registry
                            .force_kill_if_running(session_id, &active.turn_id)
                        {
                            tracing::warn!(
                                %session_id,
                                turn_id = %active.turn_id,
                                "turn did not stop after cooperative shutdown; forced kill"
                            );
                        }
                        break;
                    }
                }
            }
        }

        loop {
            match settlement_rx.borrow().clone() {
                SettlementSignal::Settled {
                    parent_terminal_persisted,
                } => {
                    return Ok(StopTurnOutcome {
                        had_active: true,
                        parent_terminal_persisted,
                    });
                },
                SettlementSignal::AttemptFailed { attempt, error }
                    if attempt > last_seen_failure_attempt =>
                {
                    last_seen_failure_attempt = attempt;
                    match wait_policy {
                        SettleWaitPolicy::FailFast => {
                            return Err(TurnScheduleError::SettlementFailed(error));
                        },
                        SettleWaitPolicy::WaitUntilSettled => {
                            active.control.trigger_retry_now();
                        },
                    }
                },
                _ => {},
            }
            if settlement_rx.changed().await.is_err() {
                if self.registry.active_turn_id(session_id).as_ref() == Some(&active.turn_id) {
                    self.registry.remove_if_matches(session_id, &active.turn_id);
                    return Err(TurnScheduleError::CompletionOwnershipLost {
                        session_id: session_id.clone(),
                        turn_id: active.turn_id,
                    });
                }
                return Ok(StopTurnOutcome {
                    had_active: true,
                    parent_terminal_persisted: false,
                });
            }
        }
    }

    async fn cascade_abort_children(
        &self,
        root_session_id: &SessionId,
    ) -> Result<bool, TurnScheduleError> {
        let mut active_targets: Vec<CascadeAbortTarget> = Vec::new();
        let mut unguarded_running: Vec<(SessionId, SessionId)> = Vec::new();
        let mut queue = VecDeque::from([root_session_id.clone()]);
        let mut visited = HashSet::from([root_session_id.clone()]);

        // 顶向下 BFS 发现所有活跃或 durable Running 的后代，原子分类并并行发出协作 cancel。
        while let Some(parent_sid) = queue.pop_front() {
            let mut children = self.registry.active_children_of(&parent_sid);
            if let Ok(model) = self.session_manager.read_model(&parent_sid).await {
                for link in model
                    .agent_sessions
                    .iter()
                    .filter(|link| link.status == AgentSessionStatus::Running)
                {
                    children.push(link.child_session_id.clone());
                }
            }
            for child_sid in children {
                if !visited.insert(child_sid.clone()) {
                    continue;
                }
                queue.push_back(child_sid.clone());
                if let Some(target) = self.registry.request_cascade_abort(&child_sid) {
                    active_targets.push(target);
                } else {
                    unguarded_running.push((parent_sid.clone(), child_sid));
                }
            }
        }

        let mut cancelled = active_targets.iter().any(|target| target.cancelled);
        let grace = Duration::from_millis(FORCE_KILL_GRACE_MS);

        // 先按父→子顺序持有所有活跃后代 gate（暂不 arm takeover：仅在逐个调用
        // `stop_active_turn_in_operation` 时 arm，避免某后代失败提前返回时其余后代的
        // `TurnOwner` 因提前收到 takeover 而跳过自回收）。
        let mut held_targets = Vec::with_capacity(active_targets.len());
        for target in active_targets {
            let operation = match self.begin_session_operation(&target.session_id).await {
                Ok(operation) => operation,
                Err(error) if super::is_session_not_found_error(&error) => continue,
                Err(error) => return Err(error),
            };
            operation.wait_for_starts().await;
            held_targets.push((target, operation));
        }

        // 反向（叶子优先）等待每个活跃后代收口并按分类回收或续跑。
        for (mut target, operation) in held_targets.into_iter().rev() {
            // 若在拿 gate 前原 `Settling` turn 已结束并由队列拉起新 turn，重新分类新 turn，
            // 避免把新运行中的 turn 误按原 `cancelled = false` 放过。
            if let Some(current_turn_id) = self.registry.active_turn_id(&target.session_id)
                && current_turn_id != target.turn_id
            {
                let Some(updated) = self.registry.request_cascade_abort(&target.session_id) else {
                    // 原 `Settling` turn 已自然收口，当前运行的是后续由队列拉起的非子任务
                    // turn，不属于本次父级 cascade abort 范畴。
                    continue;
                };
                cancelled |= updated.cancelled;
                target = updated;
            }
            let stop = self
                .stop_active_turn_in_operation(
                    &target.session_id,
                    grace,
                    false,
                    false,
                    SettleWaitPolicy::FailFast,
                    Some(target.initial_failure_attempt),
                )
                .await?;

            if !stop.had_active {
                // `TurnOwner` 在我们拿到 gate 前已完成收口（若需要回收可能已自回收）。
                if target.cancelled
                    && self
                        .session_manager
                        .read_model(&target.session_id)
                        .await
                        .is_ok()
                {
                    Box::pin(self.recycle_settled_session_in_operation(operation, None)).await?;
                }
                continue;
            }

            if target.cancelled || target.child.cleanup == ChildCleanup::Recycle {
                Box::pin(self.recycle_settled_session_in_operation(operation, None)).await?;
            } else {
                let next = self.reserve_next_pending(&operation).await?;
                drop(operation);
                if let Some((reserved, entry)) = next {
                    self.start_reserved_pending_detached(reserved, entry, "child-abort-drain")
                        .await?;
                }
            }
        }

        // 处理没有内存 `TurnOwner` 的 durable Running 后代（如进程恢复遗留状态）。
        for (parent_sid, child_sid) in unguarded_running.into_iter().rev() {
            let operation = match self.begin_session_operation(&child_sid).await {
                Ok(operation) => operation,
                Err(_) => continue,
            };
            operation.wait_for_starts().await;
            if self.registry.has_active(&child_sid) {
                continue;
            }
            let parent_model = match self.session_manager.read_model(&parent_sid).await {
                Ok(model) => model,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error.into()),
            };
            if !parent_model.agent_sessions.iter().any(|link| {
                link.child_session_id == child_sid && link.status == AgentSessionStatus::Running
            }) {
                continue;
            }
            self.abort_current_in_operation(&child_sid).await?;
            child_session::record_failed(&self.session_manager, &parent_sid, &child_sid, "aborted")
                .await?;
            Box::pin(self.recycle_settled_session_in_operation(operation, None)).await?;
            cancelled = true;
        }

        Ok(cancelled)
    }

    /// 清理 session 的 execution；仍在运行的 turn 会被强制中止并收口。
    pub(crate) async fn cleanup_execution(&self, session_id: &SessionId) {
        let operation = self.delivery_gates.lock(session_id).await;
        operation.wait_for_starts().await;
        if let Err(error) = self
            .stop_active_turn_in_operation(
                session_id,
                Duration::ZERO,
                true,
                true,
                SettleWaitPolicy::WaitUntilSettled,
                None,
            )
            .await
        {
            tracing::error!(%session_id, %error, "failed to clean up session execution");
        }
    }

    pub async fn delete_session(&self, session_id: &SessionId) -> Result<(), TurnScheduleError> {
        self.close_session_tree(session_id.clone(), SessionTreeCloseAction::Delete)
            .await
    }

    pub async fn recycle_session(&self, session_id: &SessionId) -> Result<(), TurnScheduleError> {
        self.close_session_tree(session_id.clone(), SessionTreeCloseAction::Recycle)
            .await
    }

    pub(crate) async fn recycle_settled_session_in_operation(
        &self,
        operation: SessionOperationGuard,
        self_turn: Option<(&SessionId, &TurnId)>,
    ) -> Result<(), TurnScheduleError> {
        let session_id = operation.session_id().clone();
        let root_closure = self.delivery_gates.close_operation(operation);
        self.run_close_session_tree(
            session_id,
            root_closure,
            SessionTreeCloseAction::Recycle,
            self_turn,
        )
        .await
    }

    async fn close_session_tree(
        &self,
        root_session_id: SessionId,
        action: SessionTreeCloseAction,
    ) -> Result<(), TurnScheduleError> {
        let admission = self.admit_owned()?;
        let scheduler = self.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        admission.spawn_named("session_tree_close_owner", async move {
            let result = async {
                let root_closure = scheduler.delivery_gates.close(&root_session_id).await?;
                scheduler
                    .run_close_session_tree(root_session_id, root_closure, action, None)
                    .await
            }
            .await;
            let _ = result_tx.send(result);
        });
        wait_for_close_owner(result_rx).await
    }

    async fn run_close_session_tree(
        &self,
        root_session_id: SessionId,
        root_closure: SessionClosure,
        action: SessionTreeCloseAction,
        self_turn: Option<(&SessionId, &TurnId)>,
    ) -> Result<(), TurnScheduleError> {
        let mut tree = FrozenSessionTree::new(root_session_id, root_closure);
        if let Err(error) = self.freeze_session_tree(&mut tree).await {
            tree.finish();
            return Err(error);
        }

        let result = self
            .finish_session_tree_close(&tree, action, self_turn.map(|(sid, _)| sid))
            .await;
        // 若由 `TurnOwner` 自回收，必须在 `tree.finish()` 解除 `Closing` gate 前先摘除
        // `TurnRegistry`，避免外部在 gate 解除瞬间看到已回收会话仍残留活跃 turn。
        if result.is_ok()
            && let Some((sid, tid)) = self_turn
        {
            self.registry.remove_if_matches(sid, tid);
        }
        tree.finish();
        result
    }

    /// 每个节点先关闭 gate，再读取其 child links；child spawn 全程持有 parent gate，
    /// 因此读取后该节点的直接子集合不会再增长。
    async fn freeze_session_tree(
        &self,
        tree: &mut FrozenSessionTree,
    ) -> Result<(), TurnScheduleError> {
        let mut next_node = 0;
        while next_node < tree.nodes.len() {
            let session_id = tree.nodes[next_node].session_id.clone();
            tree.nodes[next_node].closure.wait_for_starts().await;
            let model = match self.session_manager.read_model(&session_id).await {
                Ok(model) => model,
                Err(error)
                    if error.is_not_found()
                        && tree.nodes[next_node].parent_session_id.is_some() =>
                {
                    tree.nodes[next_node].exists = false;
                    next_node += 1;
                    continue;
                },
                Err(error) => return Err(error.into()),
            };
            if next_node == 0 {
                tree.nodes[next_node].parent_session_id = model
                    .identity
                    .parent
                    .as_ref()
                    .map(|parent| parent.session_id.clone());
            }

            for link in &model.agent_sessions {
                let child_session_id = link.child_session_id.clone();
                if link.status == AgentSessionStatus::Running {
                    tree.running_children
                        .push((session_id.clone(), child_session_id.clone()));
                }
                if !tree.visited.insert(child_session_id.clone()) {
                    continue;
                }
                let closure = self.delivery_gates.close(&child_session_id).await?;
                tree.nodes.push(FrozenSessionNode {
                    session_id: child_session_id,
                    parent_session_id: Some(session_id.clone()),
                    exists: true,
                    closure,
                });
            }
            next_node += 1;
        }
        self.capture_external_parent_link(tree).await?;
        Ok(())
    }

    async fn capture_external_parent_link(
        &self,
        tree: &mut FrozenSessionTree,
    ) -> Result<(), TurnScheduleError> {
        let root_session_id = &tree.nodes[0].session_id;
        let Some(parent_session_id) = &tree.nodes[0].parent_session_id else {
            return Ok(());
        };
        if tree.visited.contains(parent_session_id) {
            return Ok(());
        }
        let parent_model = match self.session_manager.read_model(parent_session_id).await {
            Ok(model) => model,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if parent_model.agent_sessions.iter().any(|link| {
            link.child_session_id == *root_session_id && link.status == AgentSessionStatus::Running
        }) {
            tree.running_children
                .push((parent_session_id.clone(), root_session_id.clone()));
        }
        Ok(())
    }

    async fn finish_session_tree_close(
        &self,
        tree: &FrozenSessionTree,
        action: SessionTreeCloseAction,
        skip_stop_session: Option<&SessionId>,
    ) -> Result<(), TurnScheduleError> {
        for node in tree.nodes.iter().filter(|node| node.exists) {
            if skip_stop_session != Some(&node.session_id) {
                self.registry.request_shutdown(&node.session_id);
            }
        }

        let mut cleanup_error = None;
        let mut parent_terminal_settled = HashSet::new();
        for node in tree.nodes.iter().rev().filter(|node| node.exists) {
            let session_id = &node.session_id;
            if skip_stop_session == Some(session_id) {
                self.queue_drains.clear_session(session_id);
                continue;
            }
            match self
                .stop_active_turn_in_operation(
                    session_id,
                    Duration::ZERO,
                    true,
                    true,
                    SettleWaitPolicy::WaitUntilSettled,
                    None,
                )
                .await
            {
                Ok(StopTurnOutcome {
                    had_active: true,
                    parent_terminal_persisted,
                }) => {
                    if parent_terminal_persisted {
                        parent_terminal_settled.insert(session_id.clone());
                    }
                },
                Ok(StopTurnOutcome {
                    had_active: false, ..
                }) => {
                    if let Err(error) = self.repair_stale_locked(session_id).await {
                        if cleanup_error.is_none() {
                            cleanup_error = Some(error);
                        } else {
                            tracing::warn!(
                                %session_id,
                                %error,
                                "additional stale session repair failure during tree close"
                            );
                        }
                    }
                },
                Err(error) => {
                    if cleanup_error.is_none() {
                        cleanup_error = Some(error);
                    } else {
                        tracing::warn!(
                            %session_id,
                            %error,
                            "additional session tree execution cleanup failure"
                        );
                    }
                },
            }
            self.queue_drains.clear_session(session_id);
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }

        match action {
            SessionTreeCloseAction::Delete => {
                self.delete_frozen_session_tree(tree, &parent_terminal_settled)
                    .await
            },
            SessionTreeCloseAction::Recycle => self.recycle_frozen_session_tree(tree).await,
        }
    }

    async fn delete_frozen_session_tree(
        &self,
        tree: &FrozenSessionTree,
        parent_terminal_settled: &HashSet<SessionId>,
    ) -> Result<(), TurnScheduleError> {
        for node in tree.nodes.iter().rev() {
            if !node.exists {
                continue;
            }
            self.session_manager.delete(&node.session_id).await?;
            if !parent_terminal_settled.contains(&node.session_id) {
                for (parent_session_id, child_session_id) in &tree.running_children {
                    if child_session_id == &node.session_id
                        && !tree.visited.contains(parent_session_id)
                        && let Err(relation_error) = child_session::record_child_deleted(
                            &self.session_manager,
                            parent_session_id,
                            child_session_id,
                        )
                        .await
                    {
                        return Err(TurnScheduleError::DeleteRelationUpdateFailed {
                            session_id: child_session_id.clone(),
                            parent_session_id: parent_session_id.clone(),
                            relation_error: relation_error.to_string(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn recycle_frozen_session_tree(
        &self,
        tree: &FrozenSessionTree,
    ) -> Result<(), TurnScheduleError> {
        for node in tree.nodes.iter().rev().filter(|node| node.exists) {
            self.session_manager
                .recycle_session(&node.session_id)
                .await?;
            let Some(parent_session_id) = &node.parent_session_id else {
                continue;
            };
            if let Err(relation_error) = child_session::record_child_recycled(
                &self.session_manager,
                parent_session_id,
                &node.session_id,
            )
            .await
            {
                match self.session_manager.restore_session(&node.session_id).await {
                    Ok(()) => {
                        tracing::warn!(
                            session_id = %node.session_id,
                            parent_session_id = %parent_session_id,
                            error = %relation_error,
                            "restored recycled session after parent relation update failed"
                        );
                        return Err(relation_error);
                    },
                    Err(restore_error) => {
                        return Err(TurnScheduleError::RecycleRelationRollbackFailed {
                            session_id: node.session_id.clone(),
                            relation_error: relation_error.to_string(),
                            restore_error: restore_error.to_string(),
                        });
                    },
                }
            }
        }
        Ok(())
    }

    /// Mid-turn 注入只落 `UserInputAccepted`（归属活跃 turn），不写 transcript；
    /// 由该 turn 在 step 边界吸收为 `UserMessage`（见 `astrcode_session::steer`）。
    pub(super) async fn inject_internal(
        &self,
        turn_id: &TurnId,
        session: &Session,
        input: UserInput,
    ) -> Result<(), TurnScheduleError> {
        let input = session
            .externalize_user_input(input)
            .await
            .map_err(TurnScheduleError::EventEmit)?;
        session
            .emit_durable(
                Some(turn_id),
                DurableEventPayload::UserInputAccepted { input },
            )
            .await
            .map_err(TurnScheduleError::EventEmit)?;
        Ok(())
    }

    pub async fn repair_stale(&self, session_id: &SessionId) -> Result<(), TurnScheduleError> {
        let admission = self.admit_owned()?;
        let operation = self.begin_session_operation(session_id).await?;
        if let Some((seed, start_lease)) = self.resume_stale_execution(&operation).await? {
            drop(operation);
            self.spawn_turn_owner(admission, seed);
            drop(start_lease);
            return Ok(());
        }
        self.repair_stale_locked(session_id).await?;
        let next = self.reserve_next_pending(&operation).await?;
        drop(operation);
        if let Some((reserved, entry)) = next {
            self.start_reserved_pending_detached(reserved, entry, "stale-repair")
                .await?;
        }
        Ok(())
    }

    async fn resume_stale_execution(
        &self,
        operation: &SessionOperationGuard,
    ) -> Result<Option<(TurnOwnerSeed, crate::delivery_gates::SessionStartLease)>, TurnScheduleError>
    {
        let session_id = operation.session_id();
        if self.registry.has_active(session_id) {
            return Ok(None);
        }
        let session = self.session_manager.open(session_id.clone()).await?;
        let state = session
            .read_model()
            .await
            .map_err(TurnScheduleError::Session)?;
        if state.execution.phase == Phase::Idle {
            return Ok(None);
        }
        let (Some(turn_id), Some(step)) = (
            state.execution.unsettled_turn_id.clone(),
            state.execution.active_step.as_ref(),
        ) else {
            return Ok(None);
        };

        let end_reason = match &step.end_reason {
            Some(StepEndReason::Completed { finish_reason }) => Some(TurnEndReason::Completed {
                finish_reason: *finish_reason,
            }),
            Some(StepEndReason::Failed { error }) => Some(TurnEndReason::Failed {
                error: error.clone(),
            }),
            Some(StepEndReason::Cancelled) => Some(TurnEndReason::Cancelled {
                reason: "turn aborted".into(),
            }),
            Some(StepEndReason::Continue) | None => None,
        };
        if let Some(reason) = end_reason {
            let pending_error = match &reason {
                TurnEndReason::Failed { error } => Some(error.clone()),
                _ => None,
            };
            finalize_turn(
                &session,
                &turn_id,
                &TurnFinalization {
                    reason,
                    pending_error,
                    terminal_persisted: false,
                },
            )
            .await
            .map_err(TurnScheduleError::EventEmit)?;
            self.session_manager
                .sync_durable_events_required(session_id)
                .await?;
            return Ok(None);
        }

        if state.execution.phase == Phase::Error {
            return Ok(None);
        }
        emit_interrupted_tool_results(
            &session,
            &state,
            Some(&turn_id),
            InterruptedToolOutcome::Failed,
        )
        .await
        .map_err(TurnScheduleError::EventEmit)?;
        self.session_manager
            .sync_durable_events_required(session_id)
            .await?;

        let (reservation, control) = self
            .registry
            .reserve(session_id.clone(), turn_id.clone(), None)
            .ok_or(TurnScheduleError::TurnAlreadyRunning)?;
        let start_lease = operation.start_lease();
        tracing::info!(
            %session_id,
            %turn_id,
            step_index = if step.end_reason.is_some() { step.step_index.saturating_add(1) } else { step.step_index },
            next_attempt = if step.end_reason.is_some() { 1 } else { step.attempt.saturating_add(1) },
            "resuming stale turn from durable step"
        );
        let handle = session.resume(turn_id.clone()).await?;
        if !reservation.activate(handle.shutdown_handle(), Arc::new(session)) {
            handle.force_kill();
            return Err(TurnScheduleError::TurnAlreadyRunning);
        }
        Ok(Some((
            TurnOwnerSeed {
                session_id: session_id.clone(),
                turn_id,
                handle,
                control,
                child: None,
                watch: CompletionWatch::detached("stale-resume"),
            },
            start_lease,
        )))
    }

    async fn repair_stale_locked(&self, session_id: &SessionId) -> Result<(), TurnScheduleError> {
        if self.registry.has_active(session_id) {
            return Ok(());
        }

        let (session, state) = self.repair_turn_protocol_state(session_id).await?;
        repair_stale_runs_for_state(self, &session, &state).await?;
        self.session_manager
            .sync_durable_events_required(session_id)
            .await?;
        Ok(())
    }

    async fn repair_turn_protocol_state(
        &self,
        session_id: &SessionId,
    ) -> Result<(Session, Arc<SessionReadModel>), TurnScheduleError> {
        let session = self
            .session_manager
            .open(session_id.clone())
            .await
            .map_err(|error| super::map_session_lookup_error(session_id, error))?;
        let state = session
            .read_model()
            .await
            .map_err(TurnScheduleError::Session)?;

        if matches!(state.execution.phase, Phase::Idle | Phase::Error) {
            repair_incomplete_tool_protocol_for_state(&session, &state).await?;
        } else {
            repair_stale_phase_for_state(session_id, &session, &state).await?;
        }
        Ok((session, state))
    }
}

async fn wait_for_close_owner(
    result_rx: tokio::sync::oneshot::Receiver<Result<(), TurnScheduleError>>,
) -> Result<(), TurnScheduleError> {
    result_rx.await.map_err(|error| {
        TurnScheduleError::SessionManager(SessionManagerError::CloseTask(error.to_string()))
    })?
}

async fn repair_stale_phase_for_state(
    session_id: &SessionId,
    session: &Session,
    state: &SessionReadModel,
) -> Result<(), TurnScheduleError> {
    if matches!(state.execution.phase, Phase::Idle | Phase::Error) {
        return Err(TurnScheduleError::NoActiveTurn);
    }

    tracing::info!(
        session_id = %session_id,
        phase = ?state.execution.phase,
        "repairing stale turn phase"
    );
    emit_interrupted_tool_results(session, state, None, InterruptedToolOutcome::Failed)
        .await
        .map_err(TurnScheduleError::EventEmit)?;
    emit_turn_aborted_context(session, None)
        .await
        .map_err(TurnScheduleError::EventEmit)?;
    session
        .emit_durable(
            None,
            turn_ended_payload(TurnEndReason::Interrupted {
                reason: "session recovered after process interruption".into(),
            }),
        )
        .await
        .map_err(TurnScheduleError::EventEmit)?;
    session.emit_live(
        None,
        agent_run_completed_payload(&TurnEndReason::Interrupted {
            reason: "session recovered after process interruption".into(),
        }),
    );
    Ok(())
}

async fn repair_incomplete_tool_protocol_for_state(
    session: &Session,
    state: &SessionReadModel,
) -> Result<(), TurnScheduleError> {
    let interrupted =
        emit_interrupted_tool_results(session, state, None, InterruptedToolOutcome::Failed)
            .await
            .map_err(TurnScheduleError::EventEmit)?;
    if interrupted > 0 {
        emit_turn_aborted_context(session, None)
            .await
            .map_err(TurnScheduleError::EventEmit)?;
    }
    Ok(())
}

async fn repair_stale_runs_for_state(
    scheduler: &TurnScheduler,
    session: &Session,
    state: &SessionReadModel,
) -> Result<(), TurnScheduleError> {
    for link in state
        .agent_sessions
        .iter()
        .filter(|link| link.status == AgentSessionStatus::Running)
    {
        let child_session_id = &link.child_session_id;
        if scheduler.has_active_turn(child_session_id) {
            scheduler.cleanup_execution(child_session_id).await;
            continue;
        }
        session
            .emit_durable(
                None,
                astrcode_session::payload::agent_session_failed_payload(
                    child_session_id.clone(),
                    "interrupted".into(),
                ),
            )
            .await
            .map_err(TurnScheduleError::EventEmit)?;
    }
    Ok(())
}
