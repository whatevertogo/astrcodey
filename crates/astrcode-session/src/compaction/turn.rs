//! Turn 内 auto 规划、reactive 补救与 compact 后 context 刷新。

use std::sync::Arc;

use astrcode_context::{
    ContextPrepareInput, ContextSettings, ContextSnapshot,
    compaction::{
        MICRO_COMPACT_MIN_SAVINGS_CHARS, MICRO_COMPACT_TRIGGER_RATIO, ToolResultPrunePolicy,
        can_compact_messages, micro_compact_cutoff, prune_tool_results_before,
    },
    should_auto_compact,
    token_budget::{PROVIDER_COUNT_GATE_RATIO, compact_threshold_tokens},
    token_estimate,
};
use astrcode_core::{
    compaction::CompactStrategy,
    hooks::RuntimeHookCallContext,
    llm::{LlmMessage, LlmProvider, provider_visible_shared_messages},
    runtime_ports::TurnHooks,
    tool::ToolDefinition,
};

use super::{
    circuit_breaker::{CompactAttemptPermit, CompactCircuitBreaker},
    pipeline::{CompactionPipeline, CompactionPipelineOutcome, try_provider_input_tokens},
};
use crate::{
    projection_context::context_snapshot, session::Session, turn_context::TurnError,
    turn_stages::TurnState,
};

pub(crate) enum AutoCompactionDecision {
    Compact(CompactionPlan),
    /// 未触发自动压缩；若规划阶段已计算过 sticky micro-compact 剪枝结果，直接透传给
    /// `prepare_provider_history` 复用，避免同一 step 重复扫描剪枝。
    Skip {
        effective_messages: Option<Vec<Arc<LlmMessage>>>,
    },
}

pub(crate) struct CompactionPlan {
    strategy: CompactStrategy,
    keep_recent_turns_override: Option<usize>,
    pre_tokens_hint: Option<usize>,
}

#[derive(PartialEq, Eq)]
enum CompactionOutcome {
    Committed,
    NotCommitted { reason: String },
}

pub(crate) struct PreparedProviderHistory {
    pub snapshot: ContextSnapshot,
    pub messages: Vec<Arc<LlmMessage>>,
}

pub(crate) struct CompactionHost<'a> {
    pub session: &'a Session,
    pub llm: &'a Arc<dyn LlmProvider>,
    pub context_settings: &'a ContextSettings,
    pub hook_call: RuntimeHookCallContext,
    pub extension_runner: &'a dyn TurnHooks,
    pub breaker: &'a parking_lot::Mutex<CompactCircuitBreaker>,
}

pub(crate) async fn plan_auto_compaction(
    host: &CompactionHost<'_>,
    snapshot: &ContextSnapshot,
    tools: &Arc<[ToolDefinition]>,
    tools_tokens: usize,
) -> AutoCompactionDecision {
    if !host.context_settings.auto_compact_enabled {
        return AutoCompactionDecision::Skip {
            effective_messages: None,
        };
    }
    if !can_compact_messages(
        &snapshot.messages,
        host.context_settings.compact_keep_recent_turns,
    ) {
        return AutoCompactionDecision::Skip {
            effective_messages: None,
        };
    }
    let model_limits = host.llm.model_limits();
    let threshold_tokens = compact_threshold_tokens(
        model_limits.max_input_tokens,
        host.context_settings.compact_threshold_percent,
    );

    // Layer 1 (zero-LLM micro-compact): apply any sticky watermark and, once context reaches
    // the micro-compact trigger ratio, opportunistically advance the watermark to prune stale
    // oversized tool results before invoking provider token counting or full LLM compaction.
    let policy = ToolResultPrunePolicy::default();
    let active_watermark = host.session.runtime().micro_compact_watermark();
    let (mut effective_messages, baseline_saved) = match active_watermark {
        Some(watermark) => {
            let report = prune_tool_results_before(&snapshot.messages, watermark, &policy);
            (report.messages, report.chars_saved)
        },
        None => (snapshot.messages.clone(), 0),
    };
    let mut estimated_input_tokens = estimate_effective_input_tokens(
        snapshot,
        &effective_messages,
        active_watermark.is_some(),
        tools_tokens,
        model_limits.max_input_tokens,
    );
    let micro_trigger = (threshold_tokens as f64 * MICRO_COMPACT_TRIGGER_RATIO) as usize;
    if estimated_input_tokens >= micro_trigger
        && let Some(cutoff) = micro_compact_cutoff(
            &snapshot.messages,
            host.context_settings.compact_keep_recent_turns,
        )
        && active_watermark.is_none_or(|existing| cutoff > existing)
    {
        let candidate = prune_tool_results_before(&snapshot.messages, cutoff, &policy);
        let incremental_saved = candidate.chars_saved.saturating_sub(baseline_saved);
        if incremental_saved >= policy.min_savings_chars {
            host.session
                .runtime()
                .advance_micro_compact_watermark(cutoff);
            tracing::info!(
                cutoff,
                pruned_count = candidate.pruned_count,
                chars_saved = candidate.chars_saved,
                incremental_saved,
                "micro-compact advanced sticky watermark to prune stale tool results"
            );
            effective_messages = candidate.messages;
            estimated_input_tokens = estimate_effective_input_tokens(
                snapshot,
                &effective_messages,
                true,
                tools_tokens,
                model_limits.max_input_tokens,
            );
        }
    }

    // 本地锚点估算明显低于阈值时跳过 provider count_tokens:每 step 一次
    // HTTP 调用太贵,估算偏差由 reactive compaction 兜底。
    let gate_floor = (threshold_tokens as f64 * PROVIDER_COUNT_GATE_RATIO) as usize;
    let provider_input_tokens = if estimated_input_tokens >= gate_floor {
        let request_messages = snapshot.request_messages(effective_messages.clone());
        try_provider_input_tokens(
            host.session,
            host.hook_call.model(),
            host.llm,
            request_messages,
            tools,
            "compact_gate",
            host.hook_call.cancellation(),
        )
        .await
    } else {
        None
    };
    let threshold_met = should_auto_compact(
        host.context_settings,
        &ContextPrepareInput {
            messages: &effective_messages,
            system_prompt: Some(&snapshot.system_prompt),
            model_limits,
            provider_input_tokens: Some(provider_input_tokens.unwrap_or(estimated_input_tokens)),
        },
    );
    if !threshold_met {
        return AutoCompactionDecision::Skip {
            effective_messages: Some(effective_messages),
        };
    }

    AutoCompactionDecision::Compact(CompactionPlan {
        strategy: CompactStrategy::Auto,
        keep_recent_turns_override: None,
        pre_tokens_hint: provider_input_tokens,
    })
}

fn estimate_effective_input_tokens(
    snapshot: &ContextSnapshot,
    effective_messages: &[Arc<LlmMessage>],
    pruned: bool,
    tools_tokens: usize,
    max_input_tokens: usize,
) -> usize {
    if !pruned {
        return snapshot.estimate_own_input_tokens(tools_tokens, max_input_tokens);
    }
    let request_messages = snapshot.request_messages(effective_messages.to_vec());
    token_estimate::estimate_request_tokens(&request_messages).saturating_add(tools_tokens)
}

pub(crate) async fn prepare_provider_history(
    host: &CompactionHost<'_>,
    initial_snapshot: ContextSnapshot,
    decision: AutoCompactionDecision,
    tools: &Arc<[ToolDefinition]>,
    deferred_catalog: &Arc<[ToolDefinition]>,
) -> Result<PreparedProviderHistory, TurnError> {
    let (snapshot, precomputed_messages) = match decision {
        AutoCompactionDecision::Compact(plan) => {
            let (snapshot, _) = run_compaction(
                host,
                initial_snapshot.messages.clone(),
                plan,
                tools,
                deferred_catalog,
            )
            .await?;
            (snapshot, None)
        },
        AutoCompactionDecision::Skip { effective_messages } => {
            (initial_snapshot, effective_messages)
        },
    };

    // 仅做 provider 可见消息规范化；若规划阶段已应用 sticky micro-compact watermark 则直接复用，
    // 避免同一 step 重复扫描剪枝。
    let effective_messages = match precomputed_messages {
        Some(messages) => messages,
        None => match host.session.runtime().micro_compact_watermark() {
            Some(watermark) => {
                prune_tool_results_before(
                    &snapshot.messages,
                    watermark,
                    &ToolResultPrunePolicy::default(),
                )
                .messages
            },
            None => snapshot.messages.clone(),
        },
    };
    let messages = provider_visible_shared_messages(effective_messages);

    Ok(PreparedProviderHistory { snapshot, messages })
}

pub(crate) async fn run_reactive_compaction(
    host: &CompactionHost<'_>,
    state: &TurnState,
    force_full_compact: bool,
) -> Result<bool, TurnError> {
    let model = host.session.read_model().await?;
    let snapshot = context_snapshot(&model);
    let configured_keep = host.context_settings.compact_keep_recent_turns;

    // 首次溢出且非强制全量压缩时，先尝试零 LLM 成本的激进 micro-compact（覆盖全部已完成工具结果），
    // 只有释放空间足够显著时直接短路重试，否则立即进入完整摘要压缩。
    if !force_full_compact {
        let policy = ToolResultPrunePolicy::default();
        let active_watermark = host.session.runtime().micro_compact_watermark();
        let baseline_saved = active_watermark
            .map(|existing| {
                prune_tool_results_before(&snapshot.messages, existing, &policy).chars_saved
            })
            .unwrap_or(0);
        let candidate_cutoff = snapshot.messages.len();
        if active_watermark.is_none_or(|existing| candidate_cutoff > existing) {
            let report = prune_tool_results_before(&snapshot.messages, candidate_cutoff, &policy);
            let incremental_saved = report.chars_saved.saturating_sub(baseline_saved);
            if incremental_saved >= MICRO_COMPACT_MIN_SAVINGS_CHARS {
                host.session
                    .runtime()
                    .advance_micro_compact_watermark(candidate_cutoff);
                tracing::info!(
                    cutoff = candidate_cutoff,
                    pruned_count = report.pruned_count,
                    incremental_saved,
                    "reactive overflow recovered via zero-LLM micro-compact"
                );
                return Ok(true);
            }
        }
    }
    let keep_recent_turns_override = if force_full_compact {
        Some(0)
    } else if !can_compact_messages(&snapshot.messages, configured_keep)
        && can_compact_messages(&snapshot.messages, Some(0))
    {
        // 单步大工具结果直接打满窗口时，保留区切分没有可压缩前缀，自动升级为全量摘要压缩。
        Some(0)
    } else {
        None
    };
    let effective_keep = keep_recent_turns_override.or(configured_keep);
    if !can_compact_messages(&snapshot.messages, effective_keep) {
        tracing::warn!("reactive compaction has no compactable prefix; prompt remains too long");
        return Ok(false);
    }

    let tools = state.visible_tools_shared();
    let deferred_catalog = state.deferred_catalog_shared();
    let (_, outcome) = run_compaction(
        host,
        snapshot.messages.clone(),
        CompactionPlan {
            strategy: CompactStrategy::ReactivePromptTooLong,
            keep_recent_turns_override,
            pre_tokens_hint: None,
        },
        &tools,
        &deferred_catalog,
    )
    .await?;
    if let CompactionOutcome::NotCommitted { reason } = &outcome {
        tracing::warn!(%reason, "reactive compaction did not commit; prompt remains too long");
    }
    Ok(outcome == CompactionOutcome::Committed)
}

async fn run_compaction(
    host: &CompactionHost<'_>,
    probe_messages: Vec<Arc<LlmMessage>>,
    plan: CompactionPlan,
    tools: &Arc<[ToolDefinition]>,
    deferred_catalog: &Arc<[ToolDefinition]>,
) -> Result<(ContextSnapshot, CompactionOutcome), TurnError> {
    let CompactionPlan {
        strategy,
        keep_recent_turns_override,
        pre_tokens_hint,
    } = plan;
    let breaker_attempt = if matches!(strategy, CompactStrategy::Auto) {
        CompactAttemptPermit::acquire(host.breaker)
    } else {
        None
    };
    let use_llm = !matches!(strategy, CompactStrategy::Auto) || breaker_attempt.is_some();
    let outcome = CompactionPipeline {
        session: host.session,
        llm: Arc::clone(host.llm),
        context_settings: host.context_settings,
        extension_runner: host.extension_runner,
        hook_call: host.hook_call.clone(),
        pre_hook_messages: probe_messages,
        tools: Arc::clone(tools),
        deferred_catalog: Arc::clone(deferred_catalog),
        strategy,
        keep_recent_turns_override,
        use_llm,
        pre_tokens_hint,
    }
    .run()
    .await;

    if let Some(attempt) = breaker_attempt {
        attempt.finish(outcome.llm_attempt());
    }
    if host.hook_call.cancellation().is_cancelled() {
        return Err(TurnError::Aborted);
    }
    let outcome = match outcome {
        CompactionPipelineOutcome::Failed { error, .. }
            if error.uncertain_through_seq().is_some() =>
        {
            return Err(error.into());
        },
        outcome => outcome,
    };
    let fallback_snapshot = match &outcome {
        CompactionPipelineOutcome::Failed {
            source_snapshot: Some(snapshot),
            ..
        } => Some(snapshot.as_ref().clone()),
        _ => None,
    };
    let result = match outcome {
        CompactionPipelineOutcome::Compacted { .. } => CompactionOutcome::Committed,
        CompactionPipelineOutcome::Skipped { message, .. } => {
            CompactionOutcome::NotCommitted { reason: message }
        },
        CompactionPipelineOutcome::Failed { error, .. } => CompactionOutcome::NotCommitted {
            reason: error.to_string(),
        },
    };
    let snapshot = match fallback_snapshot {
        Some(snapshot) => snapshot,
        None => {
            let model = host.session.read_model().await?;
            context_snapshot(&model)
        },
    };
    Ok((snapshot, result))
}
