//! TurnLoop — 临时回合处理器与回合驱动。
//!
//! 负责处理一轮完整的对话：调用 LLM、执行工具调用、
//! 分发扩展钩子事件，并将事件流式传输给客户端。
//! Agent 是无状态的短暂对象，处理完一个回合后即被丢弃。

use std::sync::Arc;

use astrcode_context::{
    token_budget::{PromptTokenSnapshot, compact_threshold_tokens, request_max_output_tokens},
    token_estimate,
};
use astrcode_core::{
    event::{
        AssistantAttemptOutcome, DurableEventPayload, StepEndReason, TurnCompletionReason,
        TurnEndReason,
    },
    hooks::{
        ContinueAfterStopResult, LifecycleEvent, ProviderEvent, ProviderRequestId, ProviderResult,
        RuntimeLifecycleContext, runtime_continue_after_stop_context,
        runtime_lifecycle_for_step_start, runtime_provider_settlement_context,
    },
    llm::{
        LlmContent, LlmError, LlmEvent, LlmMessage, LlmRequest, LlmRole, LlmTokenUsage,
        LlmTokenUsageSource, provider_visible_messages, provider_visible_shared_messages,
    },
    runtime_ports::{ProviderRequestAcknowledgements, TurnHooks},
    tool::ToolDefinition,
    types::*,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    compaction::{
        CompactionHost, PreparedProviderHistory, plan_auto_compaction, prepare_provider_history,
        run_reactive_compaction,
    },
    llm_stream::{
        StreamFailure, StreamOutcome, StreamResponse, consume_llm_stream,
        non_empty_reasoning_content,
    },
    projection_context::context_snapshot,
    session::Session,
    session_runtime_services::RuntimeGenerationView,
    steer::absorbable_inputs_for_turn,
    tool_exec::TurnToolContext,
    tool_pipeline::ToolCalls,
    tool_types::ExecuteToolBatch,
    turn_context::{SharedTurnContext, TurnError, emit_lifecycle_best_effort},
    turn_publish::{TurnEventBridge, TurnEvents},
    turn_stages::{PreparedProviderRequest, TurnState},
};

/// 运行 agent 的一次 process_prompt；durable 在 turn 内同步写入，live 经 TurnEvents 直发。
///
/// 返回的 `emitted_error` 表示 turn 内是否已持久化 durable ErrorOccurred（`TurnEvents`
/// 内部标志）；它只在 turn 结束后立即读取有效，finalizer 据此避免重复补发错误事件。
pub(crate) async fn drive_agent(
    agent: &mut TurnLoop,
    user_text: &str,
    turn_id: &TurnId,
) -> (Result<TurnOutput, TurnError>, bool) {
    let publisher = Arc::new(TurnEvents::new(agent.session().clone(), turn_id.clone()));
    let output = agent.process_prompt(user_text, &publisher).await;
    (output, publisher.emitted_error())
}

/// 一次 turn 的临时执行器；durable projection 是跨 turn 状态。
pub(crate) struct TurnLoop {
    session: Session,
    llm: Arc<dyn astrcode_core::llm::LlmProvider>,
    runtime_generation: RuntimeGenerationView,
    cancellation_token: CancellationToken,
    extension_hooks: Arc<dyn TurnHooks>,
    tools: ToolCalls,
}

/// Step 阶段间共享的 hook/publisher 上下文。
struct StepHooks<'a> {
    extension_runner: &'a dyn TurnHooks,
    publisher: &'a Arc<TurnEvents>,
}

/// 连续相同 `input_tokens` 达到该步数时告警(frozen provider 视图检测)。
const FROZEN_INPUT_TOKENS_STREAK_WARN: u32 = 3;

impl TurnLoop {
    pub(crate) fn session(&self) -> &Session {
        &self.session
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    fn shared(&self) -> &SharedTurnContext {
        self.tools.shared()
    }

    fn compaction_host<'a>(&'a self, extension_runner: &'a dyn TurnHooks) -> CompactionHost<'a> {
        CompactionHost {
            session: &self.session,
            llm: &self.llm,
            context_assembler: self.runtime_generation.context_assembler(),
            hook_call: self.shared().hook_call_context(),
            extension_runner,
            breaker: self.session.runtime().compact_circuit_breaker(),
        }
    }

    async fn recover_context_overflow(
        &self,
        extension_runner: &dyn TurnHooks,
        state: &mut TurnState,
        publisher: &TurnEvents,
    ) -> Result<bool, TurnError> {
        if state.reactive_compact_used() {
            return Ok(false);
        }

        state.mark_reactive_compact_used();
        let host = self.compaction_host(extension_runner);
        run_reactive_compaction(&host, state, publisher).await
    }

    pub(crate) fn new_with_llm(
        session: Session,
        llm: Arc<dyn astrcode_core::llm::LlmProvider>,
        turn: TurnToolContext,
        tool_registry: Arc<crate::ToolRegistry>,
        extension_hooks: Arc<dyn TurnHooks>,
        runtime_generation: RuntimeGenerationView,
    ) -> Result<Self, TurnError> {
        let cancellation_token = turn.shared.cancellation_token.clone();
        let tools = ToolCalls::new(
            turn,
            tool_registry,
            Arc::clone(&extension_hooks),
            session.clone(),
            runtime_generation.max_parallel_tool_calls(),
        );
        let context_settings = runtime_generation.context_assembler().settings();
        session
            .runtime()
            .compact_circuit_breaker()
            .lock()
            .configure(
                context_settings.compact_circuit_breaker_threshold,
                std::time::Duration::from_secs(
                    context_settings.compact_circuit_breaker_cooldown_secs,
                ),
            );
        Ok(Self {
            session,
            llm,
            runtime_generation,
            cancellation_token,
            extension_hooks,
            tools,
        })
    }

    pub(crate) async fn process_prompt(
        &mut self,
        user_text: &str,
        publisher: &Arc<TurnEvents>,
    ) -> Result<TurnOutput, TurnError> {
        let extension_runner = Arc::clone(&self.extension_hooks);
        let event_bridge = TurnEventBridge::start(Arc::clone(publisher), self.tools.shared_mut());
        let result = self.process_prompt_inner(publisher).await;
        match &result {
            Ok(output) => {
                let end_ctx = self.shared().cleanup_lifecycle_ctx_with_exchange(
                    user_text.to_string(),
                    output.text.clone(),
                );
                emit_lifecycle_best_effort(
                    extension_runner.as_ref(),
                    LifecycleEvent::TurnEnd,
                    end_ctx,
                )
                .await;
            },
            Err(TurnError::Aborted) => {
                emit_lifecycle_best_effort(
                    extension_runner.as_ref(),
                    LifecycleEvent::TurnAborted,
                    self.shared().cleanup_lifecycle_ctx(),
                )
                .await;
                emit_lifecycle_best_effort(
                    extension_runner.as_ref(),
                    LifecycleEvent::TurnEnd,
                    self.shared().cleanup_lifecycle_ctx(),
                )
                .await;
            },
            Err(_) => {
                emit_lifecycle_best_effort(
                    extension_runner.as_ref(),
                    LifecycleEvent::TurnEnd,
                    self.shared().cleanup_lifecycle_ctx(),
                )
                .await;
            },
        }
        let ingress_result = event_bridge.shutdown(self.tools.shared_mut()).await;
        match (result, ingress_result) {
            (Ok(output), Ok(())) => Ok(output),
            (Ok(_), Err(error)) => Err(error),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(ingress_error)) => {
                tracing::warn!(
                    error = %ingress_error,
                    "turn event ingress also failed while the turn was failing"
                );
                Err(error)
            },
        }
    }

    async fn process_prompt_inner(
        &mut self,
        publisher: &Arc<TurnEvents>,
    ) -> Result<TurnOutput, TurnError> {
        let all_tools = self.tools.list_tool_snapshots();
        let extension_runner = Arc::clone(&self.extension_hooks);

        let lifecycle_ctx = self.shared().lifecycle_ctx();
        // TurnStart 与 UserPromptSubmit 均允许 Blocking，必须按序串行派发，确保 TurnStart
        // 先完成初始化。
        extension_runner
            .emit_lifecycle(LifecycleEvent::TurnStart, lifecycle_ctx.clone())
            .await?;
        extension_runner
            .emit_lifecycle(LifecycleEvent::UserPromptSubmit, lifecycle_ctx.clone())
            .await?;

        let initial_model = publisher.snapshot_model().await;
        let mut state = TurnState::new(
            all_tools,
            initial_model
                .as_ref()
                .ok()
                .and_then(|model| model.execution.active_step.as_ref()),
        );
        if let Err(error) = &initial_model {
            // 拿不到快照就丢失 active_step 恢复信息,必须可观测。
            tracing::warn!(
                error = %error,
                "failed to snapshot model at turn start; resuming without active step state"
            );
        }

        // Step
        loop {
            self.check_aborted()?;
            match self
                .run_one_step(
                    &mut state,
                    extension_runner.as_ref(),
                    &lifecycle_ctx,
                    publisher,
                )
                .await?
            {
                StepOutcome::Continue => continue,
                StepOutcome::Finished(output) => return Ok(output),
            }
        }
    }

    /// 单个 agent step：保证 `StepStart` / `StepEnd` 与 `tool_deduplicator.end_step` 严格配对。
    async fn run_one_step(
        &mut self,
        state: &mut TurnState,
        extension_runner: &dyn TurnHooks,
        lifecycle_ctx: &RuntimeLifecycleContext,
        publisher: &Arc<TurnEvents>,
    ) -> Result<StepOutcome, TurnError> {
        let (step_index, attempt) = state.begin_step();
        publisher
            .durable(DurableEventPayload::StepStarted {
                step_index,
                attempt,
            })
            .await?;
        let mut step_started_hook_emitted = false;
        let result = self
            .step_body(
                state,
                extension_runner,
                lifecycle_ctx,
                publisher,
                &mut step_started_hook_emitted,
            )
            .await;
        if step_started_hook_emitted {
            emit_lifecycle_best_effort(
                extension_runner,
                LifecycleEvent::StepEnd,
                self.shared().cleanup_lifecycle_ctx(),
            )
            .await;
        }
        state.tool_deduplicator_mut().end_step();
        let reason = match &result {
            Ok(StepOutcome::Continue) => StepEndReason::Continue,
            Ok(StepOutcome::Finished(output)) => StepEndReason::Completed {
                finish_reason: output.finish_reason,
            },
            Err(TurnError::Aborted) => StepEndReason::Cancelled,
            Err(error) => StepEndReason::Failed {
                error: error.to_string(),
            },
        };
        let settled = publisher
            .durable(DurableEventPayload::StepEnded {
                step_index,
                attempt,
                reason,
            })
            .await;
        // 原始执行错误优先；写入错误不能把失败步骤变成新的成功结果。
        if result.is_ok() {
            settled?;
        } else if let Err(error) = settled {
            tracing::warn!(%error, "failed to persist step end after execution error");
        }
        result
    }

    async fn step_body(
        &mut self,
        state: &mut TurnState,
        extension_runner: &dyn TurnHooks,
        lifecycle_ctx: &RuntimeLifecycleContext,
        publisher: &Arc<TurnEvents>,
        step_started_hook_emitted: &mut bool,
    ) -> Result<StepOutcome, TurnError> {
        let mid_turn_synced = self
            .sync_mid_turn_user_messages(extension_runner, publisher)
            .await?;
        let step_ctx = runtime_lifecycle_for_step_start(lifecycle_ctx.clone(), mid_turn_synced);

        extension_runner
            .emit_lifecycle(LifecycleEvent::StepStart, step_ctx)
            .await?;
        *step_started_hook_emitted = true;

        let visible_tools = state.visible_tools_shared();
        let prepared = match timed_stage(
            "prepare",
            self.prepare_stage(extension_runner, state, &visible_tools, publisher),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(TurnError::Llm(LlmError::ContextWindowExceeded { .. })) => {
                return self
                    .recover_or_fail(extension_runner, state, publisher)
                    .await;
            },
            Err(error) => return Err(error),
        };

        // Provider 流只产生临时预览。工具在完整 assistant 消息和 durable intent
        // 提交后执行，避免进程退出后无法判断副作用是否发生。
        let outcome = match timed_stage(
            "llm",
            self.llm_stage(
                &prepared,
                &visible_tools,
                publisher,
                state,
                extension_runner,
            ),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(TurnError::Llm(LlmError::ContextWindowExceeded { .. })) => {
                return self
                    .recover_or_fail(extension_runner, state, publisher)
                    .await;
            },
            Err(error) => return Err(error),
        };

        if outcome.needs_context_recovery() {
            return self
                .recover_or_fail(extension_runner, state, publisher)
                .await;
        }

        let hooks = StepHooks {
            extension_runner,
            publisher,
        };
        if outcome.response.tool_calls.is_empty() {
            timed_stage(
                "complete",
                self.complete_stage(&hooks, state, outcome, prepared),
            )
            .await
        } else {
            timed_stage(
                "tool_calls",
                self.tool_calls_stage(&hooks, state, outcome, prepared),
            )
            .await
        }
    }

    async fn complete_stage(
        &self,
        hooks: &StepHooks<'_>,
        state: &mut TurnState,
        outcome: StreamOutcome,
        prepared: PreparedProviderRequest,
    ) -> Result<StepOutcome, TurnError> {
        let StreamOutcome {
            response,
            finish_reason,
        } = outcome;
        let StreamResponse {
            text,
            reasoning_content,
            ..
        } = response;
        let reasoning_content = non_empty_reasoning_content(reasoning_content);
        let assistant_text_for_continue = text.clone();
        state.record_assistant_text(&text, reasoning_content);
        self.acknowledge_provider_request(
            hooks.extension_runner,
            hooks.publisher,
            &prepared.request_id,
            &prepared.acknowledgements,
        )
        .await?;

        // 先派发 AfterProviderResponse，再决定是否 ContinueOneStep / 吸收 mid-turn steer / 结束；
        // StepEnd 由外层 run_one_step 在本函数返回后统一派发，与 tool_calls_stage 顺序一致。
        let hook_messages = state.provider_response_messages(prepared.messages);
        self.dispatch_after_provider_response(
            hooks.extension_runner,
            prepared.request_id,
            hook_messages,
            state,
        )
        .await?;

        if self
            .should_continue_after_stop(
                hooks.extension_runner,
                &assistant_text_for_continue,
                finish_reason.as_str(),
                state,
            )
            .await?
        {
            return Ok(StepOutcome::Continue);
        }

        if self
            .has_pending_mid_turn_user_messages(hooks.publisher)
            .await?
        {
            tracing::debug!("pending mid-turn user messages; running one more agent step");
            return Ok(StepOutcome::Continue);
        }

        let text = state.take_output_text();
        Ok(StepOutcome::Finished(TurnOutput {
            text,
            finish_reason,
        }))
    }

    async fn tool_calls_stage(
        &self,
        hooks: &StepHooks<'_>,
        state: &mut TurnState,
        outcome: StreamOutcome,
        prepared: PreparedProviderRequest,
    ) -> Result<StepOutcome, TurnError> {
        let StreamResponse {
            text,
            reasoning_content,
            tool_calls,
            ..
        } = outcome.response;
        state.record_assistant_tool_calls(
            &text,
            non_empty_reasoning_content(reasoning_content),
            &tool_calls,
        );
        self.tools_stage(hooks, prepared, state, &tool_calls)
            .await?;
        Ok(StepOutcome::Continue)
    }

    /// 上下文溢出恢复：reactive compaction 成功则继续 step，否则返回 `CompactExhausted`。
    async fn recover_or_fail(
        &self,
        extension_runner: &dyn TurnHooks,
        state: &mut TurnState,
        publisher: &TurnEvents,
    ) -> Result<StepOutcome, TurnError> {
        if self
            .recover_context_overflow(extension_runner, state, publisher)
            .await?
        {
            Ok(StepOutcome::Continue)
        } else {
            Err(TurnError::CompactExhausted)
        }
    }

    async fn prepare_stage(
        &mut self,
        extension_runner: &dyn TurnHooks,
        state: &TurnState,
        visible_tools: &[ToolDefinition],
        publisher: &Arc<TurnEvents>,
    ) -> Result<PreparedProviderRequest, TurnError> {
        let host = self.compaction_host(extension_runner);
        let model = publisher.snapshot_model().await?;
        let snapshot = context_snapshot(&model);
        let llm = Arc::clone(host.llm);
        let tools_tokens = state.tools_token_estimate();
        let compaction_plan =
            plan_auto_compaction(&host, &snapshot, visible_tools, tools_tokens).await;

        let PreparedProviderHistory { snapshot, messages } = prepare_provider_history(
            &host,
            state,
            snapshot,
            compaction_plan,
            visible_tools,
            publisher,
        )
        .await?;

        let mut messages = snapshot.request_messages(messages);
        if let Some(reminder) = state.tool_deduplicator().check_reminder() {
            tracing::debug!("injecting tool deduplication system-reminder");
            messages.push(Arc::new(LlmMessage::user(reminder)));
        }
        let request_id = ProviderRequestId::new(uuid::Uuid::new_v4().to_string());
        let (messages, acknowledgements) = self
            .apply_before_provider_request_hook(extension_runner, request_id.clone(), messages)
            .await?;
        let model_limits = llm.model_limits();
        let model_context_window = model_limits.max_input_tokens;
        let token_snapshot = PromptTokenSnapshot {
            context_tokens: snapshot.estimate_input_tokens(
                &messages,
                tools_tokens,
                model_context_window,
            ),
            threshold_tokens: compact_threshold_tokens(
                model_context_window,
                self.runtime_generation
                    .context_assembler()
                    .settings()
                    .compact_threshold_percent,
            ),
            max_input_tokens: model_context_window,
            max_output_tokens: model_limits.max_output_tokens,
        };
        let max_output_tokens =
            request_max_output_tokens(token_snapshot, llm.minimum_output_tokens()).ok_or_else(
                || {
                    TurnError::Llm(LlmError::ContextWindowExceeded {
                        message: "local context budget leaves no output capacity".into(),
                    })
                },
            )?;
        Ok(PreparedProviderRequest {
            llm,
            request_id,
            messages,
            max_output_tokens,
            acknowledgements,
        })
    }

    async fn llm_stage(
        &self,
        prepared: &PreparedProviderRequest,
        tools: &[ToolDefinition],
        publisher: &TurnEvents,
        state: &mut TurnState,
        extension_runner: &dyn TurnHooks,
    ) -> Result<StreamOutcome, TurnError> {
        let response = StreamResponse::empty(new_message_id());
        let result = match self
            .start_provider_stream(
                &prepared.llm,
                prepared.messages.clone(),
                tools,
                prepared.max_output_tokens,
            )
            .await
        {
            Ok(rx) => {
                consume_llm_stream(
                    rx,
                    publisher,
                    response,
                    &self.cancellation_token,
                    prepared.llm.model_limits().max_input_tokens,
                    Some((extension_runner, self.shared())),
                )
                .await
            },
            Err(error) => Err(Box::new(StreamFailure { response, error })),
        };
        match result {
            Ok(outcome) => {
                let (outcome, attempt) = if outcome.needs_context_recovery() {
                    (
                        outcome,
                        AssistantAttemptOutcome::Failed {
                            error: "model reached the output limit before producing a reply".into(),
                        },
                    )
                } else {
                    (
                        self.with_usage_fallback(
                            outcome,
                            &prepared.llm,
                            &prepared.messages,
                            tools,
                            state.tools_token_estimate(),
                        )
                        .await,
                        AssistantAttemptOutcome::Completed,
                    )
                };
                outcome
                    .response
                    .settle(
                        publisher,
                        attempt,
                        prepared.llm.model_limits().max_input_tokens,
                    )
                    .await?;
                self.record_input_tokens(outcome.response.usage.as_ref(), state);
                Ok(outcome)
            },
            Err(failure) => {
                let outcome = match &failure.error {
                    TurnError::Aborted => AssistantAttemptOutcome::Cancelled,
                    error => AssistantAttemptOutcome::Failed {
                        error: error.to_string(),
                    },
                };
                if let Err(error) = failure
                    .response
                    .settle(
                        publisher,
                        outcome,
                        prepared.llm.model_limits().max_input_tokens,
                    )
                    .await
                {
                    tracing::warn!(%error, "could not settle failed model attempt");
                }
                if !matches!(
                    &failure.error,
                    TurnError::Aborted | TurnError::Llm(LlmError::ContextWindowExceeded { .. })
                ) && let Err(error) = publisher
                    .durable_error(
                        crate::payload::JSON_RPC_INTERNAL_ERROR,
                        failure.error.to_string(),
                        false,
                    )
                    .await
                {
                    tracing::warn!(%error, "could not persist provider error; keeping original failure");
                }
                self.record_input_tokens(failure.response.usage.as_ref(), state);
                Err(failure.error)
            },
        }
    }

    /// 连续步骤的输入 token 数恒定时，提示检查 provider 视图是否被冻结。
    fn record_input_tokens(&self, usage: Option<&LlmTokenUsage>, state: &mut TurnState) {
        if let Some(input_tokens) = usage.and_then(|usage| usage.input_tokens) {
            let streak = state.record_step_input_tokens(input_tokens);
            if streak >= FROZEN_INPUT_TOKENS_STREAK_WARN {
                tracing::warn!(
                    target: "astrcode::perf",
                    input_tokens,
                    streak,
                    "input_tokens identical across consecutive steps; provider view may be frozen"
                );
            }
        }
    }

    async fn acknowledge_provider_request(
        &self,
        extension_runner: &dyn TurnHooks,
        publisher: &TurnEvents,
        request_id: &ProviderRequestId,
        acknowledgements: &ProviderRequestAcknowledgements,
    ) -> Result<(), TurnError> {
        if acknowledgements.is_empty() {
            return Ok(());
        }
        publisher.sync_durable_events().await?;
        let context = runtime_provider_settlement_context(
            self.shared().hook_call_context(),
            request_id.clone(),
        );
        if let Err(error) = extension_runner
            .acknowledge_provider_request(context, acknowledgements.clone())
            .await
        {
            tracing::warn!(
                request_id = %request_id,
                error = %error,
                "provider cycle committed but one or more contribution acknowledgements failed"
            );
        }
        Ok(())
    }

    async fn with_usage_fallback(
        &self,
        mut outcome: StreamOutcome,
        llm: &Arc<dyn astrcode_core::llm::LlmProvider>,
        request_messages: &[Arc<LlmMessage>],
        tools: &[ToolDefinition],
        tools_token_estimate: usize,
    ) -> StreamOutcome {
        if outcome.response.usage.is_none() {
            outcome.response.usage = self
                .fallback_token_usage(llm, request_messages, tools, tools_token_estimate)
                .await;
        }
        outcome
    }

    async fn fallback_token_usage(
        &self,
        llm: &Arc<dyn astrcode_core::llm::LlmProvider>,
        request_messages: &[Arc<LlmMessage>],
        tools: &[ToolDefinition],
        tools_token_estimate: usize,
    ) -> Option<LlmTokenUsage> {
        let model = &self.shared().model_selection;
        let (input_tokens, source) = match llm
            .count_input_tokens(request_messages.to_vec(), tools.to_vec())
            .await
        {
            Ok(count) => {
                tracing::warn!(
                    provider = %model.provider_kind,
                    model = %model.model,
                    stage = "turn_usage",
                    "provider stream did not include usage; recording provider count fallback"
                );
                (
                    Some(count.input_tokens),
                    LlmTokenUsageSource::ProviderCountFallback,
                )
            },
            Err(error) => {
                tracing::warn!(
                    provider = %model.provider_kind,
                    model = %model.model,
                    stage = "turn_usage",
                    error = %error,
                    "provider stream did not include usage and provider count failed; recording \
                     local estimate fallback"
                );
                let local_tokens = token_estimate::estimate_request_tokens(request_messages, None)
                    .saturating_add(tools_token_estimate);
                (
                    Some(local_tokens as u64),
                    LlmTokenUsageSource::LocalEstimateFallback,
                )
            },
        };
        Some(LlmTokenUsage {
            input_tokens,
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            input_accounting: Some(astrcode_core::llm::LlmInputTokenAccounting::Inclusive),
            output_tokens: None,
            reasoning_output_tokens: None,
            total_tokens: None,
            source: Some(source),
        })
    }

    async fn tools_stage(
        &self,
        hooks: &StepHooks<'_>,
        prepared: PreparedProviderRequest,
        state: &mut TurnState,
        tool_calls: &[crate::tool_types::StreamedToolCall],
    ) -> Result<(), TurnError> {
        let PreparedProviderRequest {
            request_id,
            messages,
            acknowledgements,
            ..
        } = prepared;
        let hook_messages = state.provider_response_messages(messages);
        self.dispatch_after_provider_response(
            hooks.extension_runner,
            request_id.clone(),
            hook_messages,
            state,
        )
        .await?;

        let visible_tools = state.visible_tools_shared();

        let plan = self
            .tools
            .prepare_tool_batch(tool_calls, &visible_tools, state)
            .await?;
        self.tools
            .declare_tool_batch(&plan, hooks.publisher)
            .await?;
        self.acknowledge_provider_request(
            hooks.extension_runner,
            hooks.publisher,
            &request_id,
            &acknowledgements,
        )
        .await?;

        let discovered_tools = self
            .tools
            .execute_and_commit(ExecuteToolBatch {
                batch: plan,
                tools: visible_tools,
                state,
                publisher: Arc::clone(hooks.publisher),
            })
            .await?;
        state.activate_deferred_tools(discovered_tools);
        Ok(())
    }

    /// 运行 `BeforeRequest` 扩展钩子。返回值覆盖 LLM 请求的 messages。
    ///
    /// `ProviderContext` 共享持有 `Vec<Arc<LlmMessage>>`，传入只需 `Arc` 指针拷贝；
    /// 扩展的 Replace/Append 输出保持 owned 契约，在边界处包 `Arc`。
    async fn apply_before_provider_request_hook(
        &self,
        extension_runner: &dyn TurnHooks,
        request_id: ProviderRequestId,
        send_messages: Vec<Arc<LlmMessage>>,
    ) -> Result<(Vec<Arc<LlmMessage>>, ProviderRequestAcknowledgements), TurnError> {
        let preparation = extension_runner
            .prepare_provider_request(
                self.shared()
                    .provider_ctx(request_id, send_messages.clone()),
            )
            .await?;
        let (result, acknowledgements) = preparation.into_parts();
        let messages = match result {
            ProviderResult::Block { reason } => Err(TurnError::ProviderBlocked { reason }),
            ProviderResult::ReplaceMessages { messages } => {
                tracing::debug!(
                    message_count = messages.len(),
                    "BeforeProviderRequest ReplaceMessages applies only to this LLM request (not \
                     durable)"
                );
                Ok(provider_visible_messages(messages)
                    .into_iter()
                    .map(Arc::new)
                    .collect())
            },
            ProviderResult::AppendMessages { messages } => {
                tracing::debug!(
                    message_count = messages.len(),
                    "BeforeProviderRequest AppendMessages applies only to this LLM request (not \
                     durable)"
                );
                let mut combined = send_messages;
                combined.extend(messages.into_iter().map(Arc::new));
                Ok(provider_visible_shared_messages(combined))
            },
            ProviderResult::Allow => Ok(send_messages),
        }?;
        Ok((messages, acknowledgements))
    }

    async fn start_provider_stream(
        &self,
        llm: &Arc<dyn astrcode_core::llm::LlmProvider>,
        send_messages: Vec<Arc<LlmMessage>>,
        tools: &[ToolDefinition],
        max_output_tokens: usize,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, TurnError> {
        let result = tokio::select! {
            biased;
            _ = self.cancellation_token.cancelled() => return Err(TurnError::Aborted),
            result = llm.generate_request(
                LlmRequest::new(send_messages, tools.to_vec())
                    .with_max_output_tokens(max_output_tokens)
            ) => result,
        };
        result.map_err(TurnError::Llm)
    }

    async fn dispatch_after_provider_response(
        &self,
        extension_runner: &dyn TurnHooks,
        request_id: ProviderRequestId,
        messages: Vec<Arc<LlmMessage>>,
        state: &mut TurnState,
    ) -> Result<(), TurnError> {
        let ctx = self.shared().provider_ctx(request_id, messages);
        match extension_runner
            .emit_provider(ProviderEvent::AfterResponse, ctx)
            .await?
        {
            ProviderResult::Block { reason } => {
                return Err(TurnError::ProviderBlocked { reason });
            },
            ProviderResult::ReplaceMessages { messages } => {
                if let Some(text) = extract_last_assistant_text(&messages) {
                    state.set_final_text(text);
                }
            },
            ProviderResult::AppendMessages { messages } => {
                let extra = extract_text_from_messages(&messages);
                if !extra.is_empty() {
                    state.append_final_text(&extra);
                }
            },
            ProviderResult::Allow => {},
        }
        extension_runner
            .emit_lifecycle(
                LifecycleEvent::AfterProviderResponse,
                self.shared().lifecycle_ctx(),
            )
            .await?;
        Ok(())
    }

    fn check_aborted(&self) -> Result<(), TurnError> {
        if self.cancellation_token.is_cancelled() {
            Err(TurnError::Aborted)
        } else {
            Ok(())
        }
    }

    /// 每个 agent step 开始前：把归属本 turn 的 accepted 输入经与 `Session::submit`
    /// 相同的 `UserMessageEnvelope` / `UserPromptSubmit` 钩子链后吸收为 durable `UserMessage`。
    ///
    /// 被 `UserMessageEnvelope` 拦截的插话会落盘为 `UserInputDiscarded`；返回值（实际吸收条数）
    /// 随 `LifecycleEvent::StepStart` 作为 `mid_turn_user_messages_synced` 派发。
    async fn sync_mid_turn_user_messages(
        &self,
        extension_runner: &dyn TurnHooks,
        publisher: &TurnEvents,
    ) -> Result<u32, TurnError> {
        let model = publisher.snapshot_model().await?;
        let absorbable: Vec<_> = absorbable_inputs_for_turn(&model, publisher.turn_id())
            .map(|input| (input.accepted_seq, input.input.clone()))
            .collect();
        let mut synced = 0u32;
        for (accepted_seq, input) in absorbable {
            let text = match crate::session_turn::apply_user_message_envelope(
                extension_runner,
                input.text,
                &input.attachments,
                self.shared().hook_call_context(),
            )
            .await
            {
                Ok(text) => text,
                Err(TurnError::InputBlocked { reason }) => {
                    publisher
                        .durable(DurableEventPayload::UserInputDiscarded {
                            accepted_seq,
                            reason,
                        })
                        .await?;
                    continue;
                },
                Err(error) => return Err(error),
            };
            publisher
                .durable(DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text,
                    attachments: input.attachments,
                    accepted_seq: Some(accepted_seq),
                })
                .await?;
            extension_runner
                .emit_lifecycle(
                    LifecycleEvent::UserPromptSubmit,
                    self.shared().lifecycle_ctx(),
                )
                .await?;
            synced += 1;
        }
        if synced > 0 {
            tracing::debug!(
                synced,
                "mid-turn user messages absorbed into transcript at step boundary"
            );
        }
        Ok(synced)
    }

    /// 是否存在归属本 turn、尚未吸收的 accepted 输入（complete step 据此再跑一个 step
    /// 完成吸收，而不是把输入留到 turn 结束后由队列启动）。
    async fn has_pending_mid_turn_user_messages(
        &self,
        publisher: &TurnEvents,
    ) -> Result<bool, TurnError> {
        let model = publisher.snapshot_model().await?;
        Ok(absorbable_inputs_for_turn(&model, publisher.turn_id())
            .next()
            .is_some())
    }

    async fn should_continue_after_stop(
        &self,
        extension_runner: &dyn TurnHooks,
        assistant_text: &str,
        finish_reason: &str,
        state: &mut TurnState,
    ) -> Result<bool, TurnError> {
        let call = self.shared().hook_call_context();
        let ctx = runtime_continue_after_stop_context(
            call,
            assistant_text,
            finish_reason,
            state.continue_after_stop_count(),
        )
        .map_payload(|payload| {
            payload.with_per_hook_continuations(state.continue_after_stop_by_hook())
        });
        let decision = extension_runner.emit_continue_after_stop(ctx).await?;
        if decision == ContinueAfterStopResult::ContinueOneStep {
            state.record_continue_after_stop();
            tracing::debug!("ContinueAfterStop: running one more agent step");
            return Ok(true);
        }
        Ok(false)
    }
}

fn extract_last_assistant_text(messages: &[LlmMessage]) -> Option<String> {
    messages
        .iter()
        .rev()
        .find(|m| m.role == LlmRole::Assistant)
        .map(|message| message.joined_text(""))
}

/// turn 各阶段耗时采样,供性能回归排查;`astrcode::perf` target,默认 debug 级不开启。
async fn timed_stage<T>(stage: &'static str, future: impl std::future::Future<Output = T>) -> T {
    let started = std::time::Instant::now();
    let output = future.await;
    tracing::debug!(
        target: "astrcode::perf",
        stage,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "turn stage timing"
    );
    output
}

fn extract_text_from_messages(messages: &[LlmMessage]) -> String {
    LlmContent::join_text(messages.iter().flat_map(|message| &message.content), "")
}

#[derive(Debug)]
pub struct TurnOutput {
    pub text: String,
    pub finish_reason: TurnCompletionReason,
}

/// 单个 agent step 的结果：`Continue` 进入下一 step，`Finished` 结束 turn。
enum StepOutcome {
    Continue,
    Finished(TurnOutput),
}

#[derive(Debug, Clone)]
pub struct TurnFinalization {
    pub reason: TurnEndReason,
    pub pending_error: Option<String>,
    pub terminal_persisted: bool,
}

impl TurnFinalization {
    /// 由 session 在 turn 终态持久化成功后调用；server 的 registry 依据该标志
    /// 决定是否保留所有权重试收尾。必须在写入 `SharedTurnFinalization` 之前调用。
    pub(crate) fn mark_persisted(&mut self) {
        self.terminal_persisted = true;
    }
}

pub struct RunTurnResult {
    pub output: Result<TurnOutput, TurnError>,
    pub finalization: TurnFinalization,
}

pub(crate) async fn run_turn(
    agent: &mut TurnLoop,
    user_text: &str,
    turn_id: &TurnId,
) -> RunTurnResult {
    let (output, emitted_error) = drive_agent(agent, user_text, turn_id).await;
    let reason = match &output {
        Ok(output) => TurnEndReason::Completed {
            finish_reason: output.finish_reason,
        },
        Err(TurnError::Aborted) => TurnEndReason::Cancelled {
            reason: "turn aborted".into(),
        },
        Err(error) => TurnEndReason::Failed {
            error: error.to_string(),
        },
    };
    // 三种组合都不需要 finalizer 补发 durable ErrorOccurred：
    // - 用户中止：finalize_aborted_turn 自行处理；
    // - emitted_error=true：durable error 已由 TurnEvents 发出，补发会重复；
    // - 成功且无错误：无事可补。
    let pending_error = match (&output, emitted_error) {
        (Err(TurnError::Aborted), _) | (_, true) | (Ok(_), false) => None,
        (Err(error), false) => Some(error.to_string()),
    };

    RunTurnResult {
        output,
        finalization: TurnFinalization {
            reason,
            pending_error,
            terminal_persisted: false,
        },
    }
}
