//! Turn 内 auto 规划、reactive 补救与 compact 后 context 刷新。

use std::sync::Arc;

use astrcode_context::{
    ContextPrepareInput, ContextSettings, ContextSnapshot,
    compaction::{
        MICRO_COMPACT_TRIGGER_RATIO, ToolResultPrunePolicy, can_compact_messages,
        micro_compact_cutoff, prune_tool_results_before,
    },
    should_auto_compact,
    token_budget::{PROVIDER_COUNT_GATE_RATIO, compact_threshold_tokens},
};
use astrcode_core::{
    compaction::CompactStrategy,
    hooks::RuntimeHookCallContext,
    llm::{LlmMessage, LlmProvider},
    runtime_ports::TurnHooks,
    tool::ToolDefinition,
};

use super::{
    circuit_breaker::{CompactAttemptPermit, CompactCircuitBreaker},
    pipeline::{
        CompactionPipeline, CompactionPipelineOutcome, PreTokensHint, try_provider_input_tokens,
    },
};
use crate::{
    projection_context::context_snapshot, session::Session, turn_context::TurnError,
    turn_stages::TurnState,
};

pub(crate) enum AutoCompactionDecision {
    Compact(CompactionPlan),
    /// 提前跳过自动压缩，尚未检查 sticky micro-compact 水印。
    SkipUnchecked,
    /// 未触发自动压缩；规划阶段已检查过 sticky micro-compact，若有剪枝结果直接透传给
    /// `prepare_provider_history` 复用，避免同一 step 重复扫描剪枝。
    Skip {
        pruned_snapshot: Option<ContextSnapshot>,
    },
}

pub(crate) struct CompactionPlan {
    strategy: CompactStrategy,
    keep_recent_turns_override: Option<usize>,
    pre_tokens_hint: Option<PreTokensHint>,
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
        return AutoCompactionDecision::SkipUnchecked;
    }
    if !can_compact_messages(
        snapshot.messages(),
        host.context_settings.compact_keep_recent_turns,
    ) {
        return AutoCompactionDecision::SkipUnchecked;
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
    let mut effective_watermark = active_watermark;
    let (mut pruned_snapshot, baseline_saved) = match active_watermark {
        Some(watermark) => {
            let (pruned, _, saved) = snapshot.with_pruned_tool_results(watermark, &policy);
            (pruned, saved)
        },
        None => (None, 0),
    };
    let mut estimated_input_tokens = pruned_snapshot
        .as_ref()
        .unwrap_or(snapshot)
        .estimate_own_input_tokens(tools_tokens, model_limits.max_input_tokens);
    let micro_trigger = (threshold_tokens as f64 * MICRO_COMPACT_TRIGGER_RATIO) as usize;
    if estimated_input_tokens >= micro_trigger
        && let Some(cutoff) = micro_compact_cutoff(
            snapshot.messages(),
            host.context_settings.compact_keep_recent_turns,
        )
        && active_watermark.is_none_or(|existing| cutoff > existing)
    {
        let (candidate_snapshot, pruned_count, chars_saved) =
            snapshot.with_pruned_tool_results(cutoff, &policy);
        let incremental_saved = chars_saved.saturating_sub(baseline_saved);
        if incremental_saved >= policy.min_savings_chars {
            host.session
                .runtime()
                .advance_micro_compact_watermark(cutoff);
            effective_watermark = Some(cutoff);
            tracing::info!(
                cutoff,
                pruned_count,
                chars_saved,
                incremental_saved,
                "micro-compact advanced sticky watermark to prune stale tool results"
            );
            pruned_snapshot = candidate_snapshot;
            estimated_input_tokens = pruned_snapshot
                .as_ref()
                .unwrap_or(snapshot)
                .estimate_own_input_tokens(tools_tokens, model_limits.max_input_tokens);
        }
    }

    let effective_snapshot = pruned_snapshot.as_ref().unwrap_or(snapshot);
    // 本地锚点估算明显低于阈值时跳过 provider count_tokens:每 step 一次
    // HTTP 调用太贵,估算偏差由 reactive compaction 兜底。
    let gate_floor = (threshold_tokens as f64 * PROVIDER_COUNT_GATE_RATIO) as usize;
    let provider_input_tokens = if estimated_input_tokens >= gate_floor {
        let request_messages = effective_snapshot.own_request_messages();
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
            messages: effective_snapshot.messages(),
            system_prompt: Some(effective_snapshot.system_prompt()),
            model_limits,
            provider_input_tokens: Some(provider_input_tokens.unwrap_or(estimated_input_tokens)),
        },
    );
    if !threshold_met {
        return AutoCompactionDecision::Skip { pruned_snapshot };
    }

    AutoCompactionDecision::Compact(CompactionPlan {
        strategy: CompactStrategy::Auto,
        keep_recent_turns_override: None,
        pre_tokens_hint: provider_input_tokens.map(|tokens| PreTokensHint {
            source_seq: snapshot.source_seq,
            watermark: effective_watermark,
            tokens,
        }),
    })
}

pub(crate) async fn prepare_provider_history(
    host: &CompactionHost<'_>,
    initial_snapshot: ContextSnapshot,
    decision: AutoCompactionDecision,
    tools: &Arc<[ToolDefinition]>,
    deferred_catalog: &Arc<[ToolDefinition]>,
) -> Result<PreparedProviderHistory, TurnError> {
    let (mut snapshot, check_watermark) = match decision {
        AutoCompactionDecision::Compact(plan) => {
            let (snapshot, _) = run_compaction(
                host,
                initial_snapshot.into_messages(),
                plan,
                tools,
                deferred_catalog,
            )
            .await?;
            (snapshot, true)
        },
        AutoCompactionDecision::SkipUnchecked => (initial_snapshot, true),
        AutoCompactionDecision::Skip { pruned_snapshot } => {
            (pruned_snapshot.unwrap_or(initial_snapshot), false)
        },
    };

    // 若规划阶段已应用 sticky micro-compact watermark 则直接复用，避免同一 step 重复扫描剪枝。
    if check_watermark
        && let Some(watermark) = host.session.runtime().micro_compact_watermark()
        && let (Some(pruned), _, _) =
            snapshot.with_pruned_tool_results(watermark, &ToolResultPrunePolicy::default())
    {
        snapshot = pruned;
    }
    let messages = snapshot.own_request_messages();

    Ok(PreparedProviderHistory { snapshot, messages })
}

pub(crate) async fn run_reactive_compaction(
    host: &CompactionHost<'_>,
    state: &TurnState,
    force_full_compact: bool,
) -> Result<bool, TurnError> {
    let snapshot = {
        let model = host.session.read_model().await?;
        context_snapshot(&model)
    };
    let configured_keep = host.context_settings.compact_keep_recent_turns;

    // 首次溢出且非强制全量压缩时，先尝试零 LLM 成本的激进 micro-compact（覆盖全部已完成工具结果），
    // 只有释放空间足够显著时直接短路重试，否则立即进入完整摘要压缩。
    if !force_full_compact {
        let policy = ToolResultPrunePolicy::default();
        let active_watermark = host.session.runtime().micro_compact_watermark();
        let candidate_cutoff = snapshot.messages().len();
        if active_watermark.is_none_or(|existing| candidate_cutoff > existing) {
            // `prune_tool_results_before` 按消息下标独立计算，仅扫描尚未覆盖的尾部切片即可
            // 精确得到增量节省字符数，避免对 `[0..existing]` 重复剪枝与二次分配。
            let scan_start = active_watermark.unwrap_or(0).min(candidate_cutoff);
            let tail = &snapshot.messages()[scan_start..candidate_cutoff];
            let report = prune_tool_results_before(tail, tail.len(), &policy);
            let incremental_saved = report.chars_saved;
            if incremental_saved >= policy.min_savings_chars {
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
    } else if !can_compact_messages(snapshot.messages(), configured_keep)
        && can_compact_messages(snapshot.messages(), Some(0))
    {
        // 单步大工具结果直接打满窗口时，保留区切分没有可压缩前缀，自动升级为全量摘要压缩。
        Some(0)
    } else {
        None
    };
    let effective_keep = keep_recent_turns_override.or(configured_keep);
    if !can_compact_messages(snapshot.messages(), effective_keep) {
        tracing::warn!("reactive compaction has no compactable prefix; prompt remains too long");
        return Ok(false);
    }

    let tools = state.visible_tools_shared();
    let deferred_catalog = state.deferred_catalog_shared();
    let (_, outcome) = run_compaction(
        host,
        snapshot.into_messages(),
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
    let outcome = match outcome {
        CompactionPipelineOutcome::Failed { error, .. }
            if error.uncertain_through_seq().is_some() =>
        {
            return Err(error.into());
        },
        outcome => outcome,
    };
    if host.hook_call.cancellation().is_cancelled() {
        return Err(TurnError::Aborted);
    }
    let (result, fallback_snapshot) = match outcome {
        CompactionPipelineOutcome::Compacted { .. } => (CompactionOutcome::Committed, None),
        CompactionPipelineOutcome::Skipped { message } => {
            (CompactionOutcome::NotCommitted { reason: message }, None)
        },
        CompactionPipelineOutcome::Failed {
            error,
            source_snapshot,
            ..
        } => (
            CompactionOutcome::NotCommitted {
                reason: error.to_string(),
            },
            source_snapshot.map(|snapshot| *snapshot),
        ),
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
