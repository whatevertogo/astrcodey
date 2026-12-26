//! 唯一 `TurnOwner` 生命周期驱动：Execute → `begin_settling` → Durable Settlement → Handoff。

use std::{sync::Arc, time::Duration};

use astrcode_core::{
    types::{SessionId, TurnId},
    user_input::UserInput,
};
use astrcode_session::{
    TurnError, TurnFinalization, TurnHandle, TurnOutput, finalize_aborted_turn, finalize_turn,
};

use super::{
    CompletionWatch, FINALIZATION_RETRY_INITIAL_MS, FINALIZATION_RETRY_MAX_MS, InputDelivery,
    MAX_NON_TRANSIENT_FINALIZATION_RETRIES, TurnCompletion, TurnScheduleError, TurnScheduler,
    is_session_not_found_error, is_transient_finalization_error,
};
use crate::{
    child_session::{self, ChildCleanup, ChildTurnOutcome, build_background_agent_notification},
    turn_registry::{ChildTurnPolicy, TurnControl},
};

pub(super) struct TurnOwnerSeed {
    pub(super) session_id: SessionId,
    pub(super) turn_id: TurnId,
    pub(super) handle: TurnHandle,
    pub(super) control: Arc<TurnControl>,
    pub(super) child: Option<ChildTurnPolicy>,
    pub(super) watch: CompletionWatch,
}

enum SettlementStep {
    /// 完成收口；若 `Some(next)` 则在同一 `TurnOwner` 内尾循环启动下一条 pending input。
    Done(Option<TurnOwnerSeed>),
    /// 收口遇到可重试故障，等待退避后重入。
    Retry(TurnScheduleError),
}

impl TurnScheduler {
    pub(super) async fn run_turn_owner(&self, mut seed: TurnOwnerSeed) {
        loop {
            let wait_result = seed.handle.wait().await;
            let cascade_aborted = self
                .registry
                .begin_settling(&seed.session_id, &seed.turn_id)
                .unwrap_or(false);

            let (mut completion, finalization, mut tracked_output, child_outcome) =
                match wait_result {
                    Some(result) => {
                        let finalization = result.finalization;
                        let (completion, tracked_output, child_outcome) = match result.output {
                            Ok(output) => {
                                let finish_reason = output.finish_reason.to_string();
                                let child_outcome = ChildTurnOutcome::Completed {
                                    output: output.text.clone(),
                                };
                                let tracked_output =
                                    seed.watch.output_tx.is_some().then_some(Ok(output));
                                (
                                    TurnCompletion::Completed { finish_reason },
                                    tracked_output,
                                    child_outcome,
                                )
                            },
                            Err(error) => {
                                let message = error.to_string();
                                let (completion, child_outcome) =
                                    if matches!(error, TurnError::Aborted) {
                                        (TurnCompletion::Cancelled, ChildTurnOutcome::Aborted)
                                    } else {
                                        (
                                            TurnCompletion::Failed {
                                                error: message.clone(),
                                            },
                                            ChildTurnOutcome::Failed { error: message },
                                        )
                                    };
                                let tracked_output = seed
                                    .watch
                                    .output_tx
                                    .is_some()
                                    .then_some(Err(TurnScheduleError::Turn(error)));
                                (completion, tracked_output, child_outcome)
                            },
                        };
                        (
                            completion,
                            Some(finalization),
                            tracked_output,
                            child_outcome,
                        )
                    },
                    None => {
                        tracing::debug!(
                            session_id = %seed.session_id,
                            turn_id = %seed.turn_id,
                            source = seed.watch.source,
                            "inner turn task ended without result (force-killed or dropped)"
                        );
                        let tracked_output = seed.watch.output_tx.is_some().then_some(Err(
                            if cascade_aborted || self.background_shutdown.is_cancelled() {
                                TurnScheduleError::Turn(TurnError::Aborted)
                            } else {
                                TurnScheduleError::CompletionOwnershipLost {
                                    session_id: seed.session_id.clone(),
                                    turn_id: seed.turn_id.clone(),
                                }
                            },
                        ));
                        (
                            TurnCompletion::Dropped,
                            None,
                            tracked_output,
                            ChildTurnOutcome::Aborted,
                        )
                    },
                };

            if cascade_aborted {
                completion = TurnCompletion::Cancelled;
                if seed.watch.output_tx.is_some() {
                    tracked_output = Some(Err(TurnScheduleError::Turn(TurnError::Aborted)));
                }
            }

            let mut turn_settled = false;
            let mut parent_terminal_settled = seed.child.is_none();
            let mut retry_attempt = 0u32;
            let mut non_transient_retries = 0u32;
            let mut shutdown_retries = 0u32;
            let mut retry_delay_ms = FINALIZATION_RETRY_INITIAL_MS;

            let next_seed = loop {
                match self
                    .try_settle_once(
                        &seed.session_id,
                        &seed.turn_id,
                        &seed.control,
                        seed.child.as_ref(),
                        &mut seed.watch,
                        finalization.as_ref(),
                        &completion,
                        &mut tracked_output,
                        &child_outcome,
                        cascade_aborted,
                        &mut turn_settled,
                        &mut parent_terminal_settled,
                    )
                    .await
                {
                    SettlementStep::Done(next) => break next,
                    SettlementStep::Retry(error) => {
                        retry_attempt += 1;
                        let error_text = error.to_string();
                        if is_session_not_found_error(&error) {
                            tracing::warn!(
                                session_id = %seed.session_id,
                                turn_id = %seed.turn_id,
                                %error,
                                "session no longer exists during turn settlement; dropping ownership"
                            );
                            self.registry
                                .remove_if_matches(&seed.session_id, &seed.turn_id);
                            if let Some(tx) = seed.watch.output_tx.take() {
                                let _ = tx.send(Err(error));
                            }
                            if let Some(tx) = seed.watch.completion_tx.take() {
                                let _ = tx.send(completion.clone());
                            }
                            seed.control.mark_settled(parent_terminal_settled);
                            return;
                        }
                        if matches!(&error, TurnScheduleError::ChildRelationConflict { .. }) {
                            tracing::warn!(
                                session_id = %seed.session_id,
                                turn_id = %seed.turn_id,
                                %error,
                                "child relation conflict during settlement; releasing ownership"
                            );
                            self.registry
                                .remove_if_matches(&seed.session_id, &seed.turn_id);
                            if let Some(tx) = seed.watch.output_tx.take() {
                                let _ = tx.send(Err(error));
                            }
                            if let Some(tx) = seed.watch.completion_tx.take() {
                                let _ = tx.send(completion.clone());
                            }
                            seed.control.mark_settled(false);
                            return;
                        }

                        let transient = is_transient_finalization_error(&error);
                        if let Some(tx) = seed.watch.output_tx.take() {
                            let _ = tx.send(Err(error));
                        }
                        seed.control.mark_attempt_failed(error_text.clone());

                        if !transient {
                            non_transient_retries += 1;
                            if non_transient_retries >= MAX_NON_TRANSIENT_FINALIZATION_RETRIES {
                                tracing::error!(
                                    session_id = %seed.session_id,
                                    turn_id = %seed.turn_id,
                                    error = %error_text,
                                    non_transient_retries,
                                    "abandoning turn settlement after repeated non-transient errors"
                                );
                                self.registry
                                    .remove_if_matches(&seed.session_id, &seed.turn_id);
                                if let Some(tx) = seed.watch.completion_tx.take() {
                                    let _ = tx.send(completion.clone());
                                }
                                seed.control.mark_settled(parent_terminal_settled);
                                return;
                            }
                        }
                        if self.background_shutdown.is_cancelled() {
                            shutdown_retries += 1;
                            if shutdown_retries >= 5 {
                                tracing::error!(
                                    session_id = %seed.session_id,
                                    turn_id = %seed.turn_id,
                                    error = %error_text,
                                    "abandoning turn settlement retries during shutdown"
                                );
                                self.registry
                                    .remove_if_matches(&seed.session_id, &seed.turn_id);
                                if let Some(tx) = seed.watch.completion_tx.take() {
                                    let _ = tx.send(completion.clone());
                                }
                                seed.control.mark_settled(parent_terminal_settled);
                                return;
                            }
                        }
                        if retry_attempt == 1 || retry_attempt.is_power_of_two() {
                            tracing::warn!(
                                session_id = %seed.session_id,
                                turn_id = %seed.turn_id,
                                error = %error_text,
                                retry_attempt,
                                retry_delay_ms,
                                "turn settlement is not durable yet; retrying"
                            );
                        } else {
                            tracing::debug!(
                                session_id = %seed.session_id,
                                turn_id = %seed.turn_id,
                                error = %error_text,
                                retry_attempt,
                                retry_delay_ms,
                                "turn settlement retry failed"
                            );
                        }
                        let sleep_ms = if self.background_shutdown.is_cancelled() {
                            retry_delay_ms.min(100)
                        } else {
                            retry_delay_ms
                        };
                        tokio::select! {
                            () = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {},
                            () = seed.control.retry_notified() => {},
                            () = self.background_shutdown.cancelled(),
                                if !self.background_shutdown.is_cancelled() => {},
                        }
                        retry_delay_ms =
                            (retry_delay_ms.saturating_mul(2)).min(FINALIZATION_RETRY_MAX_MS);
                    },
                }
            };

            let Some(next) = next_seed else {
                break;
            };
            seed = next;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_settle_once(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        control: &Arc<TurnControl>,
        child: Option<&ChildTurnPolicy>,
        watch: &mut CompletionWatch,
        finalization: Option<&TurnFinalization>,
        completion: &TurnCompletion,
        tracked_output: &mut Option<Result<TurnOutput, TurnScheduleError>>,
        child_outcome: &ChildTurnOutcome,
        cascade_aborted: bool,
        turn_settled: &mut bool,
        parent_terminal_settled: &mut bool,
    ) -> SettlementStep {
        // Step 3a: 确保本 turn 终态已落盘并 fsync（不持 delivery_gate）。
        if !*turn_settled {
            if let Err(error) = self
                .persist_turn_terminal(session_id, turn_id, finalization)
                .await
            {
                return SettlementStep::Retry(error);
            }
            *turn_settled = true;
        }

        // Step 3b: 若为子会话，在父会话写入终态 relation 并 fsync（不锁父 gate）。
        if let Some(child_policy) = child
            && !*parent_terminal_settled
        {
            let relation_result = if cascade_aborted {
                child_session::record_failed(
                    &self.session_manager,
                    &child_policy.parent_session_id,
                    session_id,
                    "aborted",
                )
                .await
            } else {
                match child_outcome {
                    ChildTurnOutcome::Completed { output } => {
                        child_session::record_completed(
                            &self.session_manager,
                            &child_policy.parent_session_id,
                            session_id,
                            output,
                        )
                        .await
                    },
                    ChildTurnOutcome::Failed { error } => {
                        child_session::record_failed(
                            &self.session_manager,
                            &child_policy.parent_session_id,
                            session_id,
                            error,
                        )
                        .await
                    },
                    ChildTurnOutcome::Aborted => {
                        child_session::record_failed(
                            &self.session_manager,
                            &child_policy.parent_session_id,
                            session_id,
                            "aborted",
                        )
                        .await
                    },
                }
            };
            if let Err(error) = relation_result {
                return SettlementStep::Retry(error);
            }
            *parent_terminal_settled = true;
        }

        // Step 4: 无死锁 handoff——若外部已持 gate（abort / InterruptAndStart / tree_close），
        // 直接摘表交权；否则在 gate 下完成自回收或推进下一条 queued input。
        let parent_persisted = child.is_some() && *parent_terminal_settled;
        let recycle_needed =
            child.is_some_and(|policy| policy.cleanup == ChildCleanup::Recycle || cascade_aborted);

        tokio::select! {
            biased;
            () = control.wait_external_takeover() => {
                self.registry.remove_if_matches(session_id, turn_id);
                deliver_waiters(watch, tracked_output, completion);
                control.mark_settled(parent_persisted);
                self.spawn_parent_notification_if_needed(
                    session_id,
                    control,
                    child,
                    child_outcome,
                    cascade_aborted,
                );
                SettlementStep::Done(None)
            },
            operation = self.delivery_gates.lock(session_id) => {
                if operation.is_closing() {
                    self.registry.remove_if_matches(session_id, turn_id);
                    drop(operation);
                    deliver_waiters(watch, tracked_output, completion);
                    control.mark_settled(parent_persisted);
                    return SettlementStep::Done(None);
                }

                if recycle_needed {
                    if let Err(error) = Box::pin(self.recycle_settled_session_in_operation(
                        operation,
                        Some((session_id, turn_id)),
                    ))
                    .await
                    {
                        return SettlementStep::Retry(error);
                    }
                    deliver_waiters(watch, tracked_output, completion);
                    control.mark_settled(parent_persisted);
                    self.spawn_parent_notification_if_needed(
                        session_id,
                        control,
                        child,
                        child_outcome,
                        cascade_aborted,
                    );
                    return SettlementStep::Done(None);
                }

                self.registry.remove_if_matches(session_id, turn_id);
                let next_pending = if self.background_shutdown.is_cancelled() {
                    None
                } else {
                    match self.reserve_next_pending(&operation).await {
                        Ok(next) => next,
                        Err(error) => {
                            tracing::warn!(
                                %session_id,
                                %error,
                                "failed to reserve next queued input during handoff"
                            );
                            None
                        },
                    }
                };
                drop(operation);

                deliver_waiters(watch, tracked_output, completion);
                control.mark_settled(parent_persisted);
                self.spawn_parent_notification_if_needed(
                    session_id,
                    control,
                    child,
                    child_outcome,
                    cascade_aborted,
                );

                let Some((reserved, entry)) = next_pending else {
                    return SettlementStep::Done(None);
                };
                match self
                    .start_reserved_pending_inline(reserved, entry)
                    .await
                {
                    Ok(Some(next_seed)) => SettlementStep::Done(Some(next_seed)),
                    Ok(None) | Err(_) => SettlementStep::Done(None),
                }
            },
        }
    }

    async fn persist_turn_terminal(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        finalization: Option<&TurnFinalization>,
    ) -> Result<(), TurnScheduleError> {
        match finalization {
            Some(finalization) if !finalization.terminal_persisted => {
                let session = self
                    .session_manager
                    .open(session_id.clone())
                    .await
                    .map_err(TurnScheduleError::SessionManager)?;
                finalize_turn(&session, turn_id, finalization)
                    .await
                    .map_err(TurnScheduleError::EventEmit)?;
                self.sync_durable_events_required(session_id).await
            },
            Some(_) => self.sync_durable_events_required(session_id).await,
            None => {
                let session = self
                    .session_manager
                    .open(session_id.clone())
                    .await
                    .map_err(TurnScheduleError::SessionManager)?;
                finalize_aborted_turn(&session, turn_id)
                    .await
                    .map_err(TurnScheduleError::EventEmit)?;
                self.sync_durable_events_required(session_id).await
            },
        }
    }

    fn spawn_parent_notification_if_needed(
        &self,
        child_session_id: &SessionId,
        control: &TurnControl,
        child: Option<&ChildTurnPolicy>,
        outcome: &ChildTurnOutcome,
        cascade_aborted: bool,
    ) {
        if cascade_aborted
            || control.is_parent_notification_suppressed()
            || self.background_shutdown.is_cancelled()
        {
            return;
        }
        let Some(child) = child else {
            return;
        };
        let Some(summary_hint) = child.notify_parent_on_complete.as_deref() else {
            return;
        };

        let message = build_background_agent_notification(
            child_session_id,
            child.tool_call_id.as_deref(),
            summary_hint,
            outcome,
        );
        let scheduler = self.clone();
        let parent_session_id = child.parent_session_id.clone();
        let child_sid = child_session_id.clone();
        let parent_sid_log = parent_session_id.clone();
        if let Err(error) = self.spawn_owned_named("child_completion_notification", async move {
            if let Err(error) = scheduler
                .deliver_input(
                    parent_session_id.clone(),
                    UserInput::text_only(message),
                    InputDelivery::InjectIfRunningElseStart,
                )
                .await
            {
                tracing::warn!(
                    parent_session_id = %parent_session_id,
                    child_session_id = %child_sid,
                    %error,
                    "child completion notification dropped"
                );
            }
        }) {
            tracing::warn!(
                parent_session_id = %parent_sid_log,
                child_session_id = %child_session_id,
                %error,
                "failed to schedule child completion notification"
            );
        }
    }
}

fn deliver_waiters(
    watch: &mut CompletionWatch,
    tracked_output: &mut Option<Result<TurnOutput, TurnScheduleError>>,
    completion: &TurnCompletion,
) {
    if let (Some(tx), Some(output)) = (watch.output_tx.take(), tracked_output.take()) {
        let _ = tx.send(output);
    }
    if let Some(tx) = watch.completion_tx.take() {
        let _ = tx.send(completion.clone());
    }
}
