//! Manual、auto 与 reactive compact 共用的同步状态机。

use std::sync::Arc;

use astrcode_context::{
    CompactResult, CompactSkipReason, CompactSummaryRenderOptions, ContextSettings,
    ContextSnapshot,
    compaction::{
        CompactLlmRequest, LlmCompactAttempt, append_compact_retained_context,
        compact_messages_deterministic, compact_messages_with_fallback, micro_compact_cutoff,
    },
};
use astrcode_core::{
    compaction::{CompactStrategy, CompactTrigger},
    config::ModelSelection,
    event::{CompactionDetails, DurableEventPayload, LiveEventPayload},
    hooks::{
        CompactContributions, HookInput, PostCompactPayload, PreCompactPayload, PreCompactResult,
        RuntimeHookCallContext,
    },
    llm::{self, LlmError, LlmMessage, LlmProvider, LlmRequest, TranscriptMessage},
    runtime_ports::RuntimePortError,
    tool::ToolDefinition,
};
use astrcode_storage::{CompactSnapshotInput, StorageError};
use tokio_util::sync::CancellationToken;

use crate::{
    SessionError, deferred_tools::split_native_deferred_tools,
    projection_context::context_snapshot, session::Session,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreTokensHint {
    pub source_seq: u64,
    pub watermark: Option<usize>,
    pub tokens: usize,
}

pub(crate) struct CompactionPipeline<'a> {
    pub session: &'a Session,
    pub llm: Arc<dyn LlmProvider>,
    pub context_settings: &'a ContextSettings,
    pub extension_runner: &'a dyn astrcode_core::runtime_ports::TurnHooks,
    pub hook_call: RuntimeHookCallContext,
    pub pre_hook_messages: Vec<Arc<LlmMessage>>,
    pub tools: Arc<[ToolDefinition]>,
    pub deferred_catalog: Arc<[ToolDefinition]>,
    pub strategy: CompactStrategy,
    /// 覆盖本次压缩保留的最近 turn 数（仅用于 reactive PTL 升级到全量压缩，不改变落盘策略）。
    pub keep_recent_turns_override: Option<usize>,
    pub use_llm: bool,
    /// `compact_gate` 阶段若已向 provider 请求过 pre-compact token 数，透传复用避免重复 HTTP
    /// 调用；仅在 `(source_seq, watermark)` 未变化时复用。
    pub pre_tokens_hint: Option<PreTokensHint>,
}

#[derive(Debug)]
pub(crate) enum CompactionPipelineOutcome {
    Compacted {
        messages_removed: usize,
        llm_attempt: LlmCompactAttempt,
    },
    Skipped {
        message: String,
    },
    Failed {
        error: SessionError,
        llm_attempt: LlmCompactAttempt,
        source_snapshot: Option<Box<ContextSnapshot>>,
    },
}

impl CompactionPipelineOutcome {
    pub(crate) const fn llm_attempt(&self) -> LlmCompactAttempt {
        match self {
            Self::Compacted { llm_attempt, .. } | Self::Failed { llm_attempt, .. } => *llm_attempt,
            Self::Skipped { .. } => LlmCompactAttempt::NotAttempted,
        }
    }
}

impl CompactionPipeline<'_> {
    /// 运行一次完整 compact，并恰好发出一个 started 与一个 terminal live event。
    pub(crate) async fn run(self) -> CompactionPipelineOutcome {
        let turn_id = self
            .hook_call
            .turn_id()
            .map(astrcode_core::types::TurnId::from);
        self.session
            .emit_live(turn_id.as_ref(), LiveEventPayload::CompactionStarted);

        let outcome = self.run_inner().await;
        let terminal = match &outcome {
            CompactionPipelineOutcome::Compacted {
                messages_removed, ..
            } => LiveEventPayload::CompactionEnded {
                outcome: astrcode_core::event::CompactionOutcome::Completed {
                    messages_removed: *messages_removed,
                },
            },
            CompactionPipelineOutcome::Skipped { message, .. } => {
                LiveEventPayload::CompactionEnded {
                    outcome: astrcode_core::event::CompactionOutcome::Skipped {
                        reason: message.clone(),
                    },
                }
            },
            CompactionPipelineOutcome::Failed { error, .. } => LiveEventPayload::CompactionEnded {
                outcome: astrcode_core::event::CompactionOutcome::Failed {
                    reason: error.to_string(),
                },
            },
        };
        self.session.emit_live(turn_id.as_ref(), terminal);
        outcome
    }

    async fn run_inner(&self) -> CompactionPipelineOutcome {
        let cancellation = self.hook_call.cancellation();
        if cancellation.is_cancelled() {
            return CompactionPipelineOutcome::Skipped {
                message: "compact cancelled before start".into(),
            };
        }

        let trigger = self.strategy.trigger();
        let contributions = if self.extension_runner.has_pre_compact_hooks() {
            match collect_compact_contributions(
                self.extension_runner,
                self.hook_call.clone(),
                trigger,
                // PreCompact hook 边界按值持有 `Vec<LlmMessage>`,仅在有注册钩子时深拷贝。
                self.pre_hook_messages
                    .iter()
                    .map(|message| (**message).clone())
                    .collect(),
                self.context_settings.post_compact_max_files,
            )
            .await
            {
                Ok(PreCompactOutcome::Ready(contributions)) => contributions,
                Ok(PreCompactOutcome::Blocked(reason)) => {
                    return CompactionPipelineOutcome::Skipped { message: reason };
                },
                Err(error) => {
                    return CompactionPipelineOutcome::Failed {
                        error: error.into(),
                        llm_attempt: LlmCompactAttempt::NotAttempted,
                        source_snapshot: None,
                    };
                },
            }
        } else {
            CompactContributions::default()
        };

        if cancellation.is_cancelled() {
            return CompactionPipelineOutcome::Skipped {
                message: "compact cancelled after PreCompact hook".into(),
            };
        }

        // PreCompact 可追加 durable facts；provider context 必须在 hook 返回后重新冻结。
        let (source_snapshot, snapshot_identity) = {
            let source_model = match self.session.read_model().await {
                Ok(model) => model,
                Err(error) => {
                    return CompactionPipelineOutcome::Failed {
                        error,
                        llm_attempt: LlmCompactAttempt::NotAttempted,
                        source_snapshot: None,
                    };
                },
            };
            let source_snapshot = context_snapshot(&source_model);
            let snapshot_identity =
                matches!(self.strategy, CompactStrategy::Manual { .. }).then(|| {
                    (
                        source_model.identity.model_id.clone(),
                        source_model.identity.working_dir.clone(),
                    )
                });
            (source_snapshot, snapshot_identity)
        };
        let keep_recent_turns = self
            .keep_recent_turns_override
            .or_else(|| self.strategy.keep_recent_turns())
            .or(self.context_settings.compact_keep_recent_turns);
        let Some(keep_start) = micro_compact_cutoff(source_snapshot.messages(), keep_recent_turns)
        else {
            let reason = if source_snapshot.messages().is_empty() {
                CompactSkipReason::Empty
            } else {
                CompactSkipReason::NothingToCompact
            };
            return CompactionPipelineOutcome::Skipped {
                message: format!("compact skipped: {reason:?}"),
            };
        };

        let transcript_path = if let Some((model_id, working_dir)) = snapshot_identity {
            match self
                .session
                .write_compact_snapshot(CompactSnapshotInput {
                    trigger: trigger.as_str().into(),
                    model_id,
                    working_dir,
                    system_prompt: Some(source_snapshot.system_prompt().combined_text()),
                    provider_messages: source_snapshot
                        .messages()
                        .iter()
                        .map(|message| (**message).clone())
                        .collect(),
                })
                .await
            {
                Ok(path) => path,
                Err(error) => {
                    return CompactionPipelineOutcome::Failed {
                        error,
                        llm_attempt: LlmCompactAttempt::NotAttempted,
                        source_snapshot: Some(Box::new(source_snapshot)),
                    };
                },
            }
        } else {
            None
        };

        let render_options = CompactSummaryRenderOptions {
            transcript_path,
            custom_instructions: contributions.instructions,
        };
        // 若 session 已有 sticky micro-compact watermark，只对 compact 前缀（不超过 `keep_start`）
        // 应用同一确定性剪枝：既最大化 provider KV cache 命中，又确保 `retained_messages` 保持
        // 未剪枝原文以准确估算 post_tokens。
        let active_watermark = self.session.runtime().micro_compact_watermark();
        let clamped_watermark = active_watermark
            .map(|watermark| watermark.min(keep_start))
            .filter(|&clamped| clamped > 0);
        let pruned_messages = clamped_watermark.map(|clamped| {
            astrcode_context::compaction::prune_tool_results_before(
                source_snapshot.messages(),
                clamped,
                &astrcode_context::compaction::ToolResultPrunePolicy::default(),
            )
            .messages
        });
        let source_messages: &[Arc<LlmMessage>] = pruned_messages
            .as_deref()
            .unwrap_or(source_snapshot.messages());
        let execution = if self.use_llm {
            let max_output_tokens = self.context_settings.compact_max_output_tokens;
            let cancel_for_llm = cancellation.clone();
            compact_messages_with_fallback(
                source_messages,
                source_snapshot.message_seqs(),
                Some(source_snapshot.system_prompt()),
                self.context_settings,
                &render_options,
                keep_recent_turns,
                |compact_request| {
                    request_compact_summary(
                        self.session.clone(),
                        Arc::clone(&self.llm),
                        compact_request,
                        Arc::clone(&self.tools),
                        Arc::clone(&self.deferred_catalog),
                        max_output_tokens,
                        cancel_for_llm.clone(),
                    )
                },
            )
            .await
        } else {
            compact_messages_deterministic(
                source_messages,
                source_snapshot.message_seqs(),
                Some(source_snapshot.system_prompt()),
                &render_options,
                keep_recent_turns,
            )
        };
        if cancellation.is_cancelled() {
            return CompactionPipelineOutcome::Skipped {
                message: "compact cancelled during summary generation".into(),
            };
        }
        let execution = match execution {
            Ok(execution) => execution,
            Err(reason) => {
                return CompactionPipelineOutcome::Skipped {
                    message: format!("compact skipped: {reason:?}"),
                };
            },
        };

        let mut compaction = execution.result;
        append_compact_retained_context(
            &mut compaction,
            contributions.retained_context,
            self.context_settings,
        );
        // 仅当 `(source_seq, watermark)` 与上游 `compact_gate` 测量基线完全一致时才复用
        // pre_tokens，避免 `PreCompact` 改动事件或水位变化后沿用过期计数。
        let reusable_pre_tokens = self
            .pre_tokens_hint
            .filter(|hint| {
                hint.source_seq == source_snapshot.source_seq && hint.watermark == active_watermark
            })
            .map(|hint| hint.tokens);
        let pre_compact_messages = if reusable_pre_tokens.is_some() {
            None
        } else {
            Some(match active_watermark.filter(|&w| w > 0) {
                Some(watermark) if clamped_watermark == Some(watermark) => match pruned_messages {
                    Some(pruned) => source_snapshot.request_messages(pruned),
                    None => source_snapshot.own_request_messages(),
                },
                Some(watermark) => {
                    let pruned = astrcode_context::compaction::prune_tool_results_before(
                        source_snapshot.messages(),
                        watermark,
                        &astrcode_context::compaction::ToolResultPrunePolicy::default(),
                    )
                    .messages;
                    source_snapshot.request_messages(pruned)
                },
                None => source_snapshot.own_request_messages(),
            })
        };
        self.update_compaction_token_counts(
            &source_snapshot,
            &mut compaction,
            reusable_pre_tokens,
            pre_compact_messages,
            cancellation,
        )
        .await;

        if cancellation.is_cancelled() {
            return CompactionPipelineOutcome::Skipped {
                message: "compact cancelled before persist".into(),
            };
        }

        if let Err(error) = self.persist_compaction(&compaction, &source_snapshot).await {
            tracing::warn!(error = %error, "compaction persist failed");
            return CompactionPipelineOutcome::Failed {
                error,
                llm_attempt: execution.llm_attempt,
                source_snapshot: Some(Box::new(source_snapshot)),
            };
        }
        self.session.runtime().clear_micro_compact_watermark();

        let post_compact_message_count =
            compaction.summary_messages.len() + compaction.retained_messages.len();
        if let Err(error) = dispatch_post_compact(
            self.extension_runner,
            self.hook_call.clone(),
            trigger,
            post_compact_message_count,
            &compaction,
        )
        .await
        {
            tracing::warn!(error = %error, "PostCompact extension dispatch failed");
        }

        CompactionPipelineOutcome::Compacted {
            messages_removed: compaction.messages_removed,
            llm_attempt: execution.llm_attempt,
        }
    }

    async fn persist_compaction(
        &self,
        compaction: &CompactResult,
        snapshot: &ContextSnapshot,
    ) -> Result<(), SessionError> {
        let replaced_through_seq = snapshot
            .replaced_through_seq(compaction.compacted_prefix_len)
            .ok_or_else(|| {
                StorageError::InvalidEvent(
                    "compacted prefix does not align to a valid durable seq boundary".into(),
                )
            })?;
        let payload = DurableEventPayload::ContextCompacted {
            replaced_through_seq,
            replacement: compaction
                .summary_messages
                .iter()
                .cloned()
                .map(TranscriptMessage::plain)
                .collect(),
            details: CompactionDetails {
                trigger: self.strategy.trigger().as_str().to_owned(),
                pre_tokens: compaction.pre_tokens,
                post_tokens: compaction.post_tokens,
                summary: compaction.summary.clone(),
                transcript_path: compaction.transcript_path.clone(),
                strategy: self.strategy,
            },
        };
        self.session.emit_durable_and_sync(None, payload).await?;
        Ok(())
    }

    async fn update_compaction_token_counts(
        &self,
        snapshot: &ContextSnapshot,
        compaction: &mut CompactResult,
        reusable_pre_tokens: Option<usize>,
        pre_compact_messages: Option<Vec<Arc<LlmMessage>>>,
        cancellation: &CancellationToken,
    ) {
        let model_selection = self.hook_call.model();
        let compacted_messages = compaction
            .summary_messages
            .iter()
            .chain(&compaction.retained_messages)
            .map(|message| Arc::new(message.clone()))
            .collect();
        let pre_fut = async {
            match reusable_pre_tokens {
                Some(tokens) => Some(tokens),
                None => {
                    let messages =
                        pre_compact_messages.unwrap_or_else(|| snapshot.own_request_messages());
                    try_provider_input_tokens(
                        self.session,
                        model_selection,
                        &self.llm,
                        messages,
                        &self.tools,
                        "compact_pre_tokens",
                        cancellation,
                    )
                    .await
                },
            }
        };
        let post_fut = try_provider_input_tokens(
            self.session,
            model_selection,
            &self.llm,
            snapshot.request_messages(compacted_messages),
            &self.tools,
            "compact_post_tokens",
            cancellation,
        );
        let (pre_tokens, post_tokens) = tokio::join!(pre_fut, post_fut);
        if let Some(tokens) = pre_tokens {
            compaction.pre_tokens = tokens;
        }
        if let Some(tokens) = post_tokens {
            compaction.post_tokens = tokens;
        }
    }
}

pub(crate) async fn try_provider_input_tokens(
    session: &Session,
    model_selection: &ModelSelection,
    llm: &Arc<dyn LlmProvider>,
    messages: Vec<Arc<LlmMessage>>,
    tools: &Arc<[ToolDefinition]>,
    stage: &'static str,
    cancellation: &CancellationToken,
) -> Option<usize> {
    if cancellation.is_cancelled() {
        return None;
    }
    let messages = match session.hydrate_messages_for_provider(messages).await {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!(
                provider = %model_selection.provider_kind,
                model = %model_selection.model,
                stage,
                error = %error,
                "failed to hydrate session blobs before count_tokens; falling back to local estimate"
            );
            return None;
        },
    };
    tracing::debug!(
        target: "astrcode::perf",
        stage,
        "provider count_tokens call"
    );
    let result = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return None,
        result = llm.count_input_tokens(messages, Arc::clone(tools)) => result,
    };
    match result {
        Ok(count) => match usize::try_from(count.input_tokens) {
            Ok(tokens) => Some(tokens),
            Err(_) => {
                tracing::warn!(
                    provider = %model_selection.provider_kind,
                    model = %model_selection.model,
                    stage,
                    input_tokens = count.input_tokens,
                    max_tokens = usize::MAX,
                    "provider input token count exceeds local usize range; clamping to usize::MAX"
                );
                Some(usize::MAX)
            },
        },
        Err(error) => {
            tracing::warn!(
                provider = %model_selection.provider_kind,
                model = %model_selection.model,
                stage,
                error = %error,
                "provider input token count unavailable; falling back to local estimate"
            );
            None
        },
    }
}

enum PreCompactOutcome {
    Ready(CompactContributions),
    Blocked(String),
}

async fn collect_compact_contributions(
    extension_runner: &dyn astrcode_core::runtime_ports::TurnHooks,
    call: RuntimeHookCallContext,
    trigger: CompactTrigger,
    source_messages: Vec<LlmMessage>,
    retained_file_limit: usize,
) -> Result<PreCompactOutcome, RuntimePortError> {
    let result = extension_runner
        .collect_pre_compact(HookInput::new(
            call,
            PreCompactPayload::new(trigger, source_messages, retained_file_limit),
        ))
        .await?;
    Ok(match result {
        PreCompactResult::Contributions(mut contributions) => {
            contributions.instructions = contributions
                .instructions
                .into_iter()
                .map(|instruction| instruction.trim().to_string())
                .filter(|instruction| !instruction.is_empty())
                .collect();
            PreCompactOutcome::Ready(contributions)
        },
        PreCompactResult::Block { reason } => PreCompactOutcome::Blocked(reason),
        PreCompactResult::Allow => PreCompactOutcome::Ready(CompactContributions::default()),
    })
}

async fn dispatch_post_compact(
    extension_runner: &dyn astrcode_core::runtime_ports::TurnHooks,
    call: RuntimeHookCallContext,
    trigger: CompactTrigger,
    message_count: usize,
    compaction: &CompactResult,
) -> Result<(), RuntimePortError> {
    extension_runner
        .notify_post_compact(HookInput::new(
            call,
            PostCompactPayload::new(
                trigger,
                message_count,
                compaction.pre_tokens,
                compaction.post_tokens,
                compaction.summary.clone(),
            ),
        ))
        .await
}

fn build_compact_llm_request(
    messages: Vec<Arc<LlmMessage>>,
    durable_prefix_len: Option<usize>,
    supports_native_deferred_tools: bool,
    tools: Arc<[ToolDefinition]>,
    deferred_catalog: Arc<[ToolDefinition]>,
    max_output_tokens: usize,
) -> LlmRequest {
    let (tools, deferred_tools, cache_policy) = match durable_prefix_len {
        Some(durable_prefix_len) => {
            let (eager, deferred) = if supports_native_deferred_tools {
                split_native_deferred_tools(&tools, &deferred_catalog, &messages)
            } else {
                (tools, Arc::from([]))
            };
            (
                eager,
                deferred,
                llm::LlmCachePolicy::ConversationPrefix { durable_prefix_len },
            )
        },
        // PTL 降级路径已改写/裁剪前缀，不复用主对话缓存；省去工具 schema 腾出窗口空间。
        None => (
            Arc::from([]),
            Arc::from([]),
            llm::LlmCachePolicy::FullConversation,
        ),
    };
    LlmRequest::new(messages, tools)
        .with_deferred_tools(deferred_tools)
        .with_max_output_tokens(max_output_tokens)
        .with_cache_policy(cache_policy)
}

async fn request_compact_summary(
    session: Session,
    llm: Arc<dyn LlmProvider>,
    compact_request: CompactLlmRequest,
    tools: Arc<[ToolDefinition]>,
    deferred_catalog: Arc<[ToolDefinition]>,
    max_output_tokens: usize,
    cancellation: CancellationToken,
) -> Result<String, LlmError> {
    let messages: Vec<Arc<LlmMessage>> =
        compact_request.messages.into_iter().map(Arc::new).collect();
    let messages = session
        .hydrate_messages_for_provider(messages)
        .await
        .map_err(|error| LlmError::transport(error.to_string()))?;
    let request = build_compact_llm_request(
        messages,
        compact_request.durable_prefix_len,
        llm.supports_native_deferred_tools(),
        tools,
        deferred_catalog,
        max_output_tokens,
    );
    let rx = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            return Err(LlmError::transport("compaction cancelled"));
        }
        result = llm.generate_request(request) => result?,
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            Err(LlmError::transport("compaction cancelled"))
        }
        result = llm::collect_stream_text(rx) => result,
    }
}

#[cfg(test)]
mod tests;
