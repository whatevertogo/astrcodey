//! TurnLoop — 临时回合处理器与回合驱动。
//!
//! 负责处理一轮完整的对话：调用 LLM、执行工具调用、
//! 分发扩展钩子事件，并将事件流式传输给客户端。
//! Agent 是无状态的短暂对象，处理完一个回合后即被丢弃。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use astrcode_context::{
    token_budget::{PromptTokenSnapshot, compact_threshold_tokens, request_max_output_tokens},
    token_estimate,
};
use astrcode_core::{
    config::ModelSelection,
    event::{
        AssistantAttemptOutcome, DurableEventPayload, StepEndReason, TurnCompletionReason,
        TurnEndReason,
    },
    hooks::{
        ContinueAfterStopResult, LifecycleEvent, LlmErrorSummary, MessagesRewrite,
        ProviderRequestChain, ProviderRequestErrorEffect, ProviderRequestId,
        RuntimeLifecycleContext, narrow_provider_tools, runtime_continue_after_stop_context,
        runtime_lifecycle_for_step_start, runtime_provider_settlement_context,
    },
    llm::{
        ConfiguredModelInfo, LlmCachePolicy, LlmError, LlmEvent, LlmMessage, LlmProvider,
        LlmRequest, LlmTokenUsage, LlmTokenUsageSource, provider_visible_messages,
        provider_visible_shared_messages,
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
    deferred_tools::split_native_deferred_tools,
    llm_stream::{
        StreamFailure, StreamOutcome, StreamResponse, consume_llm_stream,
        non_empty_reasoning_content,
    },
    projection_context::context_snapshot_for_tools,
    session::Session,
    session_runtime_services::RuntimeGenerationView,
    steer::absorbable_inputs_for_turn,
    tool_exec::TurnToolContext,
    tool_pipeline::ToolCalls,
    turn_context::{SharedTurnContext, TurnError, emit_lifecycle_best_effort},
    turn_publish::{TurnEventIngress, TurnEvents},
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

/// 连续相同 `input_tokens` 达到该步数时告警(frozen provider 视图检测)。
const FROZEN_INPUT_TOKENS_STREAK_WARN: u32 = 3;
/// `provider_request_error` 钩子重试次数硬上限，防止异常扩展无限重试。
const MAX_PROVIDER_ERROR_HOOK_ATTEMPTS: u32 = 8;
/// 单次溢出事件连续 reactive compaction 上限：第 1 次保留近期步，第 2 次升级为全量摘要。
const MAX_CONSECUTIVE_REACTIVE_COMPACTIONS: u32 = 2;
/// 单个长程 turn 内允许的 reactive compaction
/// 总次数上限，避免单次用尽后长任务提前失败，同时防止死循环。
const MAX_REACTIVE_COMPACTIONS_PER_TURN: u32 = 8;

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

    fn compaction_host(&self) -> CompactionHost<'_> {
        CompactionHost {
            session: &self.session,
            llm: &self.llm,
            context_settings: &self.runtime_generation.effective().context,
            hook_call: self.shared().hook_call_context(),
            extension_runner: self.extension_hooks.as_ref(),
            breaker: self.session.runtime().compact_circuit_breaker(),
        }
    }

    async fn recover_context_overflow(&self, state: &mut TurnState) -> Result<bool, TurnError> {
        let consecutive = state.consecutive_reactive_compactions();
        if consecutive >= MAX_CONSECUTIVE_REACTIVE_COMPACTIONS
            || state.total_reactive_compactions() >= MAX_REACTIVE_COMPACTIONS_PER_TURN
        {
            return Ok(false);
        }

        let force_full_compact = consecutive > 0;
        state.record_reactive_compaction();
        let host = self.compaction_host();
        run_reactive_compaction(&host, state, force_full_compact).await
    }

    pub(crate) fn new_with_llm(
        session: Session,
        llm: Arc<dyn astrcode_core::llm::LlmProvider>,
        turn: TurnToolContext,
        tool_registry: Arc<crate::tool_registry::ToolRegistry>,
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
        let context_settings = &runtime_generation.effective().context;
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
        let event_ingress = TurnEventIngress::start(Arc::clone(publisher), self.tools.shared_mut());
        let mut step_count = 0u32;
        let result = self.process_prompt_inner(publisher, &mut step_count).await;
        let end_reason = turn_end_reason(&result);
        if matches!(result, Err(TurnError::Aborted)) {
            emit_lifecycle_best_effort(
                self.extension_hooks.as_ref(),
                LifecycleEvent::TurnAborted,
                self.shared().cleanup_lifecycle_ctx(),
            )
            .await;
        }
        let end_ctx = match &result {
            Ok(output) => self
                .shared()
                .cleanup_lifecycle_ctx_with_exchange(user_text.to_string(), output.text.clone()),
            Err(_) => self.shared().cleanup_lifecycle_ctx(),
        }
        .map_payload(|payload| payload.with_turn_end(end_reason, step_count));
        emit_lifecycle_best_effort(
            self.extension_hooks.as_ref(),
            LifecycleEvent::TurnEnd,
            end_ctx,
        )
        .await;
        let ingress_result = event_ingress.shutdown(self.tools.shared_mut()).await;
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
        step_count: &mut u32,
    ) -> Result<TurnOutput, TurnError> {
        let all_tools = self.tools.list_tool_snapshots();
        let lifecycle_ctx = self.shared().lifecycle_ctx();
        // TurnStart 与 UserPromptSubmit 均允许 Blocking，必须按序串行派发，确保 TurnStart
        // 先完成初始化。
        self.extension_hooks
            .emit_lifecycle(LifecycleEvent::TurnStart, lifecycle_ctx.clone())
            .await?;
        self.extension_hooks
            .emit_lifecycle(LifecycleEvent::UserPromptSubmit, lifecycle_ctx.clone())
            .await?;

        let mut state = {
            let initial_model = publisher.snapshot_model().await;
            let state = TurnState::new(
                all_tools,
                initial_model
                    .as_ref()
                    .ok()
                    .and_then(|model| model.execution.active_step.as_ref()),
                initial_model
                    .as_ref()
                    .ok()
                    .map(|model| model.model_context.activated_deferred_tools.as_slice())
                    .unwrap_or(&[]),
            );
            if let Err(error) = &initial_model {
                // 拿不到快照就丢失 active_step 恢复信息,必须可观测。
                tracing::warn!(
                    error = %error,
                    "failed to snapshot model at turn start; resuming without active step state"
                );
            }
            state
        };

        // Step
        loop {
            self.check_aborted()?;
            *step_count = step_count.saturating_add(1);
            match self
                .run_one_step(&mut state, &lifecycle_ctx, publisher)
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
                step_index,
                attempt,
                lifecycle_ctx,
                publisher,
                &mut step_started_hook_emitted,
            )
            .await;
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
        if step_started_hook_emitted {
            let step_end_ctx = self
                .shared()
                .cleanup_lifecycle_ctx()
                .map_payload(|payload| {
                    payload
                        .with_step(step_index, attempt)
                        .with_step_end_reason(reason.clone())
                });
            emit_lifecycle_best_effort(
                self.extension_hooks.as_ref(),
                LifecycleEvent::StepEnd,
                step_end_ctx,
            )
            .await;
        }
        state.tool_deduplicator.end_step();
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
        step_index: u32,
        attempt: u32,
        lifecycle_ctx: &RuntimeLifecycleContext,
        publisher: &Arc<TurnEvents>,
        step_started_hook_emitted: &mut bool,
    ) -> Result<StepOutcome, TurnError> {
        let mid_turn_synced = self.sync_mid_turn_user_messages(publisher).await?;
        let step_ctx = runtime_lifecycle_for_step_start(lifecycle_ctx.clone(), mid_turn_synced)
            .map_payload(|payload| payload.with_step(step_index, attempt));

        self.extension_hooks
            .emit_lifecycle(LifecycleEvent::StepStart, step_ctx)
            .await?;
        *step_started_hook_emitted = true;

        let visible_tools = state.visible_tools_shared();
        let mut prepared = match timed_stage(
            "prepare",
            self.prepare_stage(state, visible_tools, publisher),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(TurnError::Llm(LlmError::ContextWindowExceeded { .. })) => {
                return self.recover_or_fail(state).await;
            },
            Err(error) => return Err(error),
        };

        // Provider 流只产生临时预览。工具在完整 assistant 消息和 durable intent
        // 提交后执行，避免进程退出后无法判断副作用是否发生。
        let outcome =
            match timed_stage("llm", self.llm_stage(&mut prepared, publisher, state)).await {
                Ok(outcome) => outcome,
                Err(TurnError::Llm(LlmError::ContextWindowExceeded { .. })) => {
                    return self.recover_or_fail(state).await;
                },
                Err(error) => return Err(error),
            };

        if outcome.needs_context_recovery() {
            return self.recover_or_fail(state).await;
        }
        state.reset_consecutive_reactive_compactions();

        if outcome.response.tool_calls.is_empty() {
            timed_stage(
                "complete",
                self.complete_stage(publisher, state, outcome, prepared),
            )
            .await
        } else {
            timed_stage(
                "tool_calls",
                self.tool_calls_stage(publisher, state, outcome, prepared),
            )
            .await
        }
    }

    async fn complete_stage(
        &self,
        publisher: &TurnEvents,
        state: &mut TurnState,
        outcome: StreamOutcome,
        prepared: PreparedProviderRequest,
    ) -> Result<StepOutcome, TurnError> {
        let StreamOutcome {
            response,
            finish_reason,
        } = outcome;
        let response_usage = response.usage.clone();
        let StreamResponse {
            text,
            reasoning_content,
            thinking_blocks,
            ..
        } = response;
        let reasoning_content = non_empty_reasoning_content(reasoning_content);
        state
            .transcript
            .record_assistant_text(&text, reasoning_content, thinking_blocks);
        self.acknowledge_provider_request(
            publisher,
            &prepared.request_id,
            &prepared.model,
            &prepared.acknowledgements,
        )
        .await?;

        // 先派发 AfterProviderResponse，再决定是否 ContinueOneStep / 吸收 mid-turn steer / 结束；
        // StepEnd 由外层 run_one_step 在本函数返回后统一派发，与 tool_calls_stage 顺序一致。
        let hook_messages = state
            .transcript
            .provider_response_messages(prepared.messages);
        self.dispatch_after_provider_response(
            prepared.request_id,
            hook_messages,
            prepared.model,
            response_usage,
            Some(finish_reason),
        )
        .await?;

        if self
            .should_continue_after_stop(&text, finish_reason.as_str(), state)
            .await?
        {
            return Ok(StepOutcome::Continue);
        }

        if self.has_pending_mid_turn_user_messages(publisher).await? {
            tracing::debug!("pending mid-turn user messages; running one more agent step");
            return Ok(StepOutcome::Continue);
        }

        let text = state.transcript.take_output_text();
        Ok(StepOutcome::Finished(TurnOutput {
            text,
            finish_reason,
        }))
    }

    async fn tool_calls_stage(
        &self,
        publisher: &TurnEvents,
        state: &mut TurnState,
        outcome: StreamOutcome,
        prepared: PreparedProviderRequest,
    ) -> Result<StepOutcome, TurnError> {
        let finish_reason = outcome.finish_reason;
        let response_usage = outcome.response.usage.clone();
        let StreamResponse {
            text,
            reasoning_content,
            thinking_blocks,
            tool_calls,
            ..
        } = outcome.response;
        state.transcript.record_assistant_tool_calls(
            &text,
            non_empty_reasoning_content(reasoning_content),
            thinking_blocks,
            &tool_calls,
        );
        self.tools_stage(
            publisher,
            prepared,
            state,
            &tool_calls,
            response_usage,
            Some(finish_reason),
        )
        .await?;
        Ok(StepOutcome::Continue)
    }

    /// 上下文溢出恢复：reactive compaction 成功则继续 step，否则返回 `CompactExhausted`。
    async fn recover_or_fail(&self, state: &mut TurnState) -> Result<StepOutcome, TurnError> {
        if self.recover_context_overflow(state).await? {
            Ok(StepOutcome::Continue)
        } else {
            Err(TurnError::CompactExhausted)
        }
    }

    async fn prepare_stage(
        &mut self,
        state: &TurnState,
        visible_tools: Arc<[ToolDefinition]>,
        publisher: &TurnEvents,
    ) -> Result<PreparedProviderRequest, TurnError> {
        let host = self.compaction_host();
        let snapshot = {
            let model = publisher.snapshot_model().await?;
            context_snapshot_for_tools(&model, &visible_tools)
        };
        let tools_tokens = state.tools_token_estimate();
        let compaction_plan =
            plan_auto_compaction(&host, &snapshot, &visible_tools, tools_tokens).await;

        let deferred_catalog = state.deferred_catalog_shared();
        let PreparedProviderHistory {
            snapshot,
            mut messages,
        } = prepare_provider_history(
            &host,
            snapshot,
            compaction_plan,
            &visible_tools,
            &deferred_catalog,
        )
        .await?;

        let durable_prefix_len = messages.len();
        if let Some(reminder) = state.tool_deduplicator.check_reminder() {
            tracing::debug!("injecting tool deduplication system-reminder");
            messages.push(Arc::new(LlmMessage::user(reminder)));
        }
        let initial_cache_policy = cache_policy_for_prefix(durable_prefix_len, messages.len());
        let request_id = ProviderRequestId::new(uuid::Uuid::new_v4().to_string());
        let candidate_models = self.runtime_generation.candidate_models();
        let baseline_limits = self.llm.model_limits();
        let baseline_max_output_tokens = self.compute_max_output_tokens(
            self.llm.as_ref(),
            &messages,
            tools_tokens,
            Some(&snapshot),
        );
        let preparation = self
            .extension_hooks
            .prepare_provider_request(self.shared().provider_request_ctx(
                request_id.clone(),
                messages.clone(),
                Arc::clone(&visible_tools),
                candidate_models,
                baseline_max_output_tokens,
            ))
            .await?;
        let (chain, acknowledgements) = preparation.into_chain_parts();
        let mut prepared = PreparedProviderRequest {
            request_id,
            messages,
            cache_policy: initial_cache_policy,
            tools: visible_tools,
            deferred_catalog: state.deferred_catalog_shared(),
            tools_token_estimate: tools_tokens,
            llm: Arc::clone(&self.llm),
            model: self.shared().model_selection.clone(),
            max_output_tokens: baseline_max_output_tokens
                .unwrap_or(baseline_limits.max_output_tokens),
            max_output_tokens_override: None,
            acknowledgements,
        };
        let _ = self.apply_chain_to_prepared(
            &mut prepared,
            chain,
            Some(&snapshot),
            Some(baseline_max_output_tokens),
            ModelOverridePolicy::KeepCurrentOnUnresolved,
        )?;
        Ok(prepared)
    }

    async fn llm_stage(
        &self,
        prepared: &mut PreparedProviderRequest,
        publisher: &TurnEvents,
        state: &mut TurnState,
    ) -> Result<StreamOutcome, TurnError> {
        let mut response = StreamResponse::empty(new_message_id());
        let mut candidate_models: Option<Vec<ConfiguredModelInfo>> = None;
        let mut retry_counts: Option<Arc<Mutex<HashMap<String, u32>>>> = None;
        let mut attempt = 1u32;
        let result = loop {
            let model_context_window = prepared.llm.model_limits().max_input_tokens;
            let attempt_result = match self
                .start_provider_stream(
                    &prepared.llm,
                    prepared.messages.clone(),
                    &prepared.tools,
                    &prepared.deferred_catalog,
                    prepared.max_output_tokens,
                    prepared.cache_policy,
                )
                .await
            {
                Ok(rx) => {
                    consume_llm_stream(
                        rx,
                        publisher,
                        response,
                        &self.cancellation_token,
                        model_context_window,
                        Some((
                            self.extension_hooks.as_ref(),
                            self.shared(),
                            &prepared.model,
                        )),
                    )
                    .await
                },
                Err(error) => Err(Box::new(StreamFailure {
                    response,
                    error,
                    emitted_output: false,
                })),
            };
            let Err(mut failure) = attempt_result else {
                break attempt_result;
            };
            let retryable_pre_output = !failure.emitted_output
                && attempt <= MAX_PROVIDER_ERROR_HOOK_ATTEMPTS
                && matches!(
                    &failure.error,
                    TurnError::Llm(err)
                        if !matches!(
                            err,
                            LlmError::ContextWindowExceeded { .. } | LlmError::Interrupted
                        )
                );
            if !retryable_pre_output {
                break Err(failure);
            }
            let TurnError::Llm(ref llm_err) = failure.error else {
                unreachable!("guarded by retryable_pre_output above");
            };
            let models =
                candidate_models.get_or_insert_with(|| self.runtime_generation.candidate_models());
            let counts = retry_counts.get_or_insert_with(|| Arc::new(Mutex::new(HashMap::new())));
            match self
                .try_recover_provider_error(prepared, attempt, llm_err, models, counts)
                .await
            {
                Ok(true) => {
                    attempt = attempt.saturating_add(1);
                    response = StreamResponse::empty(new_message_id());
                },
                Ok(false) => break Err(failure),
                Err(error) => {
                    failure.error = error;
                    break Err(failure);
                },
            }
        };
        let model_context_window = prepared.llm.model_limits().max_input_tokens;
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
                            prepared.llm.as_ref(),
                            &prepared.model,
                            &prepared.messages,
                            &prepared.tools,
                            prepared.tools_token_estimate,
                        )
                        .await,
                        AssistantAttemptOutcome::Completed,
                    )
                };
                outcome
                    .response
                    .settle(publisher, attempt, model_context_window)
                    .await?;
                self.record_input_tokens(outcome.response.usage.as_ref(), state);
                Ok(outcome)
            },
            Err(failure) => {
                let StreamFailure {
                    mut response,
                    error,
                    ..
                } = *failure;
                self.record_input_tokens(response.usage.as_ref(), state);
                let outcome = match &error {
                    TurnError::Aborted => AssistantAttemptOutcome::Cancelled,
                    error => AssistantAttemptOutcome::Failed {
                        error: error.to_string(),
                    },
                };
                if let Err(settle_error) = response
                    .settle_take(publisher, outcome, model_context_window)
                    .await
                {
                    tracing::warn!(%settle_error, "could not settle failed model attempt");
                }
                if !matches!(
                    &error,
                    TurnError::Aborted | TurnError::Llm(LlmError::ContextWindowExceeded { .. })
                ) && let Err(persist_error) = publisher
                    .durable_error(
                        crate::payload::JSON_RPC_INTERNAL_ERROR,
                        error.to_string(),
                        false,
                    )
                    .await
                {
                    tracing::warn!(%persist_error, "could not persist provider error; keeping original failure");
                }
                Err(error)
            },
        }
    }

    /// 对零输出前的 provider 失败触发 `provider_request_error` 决策。
    ///
    /// 返回 `Ok(true)` 表示已就地更新 `prepared`（或直接重试）并应继续下一轮尝试；
    /// 返回 `Ok(false)` 表示维持原错误退出；返回 `Err(error)` 表示钩子自身失败或阻断。
    async fn try_recover_provider_error(
        &self,
        prepared: &mut PreparedProviderRequest,
        attempt: u32,
        llm_err: &LlmError,
        candidate_models: &[ConfiguredModelInfo],
        retry_counts: &Arc<Mutex<HashMap<String, u32>>>,
    ) -> Result<bool, TurnError> {
        let summary = LlmErrorSummary::from_llm_error(llm_err);
        let err_ctx = self
            .shared()
            .provider_request_error_ctx(
                prepared.request_id.clone(),
                attempt,
                summary,
                prepared.messages.clone(),
                prepared.tools.clone(),
                candidate_models.to_vec(),
                prepared.model.clone(),
            )
            .map_payload(|payload| payload.with_per_hook_retries(Arc::clone(retry_counts)));
        match self
            .extension_hooks
            .emit_provider_request_error(err_ctx)
            .await?
        {
            ProviderRequestErrorEffect::Fail => Ok(false),
            ProviderRequestErrorEffect::Retry => Ok(true),
            ProviderRequestErrorEffect::RetryWithEffect(effect) => {
                let mut retry_chain = ProviderRequestChain::default();
                retry_chain.fold_effect(effect);
                Ok(self.apply_chain_to_prepared(
                    prepared,
                    retry_chain,
                    None,
                    None,
                    ModelOverridePolicy::RejectUnresolved,
                )? == ApplyChainOutcome::Applied)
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
        publisher: &TurnEvents,
        request_id: &ProviderRequestId,
        effective_model: &ModelSelection,
        acknowledgements: &ProviderRequestAcknowledgements,
    ) -> Result<(), TurnError> {
        if acknowledgements.is_empty() {
            return Ok(());
        }
        publisher.sync_durable_events().await?;
        let context = runtime_provider_settlement_context(
            self.shared()
                .hook_call_context()
                .with_model(effective_model.clone()),
            request_id.clone(),
        );
        if let Err(error) = self
            .extension_hooks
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
        llm: &dyn LlmProvider,
        model: &ModelSelection,
        request_messages: &[Arc<LlmMessage>],
        tools: &Arc<[ToolDefinition]>,
        tools_token_estimate: usize,
    ) -> StreamOutcome {
        if outcome.response.usage.is_none() {
            outcome.response.usage = self
                .fallback_token_usage(llm, model, request_messages, tools, tools_token_estimate)
                .await;
        }
        outcome
    }

    async fn fallback_token_usage(
        &self,
        llm: &dyn LlmProvider,
        model: &ModelSelection,
        request_messages: &[Arc<LlmMessage>],
        tools: &Arc<[ToolDefinition]>,
        tools_token_estimate: usize,
    ) -> Option<LlmTokenUsage> {
        let (input_tokens, source) = match llm
            .count_input_tokens(request_messages.to_vec(), Arc::clone(tools))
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
                let local_tokens = token_estimate::estimate_request_tokens(request_messages)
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
        publisher: &TurnEvents,
        prepared: PreparedProviderRequest,
        state: &mut TurnState,
        tool_calls: &[crate::tool_types::StreamedToolCall],
        response_usage: Option<LlmTokenUsage>,
        response_finish_reason: Option<TurnCompletionReason>,
    ) -> Result<(), TurnError> {
        let PreparedProviderRequest {
            request_id,
            messages,
            model,
            acknowledgements,
            ..
        } = prepared;
        let hook_messages = state.transcript.provider_response_messages(messages);
        self.dispatch_after_provider_response(
            request_id.clone(),
            hook_messages,
            model.clone(),
            response_usage,
            response_finish_reason,
        )
        .await?;

        let visible_tools = state.visible_tools_shared();

        let plan = self
            .tools
            .prepare_tool_batch(tool_calls, &visible_tools, state, response_finish_reason)
            .await?;
        self.tools.declare_tool_batch(&plan, publisher).await?;
        self.acknowledge_provider_request(publisher, &request_id, &model, &acknowledgements)
            .await?;

        self.tools
            .execute_and_commit(plan, visible_tools, state, publisher)
            .await?;
        Ok(())
    }

    fn compute_max_output_tokens(
        &self,
        llm: &dyn LlmProvider,
        messages: &[Arc<LlmMessage>],
        tools_token_estimate: usize,
        snapshot: Option<&astrcode_context::ContextSnapshot>,
    ) -> Option<usize> {
        let model_limits = llm.model_limits();
        let model_context_window = model_limits.max_input_tokens;
        let context_tokens = match snapshot {
            Some(snapshot) => {
                snapshot.estimate_input_tokens(messages, tools_token_estimate, model_context_window)
            },
            None => token_estimate::estimate_request_tokens(messages)
                .saturating_add(tools_token_estimate),
        };
        let token_snapshot = PromptTokenSnapshot {
            context_tokens,
            threshold_tokens: compact_threshold_tokens(
                model_context_window,
                self.runtime_generation
                    .effective()
                    .context
                    .compact_threshold_percent,
            ),
            max_input_tokens: model_context_window,
            max_output_tokens: model_limits.max_output_tokens,
        };
        request_max_output_tokens(token_snapshot, llm.minimum_output_tokens())
    }

    /// 将折叠后的 [`ProviderRequestChain`] 物化到请求级 [`PreparedProviderRequest`]
    /// （消息改写、模型切换、工具单调收窄、输出预算钳制），不改写 durable 历史。
    fn apply_chain_to_prepared(
        &self,
        prepared: &mut PreparedProviderRequest,
        chain: ProviderRequestChain,
        snapshot: Option<&astrcode_context::ContextSnapshot>,
        baseline_max_output_tokens: Option<Option<usize>>,
        model_policy: ModelOverridePolicy,
    ) -> Result<ApplyChainOutcome, TurnError> {
        if let Some(reason) = chain.block_reason {
            return Err(TurnError::ProviderBlocked { reason });
        }

        let mut needs_budget_recompute = baseline_max_output_tokens.is_none();

        if let Some(rewrite) = chain.messages_rewrite {
            needs_budget_recompute = true;
            match rewrite {
                MessagesRewrite::Replace(messages) => {
                    tracing::debug!(
                        message_count = messages.len(),
                        "BeforeProviderRequest ReplaceMessages applies only to this LLM request \
                         (not durable)"
                    );
                    prepared.messages = provider_visible_messages(messages)
                        .into_iter()
                        .map(Arc::new)
                        .collect();
                    prepared.cache_policy = LlmCachePolicy::FullConversation;
                },
                MessagesRewrite::Append(messages) => {
                    tracing::debug!(
                        message_count = messages.len(),
                        "BeforeProviderRequest AppendMessages applies only to this LLM request \
                         (not durable)"
                    );
                    let durable_prefix_len = match prepared.cache_policy {
                        LlmCachePolicy::ConversationPrefix { durable_prefix_len } => {
                            durable_prefix_len
                        },
                        LlmCachePolicy::FullConversation => prepared.messages.len(),
                    };
                    let mut combined = std::mem::take(&mut prepared.messages);
                    combined.extend(messages.into_iter().map(Arc::new));
                    prepared.messages = provider_visible_shared_messages(combined);
                    prepared.cache_policy =
                        cache_policy_for_prefix(durable_prefix_len, prepared.messages.len());
                },
            }
        }

        if let Some((profile_name, model_id)) = chain.model_override {
            match self
                .runtime_generation
                .resolve_model_or_preference(&profile_name, &model_id)
            {
                Ok((llm, selection)) => {
                    prepared.llm = llm;
                    prepared.model = selection;
                    needs_budget_recompute = true;
                },
                Err(error) => {
                    tracing::warn!(
                        profile_name = %profile_name,
                        model_id = %model_id,
                        %error,
                        "Provider request OverrideModel target not resolved"
                    );
                    if model_policy == ModelOverridePolicy::RejectUnresolved {
                        return Ok(ApplyChainOutcome::UnresolvedModelOverride);
                    }
                },
            }
        }

        if let Some(requested_tools) = chain.tools_override {
            needs_budget_recompute = true;
            let (narrowed, rejected) = narrow_provider_tools(&prepared.tools, &requested_tools);
            for tool_name in rejected {
                tracing::warn!(
                    tool_name = %tool_name,
                    "ReplaceTools attempted to include a tool outside current allowed tools; \
                     ignoring"
                );
            }
            let (narrowed_deferred, _) =
                narrow_provider_tools(&prepared.deferred_catalog, &requested_tools);
            prepared.tools = narrowed.into();
            prepared.deferred_catalog = narrowed_deferred.into();
            prepared.tools_token_estimate =
                token_estimate::estimate_tool_definition_tokens(&prepared.tools);
        }

        if let Some(override_max) = chain.max_output_tokens_override {
            prepared.max_output_tokens_override = Some(override_max);
        }

        let computed_max = if needs_budget_recompute {
            self.compute_max_output_tokens(
                prepared.llm.as_ref(),
                &prepared.messages,
                prepared.tools_token_estimate,
                snapshot,
            )
        } else {
            baseline_max_output_tokens.flatten()
        }
        .ok_or_else(|| {
            TurnError::Llm(LlmError::ContextWindowExceeded {
                message: "local context budget leaves no output capacity".into(),
            })
        })?;
        prepared.max_output_tokens = match prepared.max_output_tokens_override {
            Some(override_max) => override_max.clamp(1, computed_max),
            None => computed_max,
        };
        Ok(ApplyChainOutcome::Applied)
    }

    async fn start_provider_stream(
        &self,
        llm: &Arc<dyn LlmProvider>,
        send_messages: Vec<Arc<LlmMessage>>,
        tools: &Arc<[ToolDefinition]>,
        deferred_catalog: &Arc<[ToolDefinition]>,
        max_output_tokens: usize,
        cache_policy: LlmCachePolicy,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, TurnError> {
        let send_messages = self
            .session
            .hydrate_messages_for_provider(send_messages)
            .await?;
        let (eager_tools, deferred_tools) = if llm.supports_native_deferred_tools() {
            split_native_deferred_tools(tools, deferred_catalog, &send_messages)
        } else {
            (Arc::clone(tools), Arc::from([]))
        };
        let result = tokio::select! {
            biased;
            _ = self.cancellation_token.cancelled() => return Err(TurnError::Aborted),
            result = llm.generate_request(
                LlmRequest::new(send_messages, eager_tools)
                    .with_deferred_tools(deferred_tools)
                    .with_max_output_tokens(max_output_tokens)
                    .with_cache_policy(cache_policy)
            ) => result,
        };
        result.map_err(TurnError::Llm)
    }

    async fn dispatch_after_provider_response(
        &self,
        request_id: ProviderRequestId,
        messages: Vec<Arc<LlmMessage>>,
        effective_model: ModelSelection,
        response_usage: Option<LlmTokenUsage>,
        response_finish_reason: Option<TurnCompletionReason>,
    ) -> Result<(), TurnError> {
        let ctx = self
            .shared()
            .provider_ctx_for_model(request_id, messages, effective_model)
            .map_payload(|payload| {
                payload.with_response_meta(response_usage, response_finish_reason)
            });
        // AfterProviderResponse 固定为 HookMode::Advisory，仅观测不改写。
        self.extension_hooks
            .notify_after_provider_response(ctx)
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
    async fn sync_mid_turn_user_messages(&self, publisher: &TurnEvents) -> Result<u32, TurnError> {
        let absorbable: Vec<_> = {
            let model = publisher.snapshot_model().await?;
            absorbable_inputs_for_turn(&model, publisher.turn_id())
                .map(|input| (input.accepted_seq, input.input.clone()))
                .collect()
        };
        let mut synced = 0u32;
        for (accepted_seq, input) in absorbable {
            let text = match crate::session_turn::apply_user_message_envelope(
                self.extension_hooks.as_ref(),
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
            let attachments =
                crate::session_blobs::externalize_attachments(&self.session, input.attachments)
                    .await?;
            publisher
                .durable(DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text,
                    attachments,
                    accepted_seq: Some(accepted_seq),
                })
                .await?;
            self.extension_hooks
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
        let decision = self.extension_hooks.emit_continue_after_stop(ctx).await?;
        if decision == ContinueAfterStopResult::ContinueOneStep {
            state.record_continue_after_stop();
            tracing::debug!("ContinueAfterStop: running one more agent step");
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelOverridePolicy {
    KeepCurrentOnUnresolved,
    RejectUnresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyChainOutcome {
    Applied,
    UnresolvedModelOverride,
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

pub(crate) fn turn_end_reason(result: &Result<TurnOutput, TurnError>) -> TurnEndReason {
    match result {
        Ok(output) => TurnEndReason::Completed {
            finish_reason: output.finish_reason,
        },
        Err(TurnError::Aborted) => TurnEndReason::Cancelled {
            reason: "turn aborted".into(),
        },
        Err(error) => TurnEndReason::Failed {
            error: error.to_string(),
        },
    }
}

pub(crate) async fn run_turn(
    agent: &mut TurnLoop,
    user_text: &str,
    turn_id: &TurnId,
) -> RunTurnResult {
    let (output, emitted_error) = drive_agent(agent, user_text, turn_id).await;
    let reason = turn_end_reason(&output);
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

fn cache_policy_for_prefix(durable_prefix_len: usize, total_len: usize) -> LlmCachePolicy {
    let clamped = durable_prefix_len.min(total_len);
    if total_len > clamped {
        LlmCachePolicy::ConversationPrefix {
            durable_prefix_len: clamped,
        }
    } else {
        LlmCachePolicy::FullConversation
    }
}
