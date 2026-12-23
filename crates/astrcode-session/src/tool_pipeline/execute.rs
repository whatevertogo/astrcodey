use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Duration,
};

use astrcode_core::{
    event::DurableEventPayload,
    permission::{ApprovalDecision, ApprovalSource},
    sandbox::{
        EscalationPolicy, NetworkPolicy, SANDBOX_DENIED_PREFIX, SandboxPolicy,
        looks_like_network_sandbox_denial, looks_like_sandbox_denial,
    },
    tool::{
        ExecutionMode, ToolDefinition,
        access::{HostResource, ResourceAccess},
    },
    types::ToolCallId,
};
use futures_util::FutureExt;
use tokio::{sync::oneshot, task::JoinSet};

use super::{ToolCalls, events::finish_tool_call};
use crate::{
    permission::{APPROVAL_TIMEOUT_SECS, RequirementMemoryDecision},
    tool_exec::execute_tool_call_with_sandbox,
    tool_types::{
        ExecutableToolInvocation, PreparedToolApproval, PreparedToolDisposition,
        PreparedToolInvocation, ToolExecutionOutcome,
    },
    turn_context::TurnError,
    turn_publish::TurnEvents,
    turn_stages::TurnState,
};

enum SingleApprovalOutcome {
    Allowed,
    Denied { reason: String },
}

struct SandboxDenialSignal {
    summary: String,
    is_network: bool,
}

#[derive(Default)]
struct PendingParallelBatch {
    calls: Vec<ExecutableToolInvocation>,
    start: Option<usize>,
}

impl PendingParallelBatch {
    fn push(&mut self, position: usize, call: ExecutableToolInvocation) {
        if self.start.is_none() {
            self.start = Some(position);
        }
        self.calls.push(call);
    }
}

impl ToolCalls {
    /// 执行已预处理的工具调用。
    ///
    /// 只读工具按连续批次并发执行；写入、shell 以及审批/阻止结果都会先刷新当前
    /// 只读批次，再按原始顺序串行处理。
    pub(crate) async fn execute_and_commit(
        &self,
        batch: Vec<PreparedToolInvocation>,
        tools: Arc<[ToolDefinition]>,
        state: &mut TurnState,
        publisher: &TurnEvents,
    ) -> Result<(), TurnError> {
        // 尚未 commit 的 declared 调用：正常路径逐个移除；turn 出错时兜底补发失败结果。
        let mut uncommitted_calls = batch
            .iter()
            .map(|call| call.call_id.clone())
            .collect::<HashSet<_>>();
        let result = self
            .execute_declared_batch(&batch, tools, state, publisher, &mut uncommitted_calls)
            .await;
        if let Err(error) = &result {
            self.complete_pending_declared_as_failed(
                &batch,
                publisher,
                &mut uncommitted_calls,
                error,
            )
            .await;
        }
        result
    }

    async fn execute_declared_batch(
        &self,
        batch: &[PreparedToolInvocation],
        tools: Arc<[ToolDefinition]>,
        state: &mut TurnState,
        publisher: &TurnEvents,
        uncommitted_calls: &mut HashSet<String>,
    ) -> Result<(), TurnError> {
        let mut parallel_batch = PendingParallelBatch::default();

        for (position, call) in batch.iter().enumerate() {
            if self.cancellation_token().is_cancelled() {
                return Err(TurnError::Aborted);
            }

            // 并行调用加入当前并行批次；其余调用必须先 flush，保证 durable 事件有序且
            // 同 step 去重调用在读取前主调用结果已 finalize。
            let joins_parallel = matches!(
                &call.disposition,
                PreparedToolDisposition::Execute if call.mode == ExecutionMode::Parallel
            );
            if !joins_parallel {
                self.flush_and_commit_parallel_batch(
                    batch,
                    &mut parallel_batch,
                    Arc::clone(&tools),
                    state,
                    publisher,
                    uncommitted_calls,
                )
                .await?;
            }

            // 每个分支只产出本调用的 outcome；None 表示已加入并行批次，稍后统一提交。
            let outcome = match &call.disposition {
                PreparedToolDisposition::Rejected { error } => {
                    Some(ToolExecutionOutcome::failed(error.clone()))
                },
                PreparedToolDisposition::ReuseSameStep { primary_call_id } => {
                    Some(state.tool_deduplicator.same_step_outcome(primary_call_id))
                },
                PreparedToolDisposition::AwaitApprovals(approvals) => Some(
                    self.request_approvals_and_resolve(
                        call,
                        approvals,
                        Arc::clone(&tools),
                        publisher,
                    )
                    .await?,
                ),
                PreparedToolDisposition::Execute if call.mode == ExecutionMode::Parallel => {
                    parallel_batch.push(position, call.to_executable());
                    None
                },
                PreparedToolDisposition::Execute => {
                    let explicit_sandbox = call
                        .escalated_sandbox
                        .then(|| SandboxPolicy::full_access(&self.turn.shared.working_dir));
                    let outcome = self
                        .execute_single_tool_with_sandbox(
                            call.to_executable(),
                            Arc::clone(&tools),
                            explicit_sandbox,
                        )
                        .await;
                    let outcome = if call.escalated_sandbox {
                        outcome
                    } else {
                        self.maybe_escalate_sandbox_denial(
                            call,
                            outcome,
                            Arc::clone(&tools),
                            publisher,
                        )
                        .await?
                    };
                    Some(outcome)
                },
            };
            if let Some(outcome) = outcome {
                let was_cancelled = matches!(outcome, ToolExecutionOutcome::Cancelled { .. });
                self.commit_single_prepared_call(
                    call,
                    outcome,
                    uncommitted_calls,
                    state,
                    publisher,
                )
                .await?;
                if was_cancelled && self.cancellation_token().is_cancelled() {
                    return Err(TurnError::Aborted);
                }
            }
        }

        self.flush_and_commit_parallel_batch(
            batch,
            &mut parallel_batch,
            tools,
            state,
            publisher,
            uncommitted_calls,
        )
        .await?;

        if self.cancellation_token().is_cancelled() {
            return Err(TurnError::Aborted);
        }

        Ok(())
    }

    async fn complete_pending_declared_as_failed(
        &self,
        batch: &[PreparedToolInvocation],
        publisher: &TurnEvents,
        uncommitted_calls: &mut HashSet<String>,
        error: &TurnError,
    ) {
        if uncommitted_calls.is_empty() {
            return;
        }
        let message = match error {
            TurnError::Aborted => "turn aborted before tool completion".to_string(),
            other => format!("tool orchestration failed before completion: {other}"),
        };
        let cancelled = matches!(error, TurnError::Aborted);
        for call in batch {
            if !uncommitted_calls.contains(&call.call_id) {
                continue;
            }
            let outcome = if cancelled {
                ToolExecutionOutcome::cancelled(message.clone(), None)
            } else {
                ToolExecutionOutcome::failed(message.clone())
            };
            if let Err(commit_error) = finish_tool_call(publisher, &call.call_id, outcome).await {
                tracing::warn!(
                    call_id = %call.call_id,
                    error = %commit_error,
                    "failed to complete pending declared tool call after turn error"
                );
                continue;
            }
            uncommitted_calls.remove(&call.call_id);
            if !matches!(
                call.disposition,
                PreparedToolDisposition::ReuseSameStep { .. }
            ) {
                self.emit_post_tool_use_failure(call, cancelled, &message)
                    .await;
            }
        }
    }

    async fn request_approvals_and_resolve(
        &self,
        call: &PreparedToolInvocation,
        approvals: &[PreparedToolApproval],
        tools: Arc<[ToolDefinition]>,
        publisher: &TurnEvents,
    ) -> Result<ToolExecutionOutcome, TurnError> {
        for approval in approvals {
            if let SingleApprovalOutcome::Denied { reason } = self
                .await_single_approval(call, approval, publisher)
                .await?
            {
                return Ok(ToolExecutionOutcome::failed(reason));
            }
        }
        let explicit_sandbox = call
            .escalated_sandbox
            .then(|| SandboxPolicy::full_access(&self.turn.shared.working_dir));
        let outcome = self
            .execute_single_tool_with_sandbox(
                call.to_executable(),
                Arc::clone(&tools),
                explicit_sandbox,
            )
            .await;
        if call.escalated_sandbox {
            Ok(outcome)
        } else {
            self.maybe_escalate_sandbox_denial(call, outcome, tools, publisher)
                .await
        }
    }

    async fn await_single_approval(
        &self,
        call: &PreparedToolInvocation,
        approval: &PreparedToolApproval,
        publisher: &TurnEvents,
    ) -> Result<SingleApprovalOutcome, TurnError> {
        let PreparedToolApproval {
            prompt,
            rule_key,
            source,
        } = approval;
        // 同批次前置调用可能刚刚记录了 AllowAlways / DenyAlways，需在弹窗前复查记忆。
        match self.turn.shared.approval_history.resolve_requirement(
            rule_key.as_deref(),
            self.turn.shared.approval_mode,
            None,
        ) {
            RequirementMemoryDecision::Deny { reason } => {
                return Ok(SingleApprovalOutcome::Denied { reason });
            },
            RequirementMemoryDecision::Allow => return Ok(SingleApprovalOutcome::Allowed),
            RequirementMemoryDecision::Ask => {},
        }

        let (tx, rx) = oneshot::channel();
        let runtime = self.session.runtime();
        let _pending_approval =
            runtime.register_pending_approval(ToolCallId::from(call.call_id.as_str()), tx)?;
        publisher
            .durable(DurableEventPayload::ToolApprovalRequested {
                call_id: call.call_id.clone().into(),
                tool_name: call.name.clone(),
                prompt: prompt.clone(),
                rule_key: rule_key.clone(),
                source: *source,
                arguments: call.tool_input.clone(),
            })
            .await?;
        crate::turn_context::emit_lifecycle_best_effort(
            self.extension_runner.as_ref(),
            astrcode_core::hooks::LifecycleEvent::ToolApprovalRequested,
            self.turn
                .shared
                .lifecycle_ctx_with_metadata(serde_json::json!({
                    "callId": call.call_id,
                    "toolName": call.name,
                    "prompt": prompt,
                    "ruleKey": rule_key,
                    "source": source,
                })),
        )
        .await;

        let (decision, resolution_detail) = tokio::select! {
            biased;
            _ = self.cancellation_token().cancelled() => {
                let _ = self
                    .emit_approval_resolved(
                        publisher,
                        call,
                        ApprovalDecision::DenyOnce,
                        Some("turn aborted while awaiting approval"),
                        true,
                    )
                    .await;
                return Err(TurnError::Aborted);
            }
            result = tokio::time::timeout(Duration::from_secs(APPROVAL_TIMEOUT_SECS), rx) => {
                match result {
                    Ok(Ok(decision)) => (decision, None),
                    Ok(Err(_)) => (
                        ApprovalDecision::DenyOnce,
                        Some("approval receiver dropped".into()),
                    ),
                    Err(_) => (
                        ApprovalDecision::DenyOnce,
                        Some(format!("approval timed out after {APPROVAL_TIMEOUT_SECS}s")),
                    ),
                }
            }
        };
        self.emit_approval_resolved(
            publisher,
            call,
            decision,
            resolution_detail.as_deref(),
            false,
        )
        .await?;
        if matches!(
            decision,
            ApprovalDecision::AllowAlways | ApprovalDecision::DenyAlways
        ) {
            self.turn
                .shared
                .approval_history
                .record_decision(rule_key.as_deref(), decision)
                .await
                .map_err(|error| TurnError::ApprovalHistory(error.to_string()))?;
        }
        if !decision.allows() {
            let reason = resolution_detail
                .map(|detail| format!("Tool execution denied ({detail}, {source:?}): {prompt}"))
                .unwrap_or_else(|| format!("Tool execution denied by user ({source:?}): {prompt}"));
            return Ok(SingleApprovalOutcome::Denied { reason });
        }
        Ok(SingleApprovalOutcome::Allowed)
    }

    /// Codex 风格沙箱受阻后交互式提权：仅当当前策略处于受限模式、提权策略非 `Never`、
    /// 且本次结果明确表现为沙箱拒绝或 OS 权限拦截时，通过既有审批通道确认并单次提权重试。
    async fn maybe_escalate_sandbox_denial(
        &self,
        call: &PreparedToolInvocation,
        outcome: ToolExecutionOutcome,
        tools: Arc<[ToolDefinition]>,
        publisher: &TurnEvents,
    ) -> Result<ToolExecutionOutcome, TurnError> {
        if self.cancellation_token().is_cancelled() {
            return Ok(outcome);
        }
        // `shell_poll` targets an existing process handle pinned to the original sandbox
        // fingerprint and cannot re-execute an exited process; surface the denial so the model
        // can re-invoke `shell` directly instead of retrying `shell_poll` under `FullAccess`.
        if call.name == "shell_poll" {
            return Ok(outcome);
        }
        let policy = self.resolve_sandbox_policy();
        if !policy.is_confined() || policy.escalation == EscalationPolicy::Never {
            return Ok(outcome);
        }
        let Some(signal) = detect_sandbox_denial(&outcome, &call.name, &policy) else {
            return Ok(outcome);
        };

        let (prompt, retry_policy, escalation_kind) = if signal.is_network {
            (
                format!(
                    "Tool `{}` was blocked because outbound network access is disabled by the \
                     `{}` sandbox. Allow outbound network access for this call?\nReason: {}",
                    call.name, policy.mode, signal.summary
                ),
                policy.with_unrestricted_network(),
                "network_unrestricted",
            )
        } else {
            (
                format!(
                    "Tool `{}` was blocked by the `{}` sandbox (network={}). Retry this call once \
                     with full access?\nReason: {}",
                    call.name, policy.mode, policy.network, signal.summary
                ),
                SandboxPolicy::full_access(&self.turn.shared.working_dir),
                "full_access",
            )
        };
        let approval = PreparedToolApproval {
            prompt,
            rule_key: sandbox_escalation_rule_key(call, &signal),
            source: ApprovalSource::Sandbox,
        };
        match self
            .await_single_approval(call, &approval, publisher)
            .await?
        {
            SingleApprovalOutcome::Allowed => {
                tracing::info!(
                    call_id = %call.call_id,
                    tool = %call.name,
                    mode = %policy.mode,
                    escalation = escalation_kind,
                    "retrying tool call once after sandbox escalation approval"
                );
                Ok(self
                    .execute_single_tool_with_sandbox(
                        call.to_executable(),
                        tools,
                        Some(retry_policy),
                    )
                    .await)
            },
            SingleApprovalOutcome::Denied { reason } => {
                Ok(annotate_declined_sandbox_escalation(outcome, &reason))
            },
        }
    }

    async fn emit_approval_resolved(
        &self,
        publisher: &TurnEvents,
        call: &PreparedToolInvocation,
        decision: ApprovalDecision,
        detail: Option<&str>,
        cleanup: bool,
    ) -> Result<(), TurnError> {
        let durable = publisher
            .durable(DurableEventPayload::ToolApprovalResolved {
                call_id: call.call_id.clone().into(),
                decision,
                detail: detail.map(str::to_owned),
            })
            .await;
        if cleanup {
            if let Err(error) = durable {
                tracing::warn!(
                    call_id = %call.call_id,
                    tool = %call.name,
                    %error,
                    "failed to persist ToolApprovalResolved during cleanup"
                );
            }
        } else {
            durable?;
        }
        let metadata = serde_json::json!({
            "callId": call.call_id,
            "toolName": call.name,
            "decision": decision,
            "detail": detail,
        });
        let lifecycle_ctx = if cleanup {
            self.turn
                .shared
                .cleanup_lifecycle_ctx_with_metadata(metadata)
        } else {
            self.turn.shared.lifecycle_ctx_with_metadata(metadata)
        };
        crate::turn_context::emit_lifecycle_best_effort(
            self.extension_runner.as_ref(),
            astrcode_core::hooks::LifecycleEvent::ToolApprovalResolved,
            lifecycle_ctx,
        )
        .await;
        Ok(())
    }

    async fn flush_and_commit_parallel_batch(
        &self,
        batch: &[PreparedToolInvocation],
        pending: &mut PendingParallelBatch,
        tools: Arc<[ToolDefinition]>,
        state: &mut TurnState,
        publisher: &TurnEvents,
        uncommitted_calls: &mut HashSet<String>,
    ) -> Result<(), TurnError> {
        let Some(batch_start) = pending.start.take() else {
            return Ok(());
        };
        let batch_end = batch_start + pending.calls.len();
        // 连续性不变式：parallel_batch 条目按 position 升序逐调用压入（每个并行调用
        // 恰好一条），且批次只在遇到非并行调用时整体 flush——因此
        // `calls[batch_start..batch_end]` 与批次条目一一对应，可按下标回填 outcome。
        let mut outcomes = HashMap::new();

        self.flush_parallel_batch(&mut pending.calls, Arc::clone(&tools), &mut outcomes)
            .await?;

        // 并行只读批次落盘前按原始顺序处理可能触发的沙箱提权（如 web-search/fetch-url 被禁网，
        // 或 read 命中敏感路径），确保交互式确认串行弹出且顺序确定。
        let batch_slice = &batch[batch_start..batch_end];
        for call in batch_slice {
            if self.cancellation_token().is_cancelled() {
                break;
            }
            if call.escalated_sandbox {
                continue;
            }
            let Some(outcome) = outcomes.remove(&call.index) else {
                continue;
            };
            let resolved = self
                .maybe_escalate_sandbox_denial(call, outcome, Arc::clone(&tools), publisher)
                .await?;
            outcomes.insert(call.index, resolved);
        }

        self.commit_tool_outcomes(batch_slice, outcomes, uncommitted_calls, state, publisher)
            .await
    }

    async fn flush_parallel_batch(
        &self,
        batch: &mut Vec<ExecutableToolInvocation>,
        tools: Arc<[ToolDefinition]>,
        outcomes: &mut HashMap<usize, ToolExecutionOutcome>,
    ) -> Result<(), TurnError> {
        if batch.is_empty() {
            return Ok(());
        }
        let max_parallel = self.max_parallel_tool_calls().max(1);
        let mut pending = std::mem::take(batch).into_iter();
        let mut join_set = JoinSet::new();

        for _ in 0..max_parallel {
            if self.cancellation_token().is_cancelled() {
                break;
            }
            let Some(call) = pending.next() else { break };
            self.spawn_tool_call(&mut join_set, call, Arc::clone(&tools));
        }

        while let Some(joined) = join_set.join_next().await {
            let (index, outcome) = joined?;
            outcomes.insert(index, outcome);

            if !self.cancellation_token().is_cancelled()
                && let Some(call) = pending.next()
            {
                self.spawn_tool_call(&mut join_set, call, Arc::clone(&tools));
            }
        }

        for remaining in pending {
            outcomes.insert(
                remaining.index,
                ToolExecutionOutcome::cancelled("tool execution cancelled", Some(0)),
            );
        }
        Ok(())
    }

    fn spawn_tool_call(
        &self,
        join_set: &mut JoinSet<(usize, ToolExecutionOutcome)>,
        call: ExecutableToolInvocation,
        tools: Arc<[ToolDefinition]>,
    ) {
        let tool_registry = Arc::clone(&self.tool_registry);
        let ctx = self.make_runtime_context(tools);
        join_set.spawn(run_tool_call_catch_unwind(
            tool_registry,
            ctx,
            call,
            None,
            "parallel",
        ));
    }

    async fn execute_single_tool_with_sandbox(
        &self,
        call: ExecutableToolInvocation,
        tools: Arc<[ToolDefinition]>,
        explicit_sandbox: Option<SandboxPolicy>,
    ) -> ToolExecutionOutcome {
        run_tool_call_catch_unwind(
            Arc::clone(&self.tool_registry),
            self.make_runtime_context(tools),
            call,
            explicit_sandbox,
            "sequential",
        )
        .await
        .1
    }
}

fn detect_sandbox_denial(
    outcome: &ToolExecutionOutcome,
    tool_name: &str,
    policy: &SandboxPolicy,
) -> Option<SandboxDenialSignal> {
    match outcome {
        ToolExecutionOutcome::Failed { error, .. } if error.contains(SANDBOX_DENIED_PREFIX) => {
            Some(SandboxDenialSignal {
                summary: summarize_denial_text(error),
                is_network: error.contains("Outbound network access is disabled"),
            })
        },
        ToolExecutionOutcome::Completed(commit) if commit.is_error => {
            if commit.content.contains(SANDBOX_DENIED_PREFIX) {
                return Some(SandboxDenialSignal {
                    summary: summarize_denial_text(&commit.content),
                    is_network: commit
                        .content
                        .contains("Outbound network access is disabled"),
                });
            }
            let exit_code = commit
                .metadata
                .get("exitCode")
                .and_then(serde_json::Value::as_i64)
                .and_then(|code| i32::try_from(code).ok());
            let is_nonzero_process = exit_code.is_some_and(|code| code != 0)
                || (tool_name == "shell" && exit_code != Some(0));
            if is_nonzero_process {
                if policy.network == NetworkPolicy::Disabled
                    && looks_like_network_sandbox_denial(&commit.content)
                {
                    return Some(SandboxDenialSignal {
                        summary: summarize_denial_text(&commit.content),
                        is_network: true,
                    });
                }
                if looks_like_sandbox_denial(&commit.content, exit_code) {
                    return Some(SandboxDenialSignal {
                        summary: summarize_denial_text(&commit.content),
                        is_network: false,
                    });
                }
            }
            None
        },
        _ => None,
    }
}

fn sandbox_escalation_rule_key(
    call: &PreparedToolInvocation,
    signal: &SandboxDenialSignal,
) -> Option<String> {
    if signal.is_network
        || call
            .plan
            .resources()
            .iter()
            .any(|access| matches!(access, ResourceAccess::Host(HostResource::Network)))
    {
        return Some(format!("sandbox-escalate:network:{}", call.name));
    }
    // `shell` / `shell_poll` 每次提权都需要显式确认，避免一次 AllowAlways
    // 让整个会话失去进程沙箱保护。
    if call.name == "shell" || call.name == "shell_poll" {
        return None;
    }
    if call
        .plan
        .resources()
        .iter()
        .any(|access| matches!(access, ResourceAccess::File { .. }))
    {
        return Some(format!("sandbox-escalate:fs:{}", call.name));
    }
    if call
        .plan
        .resources()
        .iter()
        .any(|access| matches!(access, ResourceAccess::Host(HostResource::Process)))
    {
        return Some(format!("sandbox-escalate:process:{}", call.name));
    }
    None
}

fn summarize_denial_text(text: &str) -> String {
    const MAX_CHARS: usize = 240;
    let preferred = text
        .lines()
        .find(|line| line.contains(SANDBOX_DENIED_PREFIX))
        .or_else(|| text.lines().find(|line| !line.trim().is_empty()))
        .unwrap_or(text)
        .trim();
    if preferred.chars().count() <= MAX_CHARS {
        preferred.to_owned()
    } else {
        let truncated: String = preferred.chars().take(MAX_CHARS).collect();
        format!("{truncated}...")
    }
}

fn annotate_declined_sandbox_escalation(
    mut outcome: ToolExecutionOutcome,
    reason: &str,
) -> ToolExecutionOutcome {
    let suffix = format!("\nSandbox escalation was not granted: {reason}");
    match &mut outcome {
        ToolExecutionOutcome::Failed { error, .. } => error.push_str(&suffix),
        ToolExecutionOutcome::Completed(commit) => commit.append_content(&suffix),
        ToolExecutionOutcome::Cancelled { .. } => {},
    }
    outcome
}

async fn run_tool_call_catch_unwind(
    tool_registry: Arc<crate::tool_registry::ToolRegistry>,
    ctx: crate::tool_exec::ToolCallRuntimeContext,
    call: ExecutableToolInvocation,
    explicit_sandbox: Option<SandboxPolicy>,
    mode_label: &'static str,
) -> (usize, ToolExecutionOutcome) {
    let index = call.index;
    let tool_name = call.name.clone();
    match AssertUnwindSafe(execute_tool_call_with_sandbox(
        tool_registry,
        ctx,
        call,
        explicit_sandbox,
    ))
    .catch_unwind()
    .await
    {
        Ok(result) => result,
        Err(panic_payload) => {
            let detail = panic_payload_message(panic_payload);
            tracing::error!(
                tool = %tool_name,
                panic = %detail,
                "{mode_label} tool task panicked"
            );
            (
                index,
                ToolExecutionOutcome::failed(format!(
                    "tool `{tool_name}` panicked during execution: {detail}"
                )),
            )
        },
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic".to_string()
    }
}
