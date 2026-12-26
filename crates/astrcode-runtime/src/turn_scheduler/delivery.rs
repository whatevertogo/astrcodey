use astrcode_core::{types::SessionId, user_input::UserInput};
use tokio::sync::watch;

use super::{
    CompletionWatch, DeliveryOutcome, InputDelivery, TurnScheduleError, TurnScheduler,
    validate_user_input,
};
use crate::{
    delivery_gates::SessionOperationGuard,
    turn_registry::{ActiveDeliveryState, SettlementSignal},
};

impl TurnScheduler {
    /// 输入投递的唯一 public gateway。
    pub async fn deliver_input(
        &self,
        session_id: SessionId,
        input: UserInput,
        delivery: InputDelivery,
    ) -> Result<DeliveryOutcome, TurnScheduleError> {
        let _admission = self.admit_owned()?;
        let operation = self.begin_session_operation(&session_id).await?;
        self.deliver_input_in_operation(operation, input, delivery)
            .await
    }

    pub(crate) async fn begin_session_operation(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionOperationGuard, TurnScheduleError> {
        let operation = self.delivery_gates.begin(session_id).await?;
        self.session_manager
            .recover_durability_for_operation(session_id)
            .await?;
        Ok(operation)
    }

    pub(crate) async fn deliver_input_in_operation(
        &self,
        operation: SessionOperationGuard,
        input: UserInput,
        delivery: InputDelivery,
    ) -> Result<DeliveryOutcome, TurnScheduleError> {
        validate_user_input(&input)?;
        let session_id = operation.session_id().clone();
        match delivery {
            InputDelivery::StartNew => self
                .launch_turn_in_operation(
                    operation,
                    input,
                    None,
                    CompletionWatch::detached("deliver_input:start"),
                )
                .await
                .map(|turn_id| DeliveryOutcome::Started { turn_id }),
            InputDelivery::InjectOnly => match self.registry.delivery_state(&session_id) {
                ActiveDeliveryState::Running { turn_id, session } => {
                    self.inject_internal(&turn_id, &session, input).await?;
                    Ok(DeliveryOutcome::Injected { turn_id })
                },
                ActiveDeliveryState::Idle
                | ActiveDeliveryState::Reserved
                | ActiveDeliveryState::Settling { .. } => Err(TurnScheduleError::NoActiveTurn),
            },
            InputDelivery::InjectIfRunningElseStart => {
                self.inject_if_running_else_start(operation, input).await
            },
            InputDelivery::QueueIfRunningElseStart => {
                self.queue_if_running_else_start(operation, input).await
            },
            InputDelivery::InterruptAndStart => {
                operation.wait_for_starts().await;
                self.abort_in_operation(&session_id).await?;
                self.launch_turn_in_operation(
                    operation,
                    input,
                    None,
                    CompletionWatch::detached("deliver_input:interrupt"),
                )
                .await
                .map(|turn_id| DeliveryOutcome::Started { turn_id })
            },
        }
    }

    async fn inject_if_running_else_start(
        &self,
        mut operation: SessionOperationGuard,
        input: UserInput,
    ) -> Result<DeliveryOutcome, TurnScheduleError> {
        let session_id = operation.session_id().clone();
        loop {
            match self.registry.delivery_state(&session_id) {
                ActiveDeliveryState::Running { turn_id, session } => {
                    self.inject_internal(&turn_id, &session, input).await?;
                    return Ok(DeliveryOutcome::Injected { turn_id });
                },
                ActiveDeliveryState::Reserved => {
                    let queue_len = self.accept_pending_input(&session_id, input).await?;
                    return Ok(DeliveryOutcome::Queued { queue_len });
                },
                ActiveDeliveryState::Settling { control } => {
                    // 释放 gate 避免与正在收口的 TurnOwner 互等；若收口遇瞬态失败且 turn 仍在
                    // registry 中重试，则退回 durable 队列；若重拿 gate 时 turn 已退出，继续循环按
                    // Idle 路径启动，避免输入滞留在 pending_inputs 无人拉起。
                    let mut rx = control.subscribe_settlement();
                    drop(operation);
                    let settled = wait_for_settling_or_failure(&mut rx).await;
                    operation = self.begin_session_operation(&session_id).await?;
                    if !settled && self.registry.has_active(&session_id) {
                        let queue_len = self.accept_pending_input(&session_id, input).await?;
                        return Ok(DeliveryOutcome::Queued { queue_len });
                    }
                },
                ActiveDeliveryState::Idle => {
                    if self.pending_input_count(&session_id).await? > 0 {
                        let queue_len = self
                            .enqueue_behind_pending_and_start_head(
                                operation,
                                input,
                                "deliver_input:inject-recovery",
                            )
                            .await?;
                        return Ok(DeliveryOutcome::Queued { queue_len });
                    }
                    return self
                        .launch_turn_in_operation(
                            operation,
                            input,
                            None,
                            CompletionWatch::detached("deliver_input:inject"),
                        )
                        .await
                        .map(|turn_id| DeliveryOutcome::Started { turn_id });
                },
            }
        }
    }

    async fn queue_if_running_else_start(
        &self,
        operation: SessionOperationGuard,
        input: UserInput,
    ) -> Result<DeliveryOutcome, TurnScheduleError> {
        let session_id = operation.session_id().clone();
        if self.registry.has_active(&session_id) {
            let queue_len = self.accept_pending_input(&session_id, input).await?;
            tracing::info!(
                session_id = %session_id,
                queue_len,
                "message queued for next turn"
            );
            return Ok(DeliveryOutcome::Queued { queue_len });
        }
        if self.pending_input_count(&session_id).await? > 0 {
            let queue_len = self
                .enqueue_behind_pending_and_start_head(
                    operation,
                    input,
                    "deliver_input:queue-recovery",
                )
                .await?;
            return Ok(DeliveryOutcome::Queued { queue_len });
        }
        self.launch_turn_in_operation(
            operation,
            input,
            None,
            CompletionWatch::detached("deliver_input:queue"),
        )
        .await
        .map(|turn_id| DeliveryOutcome::Started { turn_id })
    }
}

/// 等待 `Settling` 收口完成；返回 `true` 表示已退出 registry，返回 `false`
/// 表示收口遇到瞬态失败正在重试。
async fn wait_for_settling_or_failure(rx: &mut watch::Receiver<SettlementSignal>) -> bool {
    loop {
        let signal = rx.borrow().clone();
        match signal {
            SettlementSignal::Settled { .. } => return true,
            SettlementSignal::AttemptFailed { .. } => return false,
            SettlementSignal::InProgress => {
                if rx.changed().await.is_err() {
                    return true;
                }
            },
        }
    }
}
