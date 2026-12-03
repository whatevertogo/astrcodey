//! Turn 内 auto 规划、reactive 补救与 compact 后 context 刷新。

use std::sync::Arc;

use astrcode_context::{
    ContextAssembler, ContextPrepareInput, ContextSnapshot,
    token_budget::{PROVIDER_COUNT_GATE_RATIO, compact_threshold_tokens},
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
    deferred_tools::append_deferred_tools_reminder, projection_context::context_snapshot,
    session::Session, turn_context::TurnError, turn_publish::TurnEvents, turn_stages::TurnState,
};

pub(crate) struct CompactionPlan {
    strategy: CompactStrategy,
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
    pub context_assembler: &'a Arc<dyn ContextAssembler>,
    pub hook_call: RuntimeHookCallContext,
    pub extension_runner: &'a dyn TurnHooks,
    pub breaker: &'a parking_lot::Mutex<CompactCircuitBreaker>,
}

pub(crate) async fn plan_auto_compaction(
    host: &CompactionHost<'_>,
    snapshot: &ContextSnapshot,
    tools: &[ToolDefinition],
    tools_tokens: usize,
) -> Option<CompactionPlan> {
    if !host.context_assembler.auto_compact_enabled() {
        return None;
    }
    let model_limits = host.llm.model_limits();
    // 本地锚点估算明显低于阈值时跳过 provider count_tokens:每 step 一次
    // HTTP 调用太贵,估算偏差由 reactive compaction 兜底。gate 判定用
    // snapshot 自估算,不物化请求 Vec。
    let threshold_tokens = compact_threshold_tokens(
        model_limits.max_input_tokens,
        host.context_assembler.settings().compact_threshold_percent,
    );
    let gate_floor = (threshold_tokens as f64 * PROVIDER_COUNT_GATE_RATIO) as usize;
    let estimated_input_tokens =
        snapshot.estimate_own_input_tokens(tools_tokens, model_limits.max_input_tokens);
    let provider_input_tokens = if estimated_input_tokens >= gate_floor {
        let request_messages = snapshot.request_messages(snapshot.messages.clone());
        try_provider_input_tokens(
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
    let threshold_met = host
        .context_assembler
        .should_auto_compact(&ContextPrepareInput {
            messages: &snapshot.messages,
            system_prompt: Some(&snapshot.system_prompt),
            model_limits,
            provider_input_tokens: Some(provider_input_tokens.unwrap_or(estimated_input_tokens)),
        });
    if !threshold_met {
        return None;
    }

    Some(CompactionPlan {
        strategy: CompactStrategy::Auto,
        pre_tokens_hint: provider_input_tokens,
    })
}

pub(crate) async fn prepare_provider_history(
    host: &CompactionHost<'_>,
    state: &TurnState,
    initial_snapshot: ContextSnapshot,
    plan: Option<CompactionPlan>,
    tools: &[ToolDefinition],
    publisher: &TurnEvents,
) -> Result<PreparedProviderHistory, TurnError> {
    let snapshot = match plan {
        Some(plan) => {
            let (snapshot, _) = run_compaction(
                host,
                initial_snapshot.messages.clone(),
                plan,
                tools,
                publisher,
            )
            .await?;
            snapshot
        },
        None => initial_snapshot,
    };

    let mut messages = snapshot.messages.clone();
    append_deferred_tools_reminder(
        &mut messages,
        state.all_tool_snapshots(),
        state.active_deferred_tools(),
    );
    // 仅做 provider 可见消息规范化；不再调用 prepare_messages(..., None) 触发会被丢弃的全量 token
    // 估算。
    let messages = provider_visible_shared_messages(messages);

    Ok(PreparedProviderHistory { snapshot, messages })
}

pub(crate) async fn run_reactive_compaction(
    host: &CompactionHost<'_>,
    state: &TurnState,
    publisher: &TurnEvents,
) -> Result<bool, TurnError> {
    let model = publisher.snapshot_model().await?;
    let snapshot = context_snapshot(&model);
    let tools = state.visible_tools();
    let (_, outcome) = run_compaction(
        host,
        snapshot.messages.clone(),
        CompactionPlan {
            strategy: CompactStrategy::ReactivePromptTooLong,
            pre_tokens_hint: None,
        },
        tools,
        publisher,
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
    tools: &[ToolDefinition],
    publisher: &TurnEvents,
) -> Result<(ContextSnapshot, CompactionOutcome), TurnError> {
    let CompactionPlan {
        strategy,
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
        context_assembler: Arc::clone(host.context_assembler),
        extension_runner: host.extension_runner,
        hook_call: host.hook_call.clone(),
        pre_hook_messages: probe_messages,
        tools,
        strategy,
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
            let model = publisher.snapshot_model().await?;
            context_snapshot(&model)
        },
    };
    Ok((snapshot, result))
}
