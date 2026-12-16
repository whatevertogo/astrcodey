//! Session turn submission and finalization service.

use std::{path::PathBuf, sync::Arc};

use astrcode_core::{
    event::{DurableEventPayload, LiveEventPayload, Phase, ToolCallOutcome, TurnEndReason},
    hooks::{
        HookInput, RuntimeHookCallContext, UserMessageEnvelopePayload, UserMessageEnvelopeResult,
    },
    llm::{LlmRole, TranscriptMessageOrigin},
    message_attachment::MessageAttachment,
    runtime_ports::TurnExtensionView,
    types::*,
    user_input::UserInput,
};
use astrcode_session_projection::SessionReadModel;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{
    payload::{JSON_RPC_INTERNAL_ERROR, agent_run_completed_payload, turn_ended_payload},
    session::Session,
    session_error::SessionError,
    session_runtime_services::RuntimeGenerationView,
    tool_exec::TurnToolContext,
    turn_context::TurnError,
    turn_handle::{SharedTurnFinalization, TurnHandle},
    turn_runner::{RunTurnResult, TurnFinalization, TurnLoop, run_turn},
};

impl Session {
    fn build_turn_hook_call_context(
        &self,
        working_dir: &str,
        selection: astrcode_core::config::ModelSelection,
        llm: Arc<dyn astrcode_core::llm::LlmProvider>,
        session_store_dir: Option<PathBuf>,
        turn_id: &TurnId,
        cancellation: &CancellationToken,
    ) -> RuntimeHookCallContext {
        astrcode_core::hooks::RuntimeHookCallContext::new(
            self.id().to_string(),
            working_dir,
            selection,
            session_store_dir,
        )
        .with_turn_id(turn_id.to_string())
        .with_llm_provider(llm)
        .with_cancellation(cancellation.clone())
    }

    async fn emit_turn_start_events(
        &self,
        text: &str,
        attachments: &[MessageAttachment],
        turn_id: &TurnId,
        accepted_seq: Option<u64>,
    ) -> Result<MessageId, TurnError> {
        let user_message_id = new_message_id();
        self.emit_durable(Some(turn_id), DurableEventPayload::TurnStarted)
            .await?;
        self.emit_durable(
            Some(turn_id),
            DurableEventPayload::UserMessage {
                message_id: user_message_id.clone(),
                text: text.to_string(),
                attachments: attachments.to_vec(),
                accepted_seq,
            },
        )
        .await?;
        self.emit_live(Some(turn_id), LiveEventPayload::AgentRunStarted);
        Ok(user_message_id)
    }

    async fn prepare_turn_runner(
        &self,
        runtime_view: &TurnExtensionView,
        runtime_generation: RuntimeGenerationView,
        turn_id: &TurnId,
        cancellation_token: CancellationToken,
        session_store_dir: Option<PathBuf>,
        pre_resolved_llm: Option<(
            Arc<dyn astrcode_core::llm::LlmProvider>,
            astrcode_core::config::ModelSelection,
        )>,
    ) -> Result<TurnLoop, TurnError> {
        let approval_history = self.runtime.approval_history();
        let approval_history_path = session_store_dir
            .as_deref()
            .map(crate::permission::approval_history_path);
        approval_history
            .ensure_loaded(approval_history_path.as_deref())
            .await
            .map_err(|error| TurnError::ApprovalHistory(error.to_string()))?;

        // 仅提取启动所需元数据后立刻释放读模型 Arc，避免后续 durable 写入触发整份投影 COW 克隆。
        let (identity, system_prompt, prompt_locked, has_compactions) = {
            let initial_state = self.read_model().await?;
            (
                initial_state.identity.clone(),
                Arc::clone(&initial_state.system_prompt),
                initial_state.model_context.prompt_locked,
                !initial_state.model_context.compactions.is_empty(),
            )
        };

        let (llm, model_selection) = match pre_resolved_llm {
            Some(resolved) => resolved,
            None => runtime_generation
                .resolve_session_llm(&identity)
                .map_err(TurnError::ModelResolution)?,
        };
        let model_changed = identity.model_id != model_selection.model;
        if model_changed {
            self.emit_durable(
                None,
                DurableEventPayload::ModelIdChanged {
                    model_id: model_selection.model.clone(),
                },
            )
            .await?;
        }
        // 已形成有效对话上下文后冻结原生 system_prompt，避免中途编辑 AGENTS.md、MCP 缓存抖动或
        // 进程重启改写 token 0 击穿整个会话的 KV cache；compact、换模型或改工具边界后自动解锁刷新。
        // Inherited 会话未发生 compact 时保持冻结（共享父会话前缀缓存），compact 后允许随原生逻辑解锁刷新。
        let inherited_frozen = system_prompt.source
            == astrcode_core::event::SystemPromptSource::Inherited
            && !has_compactions;
        let keep_frozen_prompt = inherited_frozen || (!model_changed && prompt_locked);
        let (registry, tool_selection) = if keep_frozen_prompt {
            self.tool_registry_snapshot_for_identity(runtime_view, &identity)
                .await?
        } else {
            let hook_call = self.build_turn_hook_call_context(
                &identity.working_dir,
                model_selection.clone(),
                Arc::clone(&llm),
                session_store_dir.clone(),
                turn_id,
                &cancellation_token,
            );
            let prepared = self
                .prepare_runtime_snapshot(
                    runtime_view,
                    &identity,
                    system_prompt.extra.as_deref(),
                    hook_call,
                )
                .await?;
            self.persist_system_prompt(prepared.prompt, Some(&system_prompt.fingerprint))
                .await?;
            (prepared.registry, prepared.tool_selection)
        };

        let turn = TurnToolContext::for_turn(
            self,
            &runtime_generation,
            identity.working_dir,
            Arc::clone(&llm),
            model_selection,
            turn_id.clone(),
            tool_selection.unwrap_or_default(),
            session_store_dir,
            cancellation_token,
        );
        TurnLoop::new_with_llm(
            self.clone(),
            llm,
            turn,
            registry,
            runtime_view.turn_hooks_arc(),
            runtime_generation,
        )
    }

    async fn prepare_turn_runner_or_settle(
        &self,
        runtime_view: &TurnExtensionView,
        runtime_generation: RuntimeGenerationView,
        turn_id: &TurnId,
        cancellation_token: CancellationToken,
        session_store_dir: Option<PathBuf>,
        pre_resolved_llm: Option<(
            Arc<dyn astrcode_core::llm::LlmProvider>,
            astrcode_core::config::ModelSelection,
        )>,
    ) -> Result<TurnLoop, TurnError> {
        match self
            .prepare_turn_runner(
                runtime_view,
                runtime_generation,
                turn_id,
                cancellation_token,
                session_store_dir,
                pre_resolved_llm,
            )
            .await
        {
            Ok(agent) => Ok(agent),
            Err(error) => {
                self.settle_failed_turn_setup(turn_id, &error).await;
                Err(error)
            },
        }
    }

    async fn run_and_finalize_turn(
        session: Session,
        mut agent: TurnLoop,
        text: String,
        user_message_id: Option<MessageId>,
        turn_id: TurnId,
        cancellation_token: CancellationToken,
        finalization_state: SharedTurnFinalization,
    ) -> RunTurnResult {
        let mut result = run_turn(&mut agent, &text, user_message_id, &turn_id).await;
        match finalize_turn(&session, &turn_id, &result.finalization).await {
            Ok(()) => result.finalization.mark_persisted(),
            Err(error) => {
                tracing::error!(
                    session_id = %session.id(),
                    turn_id = %turn_id,
                    %error,
                    reason = ?result.finalization.reason,
                    "failed to persist turn finalization; registry must retain ownership for retry"
                );
            },
        }
        cancellation_token.cancel();
        *finalization_state.lock() = Some(result.finalization.clone());
        result
    }

    fn spawn_prepared_turn(
        &self,
        agent: TurnLoop,
        text: String,
        user_message_id: Option<MessageId>,
        turn_id: TurnId,
    ) -> TurnHandle {
        let cancellation_token = agent.cancellation_token();
        let session_for_completion = self.clone();
        let cancellation_for_task = cancellation_token.clone();
        let finalization_state = Arc::new(Mutex::new(None));
        let finalization_for_task = Arc::clone(&finalization_state);
        let join = tokio::spawn(Self::run_and_finalize_turn(
            session_for_completion,
            agent,
            text,
            user_message_id,
            turn_id,
            cancellation_for_task,
            finalization_for_task,
        ));

        TurnHandle::new(join, cancellation_token, finalization_state)
    }

    pub async fn submit(
        &self,
        input: UserInput,
        turn_id: TurnId,
        accepted_seq: Option<u64>,
    ) -> Result<TurnHandle, TurnError> {
        let cancellation_token = CancellationToken::new();
        let setup_cancellation = cancellation_token.clone().drop_guard();
        let (runtime_generation, runtime_view) =
            self.runtime_services.pin_turn_generation().await?;
        let session_store_dir = self.session_store_dir().await?;
        let (working_dir, llm, model_selection) = {
            let envelope_state = self.read_model().await?;
            let (llm, model_selection) = runtime_generation
                .resolve_session_llm(&envelope_state.identity)
                .map_err(TurnError::ModelResolution)?;
            (
                envelope_state.identity.working_dir.clone(),
                llm,
                model_selection,
            )
        };
        let UserInput { text, attachments } = self.externalize_user_input(input).await?;
        let envelope_call = self.build_turn_hook_call_context(
            &working_dir,
            model_selection.clone(),
            Arc::clone(&llm),
            session_store_dir.clone(),
            &turn_id,
            &cancellation_token,
        );
        let text = match apply_user_message_envelope(
            runtime_view.turn_hooks(),
            text,
            &attachments,
            envelope_call,
        )
        .await
        {
            Err(TurnError::InputBlocked { reason }) => {
                if let Some(accepted_seq) = accepted_seq {
                    self.emit_durable(
                        None,
                        DurableEventPayload::UserInputDiscarded {
                            accepted_seq,
                            reason: reason.clone(),
                        },
                    )
                    .await?;
                }
                return Err(TurnError::InputBlocked { reason });
            },
            result => result?,
        };
        let user_message_id = self
            .emit_turn_start_events(&text, &attachments, &turn_id, accepted_seq)
            .await?;
        let agent = self
            .prepare_turn_runner_or_settle(
                &runtime_view,
                runtime_generation,
                &turn_id,
                cancellation_token,
                session_store_dir,
                Some((llm, model_selection)),
            )
            .await?;
        setup_cancellation.disarm();
        Ok(self.spawn_prepared_turn(agent, text, Some(user_message_id), turn_id))
    }

    /// 重新驱动事件日志中仍处于 active step 的原 turn，不追加新的用户消息。
    pub async fn resume(&self, turn_id: TurnId) -> Result<TurnHandle, TurnError> {
        let cancellation_token = CancellationToken::new();
        let setup_cancellation = cancellation_token.clone().drop_guard();
        let (text, user_message_id) = {
            let state = self.read_model().await?;
            state
                .model_context
                .messages
                .iter()
                .rev()
                .find(|message| message.origin.is_none() && message.message.role == LlmRole::User)
                .map(|message| {
                    (
                        message.message.joined_display_text("\n"),
                        message.message_id.clone(),
                    )
                })
                .unwrap_or_default()
        };
        let session_store_dir = self.session_store_dir().await?;
        let (runtime_generation, runtime_view) =
            self.runtime_services.pin_turn_generation().await?;
        let agent = self
            .prepare_turn_runner_or_settle(
                &runtime_view,
                runtime_generation,
                &turn_id,
                cancellation_token,
                session_store_dir,
                None,
            )
            .await?;
        setup_cancellation.disarm();
        self.emit_live(Some(&turn_id), LiveEventPayload::AgentRunStarted);
        Ok(self.spawn_prepared_turn(agent, text, user_message_id, turn_id))
    }

    async fn settle_failed_turn_setup(&self, turn_id: &TurnId, error: &TurnError) {
        if let Err(persist_error) = self
            .emit_durable(
                Some(turn_id),
                DurableEventPayload::ErrorOccurred {
                    code: JSON_RPC_INTERNAL_ERROR,
                    message: error.to_string(),
                    recoverable: false,
                },
            )
            .await
        {
            tracing::error!(
                session_id = %self.id(),
                %turn_id,
                error = %persist_error,
                "failed to persist turn setup error"
            );
        }
        if let Err(persist_error) = self
            .emit_durable(
                Some(turn_id),
                turn_ended_payload(TurnEndReason::Failed {
                    error: error.to_string(),
                }),
            )
            .await
        {
            tracing::error!(
                session_id = %self.id(),
                %turn_id,
                error = %persist_error,
                "failed to complete turn after setup error"
            );
        }
        self.emit_live(
            Some(turn_id),
            agent_run_completed_payload(&TurnEndReason::Failed {
                error: error.to_string(),
            }),
        );
    }
}

pub(crate) async fn apply_user_message_envelope(
    turn_hooks: &dyn astrcode_core::runtime_ports::TurnHooks,
    text: String,
    attachments: &[MessageAttachment],
    call: RuntimeHookCallContext,
) -> Result<String, TurnError> {
    let original_text = text.clone();
    let ctx = HookInput::new(
        call,
        UserMessageEnvelopePayload::new(text, attachments.to_vec()),
    );
    match turn_hooks.emit_user_message_envelope(ctx).await? {
        UserMessageEnvelopeResult::Allow => Ok(original_text),
        UserMessageEnvelopeResult::ReplaceText { text } => Ok(text),
        UserMessageEnvelopeResult::AppendText { text } => {
            let mut combined = original_text;
            if !combined.is_empty() && !text.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(&text);
            Ok(combined)
        },
        UserMessageEnvelopeResult::Block { reason } => Err(TurnError::InputBlocked { reason }),
    }
}

pub async fn finalize_aborted_turn(
    session: &Session,
    turn_id: &TurnId,
) -> Result<(), SessionError> {
    finalize_aborted_turn_inner(session, turn_id, true).await
}

async fn finalize_aborted_turn_inner(
    session: &Session,
    turn_id: &TurnId,
    emit_hooks: bool,
) -> Result<(), SessionError> {
    let (pending_interrupted, has_aborted_context) = {
        let state = session.read_model().await?;
        if state.execution.phase == Phase::Idle {
            return Ok(());
        }
        let pending = state.tool_calls_needing_interruption();
        let has_aborted_context =
            state.model_context.messages.last().is_some_and(|message| {
                message.origin == Some(TranscriptMessageOrigin::TurnAborted)
            });
        (pending, has_aborted_context)
    };
    emit_interrupted_tool_results_for(
        session,
        pending_interrupted,
        Some(turn_id),
        InterruptedToolOutcome::Cancelled,
    )
    .await?;
    if !has_aborted_context {
        emit_turn_aborted_context(session, Some(turn_id)).await?;
    }
    emit_turn_ended(
        session,
        turn_id,
        &TurnEndReason::Cancelled {
            reason: "turn aborted".into(),
        },
    )
    .await?;
    if emit_hooks {
        for event in [
            astrcode_core::hooks::LifecycleEvent::TurnAborted,
            astrcode_core::hooks::LifecycleEvent::TurnEnd,
        ] {
            if let Err(error) = session.emit_lifecycle(event.clone()).await {
                tracing::warn!(
                    session_id = %session.id(),
                    %turn_id,
                    event = event.as_str(),
                    %error,
                    "aborted turn lifecycle hook failed"
                );
            }
        }
    }
    Ok(())
}

pub async fn finalize_turn(
    session: &Session,
    turn_id: &TurnId,
    finalization: &TurnFinalization,
) -> Result<(), SessionError> {
    if matches!(finalization.reason, TurnEndReason::Cancelled { .. }) {
        // TurnLoop::process_prompt 已用未取消的 cleanup token 分发过 TurnAborted 与 TurnEnd。
        return finalize_aborted_turn_inner(session, turn_id, false).await;
    }

    let phase = session.read_model().await?.execution.phase;
    if phase == Phase::Idle {
        return Ok(());
    }
    if let Some(message) = &finalization.pending_error
        && phase != Phase::Error
    {
        session
            .emit_durable(
                Some(turn_id),
                DurableEventPayload::ErrorOccurred {
                    code: JSON_RPC_INTERNAL_ERROR,
                    message: message.clone(),
                    recoverable: false,
                },
            )
            .await?;
    }
    emit_turn_ended(session, turn_id, &finalization.reason).await
}

/// 持久化 turn 完成事件并发送对应 live 事件。
async fn emit_turn_ended(
    session: &Session,
    turn_id: &TurnId,
    reason: &TurnEndReason,
) -> Result<(), SessionError> {
    let unsettled = session
        .read_model()
        .await?
        .tool_calls_needing_interruption()
        .into_iter()
        .map(|call| call.call_id.into())
        .collect::<Vec<_>>();
    if !unsettled.is_empty() {
        return Err(SessionError::UnsettledToolCalls {
            turn_id: turn_id.clone(),
            call_ids: unsettled,
        });
    }
    session
        .emit_durable(Some(turn_id), turn_ended_payload(reason.clone()))
        .await?;
    session.emit_live(Some(turn_id), agent_run_completed_payload(reason));
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedToolOutcome {
    Failed,
    Cancelled,
}

pub async fn emit_interrupted_tool_results(
    session: &Session,
    state: &SessionReadModel,
    turn_id: Option<&TurnId>,
    outcome: InterruptedToolOutcome,
) -> Result<usize, SessionError> {
    emit_interrupted_tool_results_for(
        session,
        state.tool_calls_needing_interruption(),
        turn_id,
        outcome,
    )
    .await
}

async fn emit_interrupted_tool_results_for(
    session: &Session,
    pending_calls: Vec<astrcode_session_projection::UnansweredToolCall>,
    turn_id: Option<&TurnId>,
    outcome: InterruptedToolOutcome,
) -> Result<usize, SessionError> {
    let mut emitted = 0;
    for pending in pending_calls {
        let (outcome, result) = match outcome {
            InterruptedToolOutcome::Failed => (
                ToolCallOutcome::Interrupted,
                astrcode_core::tool::ToolResult::error(
                    "tool execution interrupted before completion",
                ),
            ),
            InterruptedToolOutcome::Cancelled => (
                ToolCallOutcome::Cancelled,
                astrcode_core::tool::ToolResult::error("Tool cancelled: turn aborted"),
            ),
        };
        let payload = DurableEventPayload::ToolCallSettled {
            call_id: pending.call_id.into(),
            outcome,
            result,
        };
        session.emit_durable(turn_id, payload).await?;
        emitted += 1;
    }
    Ok(emitted)
}

pub async fn emit_turn_aborted_context(
    session: &Session,
    turn_id: Option<&TurnId>,
) -> Result<(), SessionError> {
    session
        .emit_durable(turn_id, DurableEventPayload::TurnAbortedContext)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    use astrcode_core::{
        hooks::{
            LifecycleEvent, PromptContributions, RuntimeLifecycleContext,
            RuntimePromptBuildContext, RuntimeUserMessageEnvelopeContext,
            UserMessageEnvelopeResult,
        },
        runtime_ports::{
            PromptContributor, RuntimePortError, RuntimeSnapshotProvider, RuntimeSnapshotState,
            SessionOperationsProvider, ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot,
            TurnExtensionView, TurnExtensionViewProvider, TurnHooks,
        },
    };
    use astrcode_storage::in_memory::InMemoryEventStore;

    use super::*;
    use crate::{
        SessionExtensionPorts, SessionRuntimeServices, session::SessionCreateParams,
        session_runtime::SessionRuntimeState, test_support::test_effective_config,
    };

    struct SwitchingRuntime {
        state: Arc<SwitchingState>,
    }

    struct TaggedLlm {
        max_input_tokens: usize,
    }

    #[async_trait::async_trait]
    impl astrcode_core::llm::LlmProvider for TaggedLlm {
        async fn generate_request(
            &self,
            _request: astrcode_core::llm::LlmRequest,
        ) -> Result<
            tokio::sync::mpsc::UnboundedReceiver<astrcode_core::llm::LlmEvent>,
            astrcode_core::llm::LlmError,
        > {
            unreachable!("the lifecycle probe stops before the provider stage")
        }

        fn model_limits(&self) -> astrcode_core::llm::ModelLimits {
            astrcode_core::llm::ModelLimits {
                max_input_tokens: self.max_input_tokens,
                max_output_tokens: 1_024,
            }
        }
    }

    struct SwitchingState {
        current_generation: AtomicU64,
        runtime_services: OnceLock<Arc<SessionRuntimeServices>>,
        runtime_published: AtomicBool,
        calls: Mutex<Vec<String>>,
        hook_calls: Mutex<Vec<RecordedHookCall>>,
        model_calls: Mutex<Vec<String>>,
    }

    struct RecordedHookCall {
        operation: String,
        turn_id: Option<String>,
        cancellation: CancellationToken,
    }

    struct TaggedRuntimeView {
        generation: u64,
        state: Arc<SwitchingState>,
    }

    impl TaggedRuntimeView {
        fn record(&self, operation: &str) {
            self.state
                .calls
                .lock()
                .unwrap()
                .push(format!("{}:{operation}", self.generation));
        }

        fn record_hook(&self, operation: &str, call: &RuntimeHookCallContext) {
            self.record(operation);
            match (call.turn_id(), call.llm_provider()) {
                (Some(_), Some(provider)) => {
                    self.state.model_calls.lock().unwrap().push(format!(
                        "{operation}:{}",
                        provider.model_limits().max_input_tokens,
                    ));
                },
                (None, None) => {},
                _ => panic!("model provider and turn identity must be scoped together"),
            }
            self.state
                .hook_calls
                .lock()
                .unwrap()
                .push(RecordedHookCall {
                    operation: operation.to_owned(),
                    turn_id: call.turn_id().map(str::to_owned),
                    cancellation: call.cancellation().clone(),
                });
        }
    }

    #[async_trait::async_trait]
    impl ToolCatalogProvider for TaggedRuntimeView {
        fn revision(&self) -> u64 {
            self.generation
        }

        async fn tool_catalog(
            &self,
            _scope: &ToolCatalogScope,
        ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
            self.record("tool_catalog");
            Ok(ToolCatalogSnapshot::complete(self.generation, Vec::new()))
        }
    }

    #[async_trait::async_trait]
    impl PromptContributor for TaggedRuntimeView {
        async fn collect_prompt_contributions(
            &self,
            ctx: RuntimePromptBuildContext,
        ) -> Result<PromptContributions, RuntimePortError> {
            self.record_hook("prompt", ctx.call());
            Ok(PromptContributions::default())
        }
    }

    #[async_trait::async_trait]
    impl TurnHooks for TaggedRuntimeView {
        async fn emit_user_message_envelope(
            &self,
            ctx: RuntimeUserMessageEnvelopeContext,
        ) -> Result<UserMessageEnvelopeResult, RuntimePortError> {
            self.record_hook("envelope", ctx.call());
            self.state.current_generation.store(2, Ordering::Release);
            if !self.state.runtime_published.swap(true, Ordering::AcqRel) {
                let runtime_services = self.state.runtime_services.get().unwrap();
                // 与生产 commit_with 的 publish 回调一致:发布新 core generation 时携带
                // 与其匹配的 extension epoch,否则下一 turn 的 pin 永远无法收敛。
                let extension_generation = self.state.current_generation.load(Ordering::Acquire);
                runtime_services.publish_runtime_generation_for_extension(
                    runtime_services.read_effective().as_ref().clone(),
                    Arc::new(TaggedLlm {
                        max_input_tokens: 3,
                    }),
                    extension_generation,
                );
            }
            Ok(UserMessageEnvelopeResult::Allow)
        }

        async fn emit_lifecycle(
            &self,
            event: LifecycleEvent,
            ctx: RuntimeLifecycleContext,
        ) -> Result<(), RuntimePortError> {
            self.record_hook(
                match event {
                    LifecycleEvent::TurnStart => "turn_start",
                    LifecycleEvent::UserPromptSubmit => "prompt_submit",
                    LifecycleEvent::TurnEnd => "turn_end",
                    _ => "other_lifecycle",
                },
                ctx.call(),
            );
            if event == LifecycleEvent::UserPromptSubmit {
                Err(RuntimePortError::Internal(
                    "stop before provider call".into(),
                ))
            } else {
                Ok(())
            }
        }
    }

    impl TurnExtensionViewProvider for SwitchingRuntime {
        fn turn_extension_view(&self) -> TurnExtensionView {
            let generation = self.state.current_generation.load(Ordering::Acquire);
            let view = Arc::new(TaggedRuntimeView {
                generation,
                state: Arc::clone(&self.state),
            });
            let tool_catalog: Arc<dyn ToolCatalogProvider> = view.clone();
            let prompt_contributor: Arc<dyn PromptContributor> = view.clone();
            let turn_hooks: Arc<dyn TurnHooks> = view;
            TurnExtensionView::new(generation, tool_catalog, prompt_contributor, turn_hooks)
        }
    }

    impl RuntimeSnapshotProvider for SwitchingRuntime {
        fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
            RuntimeSnapshotState::Stable(self.state.current_generation.load(Ordering::Acquire))
        }
    }

    impl SessionOperationsProvider for SwitchingRuntime {}

    #[tokio::test]
    async fn turn_pins_extension_and_model_generations_before_first_hook() {
        let state = Arc::new(SwitchingState {
            current_generation: AtomicU64::new(1),
            runtime_services: OnceLock::new(),
            runtime_published: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            hook_calls: Mutex::new(Vec::new()),
            model_calls: Mutex::new(Vec::new()),
        });
        let extension_runtime = Arc::new(SwitchingRuntime {
            state: Arc::clone(&state),
        });
        let main_llm: Arc<dyn astrcode_core::llm::LlmProvider> = Arc::new(TaggedLlm {
            max_input_tokens: 1,
        });
        let runtime_services = Arc::new(SessionRuntimeServices::new(
            main_llm,
            test_effective_config(astrcode_core::config::ContextSettings {
                auto_compact_enabled: false,
                ..Default::default()
            }),
            SessionExtensionPorts::from_adapter(extension_runtime),
        ));
        state
            .runtime_services
            .set(Arc::clone(&runtime_services))
            .unwrap_or_else(|_| panic!("runtime services already set"));
        let session_id = new_session_id();
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new(session_id, store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services,
        })
        .await
        .unwrap();

        state.calls.lock().unwrap().clear();
        state.hook_calls.lock().unwrap().clear();
        state.model_calls.lock().unwrap().clear();
        state.current_generation.store(1, Ordering::Release);
        let turn_id = new_turn_id();
        let handle = session
            .submit(
                UserInput::text_only("pin generation"),
                turn_id.clone(),
                None,
            )
            .await
            .unwrap();
        let result = handle.wait().await.unwrap();
        assert!(result.output.is_err());
        assert_eq!(state.current_generation.load(Ordering::Acquire), 2);

        let calls = state.calls.lock().unwrap().clone();
        for expected in [
            "1:envelope",
            "1:tool_catalog",
            "1:prompt",
            "1:turn_start",
            "1:prompt_submit",
            "1:turn_end",
        ] {
            assert!(
                calls.iter().any(|call| call == expected),
                "calls: {calls:?}"
            );
        }
        assert!(
            calls.iter().all(|call| call.starts_with("1:")),
            "turn mixed extension generations: {calls:?}"
        );
        let model_calls = state.model_calls.lock().unwrap().clone();
        assert!(
            model_calls.iter().all(|call| call.ends_with(":1")),
            "turn mixed core model generations: {model_calls:?}"
        );

        {
            let hook_calls = state.hook_calls.lock().unwrap();
            for operation in ["envelope", "prompt", "turn_start", "prompt_submit"] {
                let call = hook_calls
                    .iter()
                    .find(|call| call.operation == operation)
                    .unwrap_or_else(|| panic!("missing {operation} hook context"));
                assert_eq!(call.turn_id.as_deref(), Some(turn_id.as_str()));
                assert!(
                    call.cancellation.is_cancelled(),
                    "{operation} did not observe turn cancellation"
                );
            }
            // TurnEnd 使用独立清理 token，避免 turn 退出/中止时立刻取消 NonBlocking 清理扩展。
            let turn_end_call = hook_calls
                .iter()
                .find(|call| call.operation == "turn_end")
                .expect("missing turn_end hook context");
            assert_eq!(turn_end_call.turn_id.as_deref(), Some(turn_id.as_str()));
            assert!(
                !turn_end_call.cancellation.is_cancelled(),
                "turn_end must use a fresh cleanup token decoupled from turn exit cancellation"
            );
        }

        state.calls.lock().unwrap().clear();
        state.hook_calls.lock().unwrap().clear();
        state.model_calls.lock().unwrap().clear();
        let next_turn_id = new_turn_id();
        let next = session
            .submit(
                UserInput::text_only("use published generation"),
                next_turn_id,
                None,
            )
            .await
            .unwrap();
        assert!(next.wait().await.unwrap().output.is_err());

        let calls = state.calls.lock().unwrap().clone();
        assert!(
            calls.iter().all(|call| call.starts_with("2:")),
            "new turn did not use the published extension generation: {calls:?}"
        );
        let model_calls = state.model_calls.lock().unwrap().clone();
        assert!(
            model_calls.iter().all(|call| call.ends_with(":3")),
            "new turn did not use the published model generation: {model_calls:?}"
        );
    }
}
