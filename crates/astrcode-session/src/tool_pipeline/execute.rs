use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Duration,
};

use astrcode_core::{
    event::DurableEventPayload,
    permission::ApprovalDecision,
    tool::{ExecutionMode, ToolDefinition},
    types::ToolCallId,
};
use futures_util::FutureExt;
use tokio::{sync::oneshot, task::JoinSet};

use super::{ToolCalls, events::finish_tool_call};
use crate::{
    permission::APPROVAL_TIMEOUT_SECS,
    tool_exec::execute_tool_call,
    tool_types::{
        ExecutableToolInvocation, ExecuteToolBatch, PreparedToolApproval, PreparedToolDisposition,
        ToolExecutionOutcome,
    },
    turn_context::TurnError,
};

impl ToolCalls {
    /// 执行已预处理的工具调用。
    ///
    /// 只读工具按连续批次并发执行；写入、shell 以及审批/阻止结果都会先刷新当前
    /// 只读批次，再按原始顺序串行处理。
    pub(crate) async fn execute_and_commit(
        &self,
        mut input: ExecuteToolBatch<'_>,
    ) -> Result<Vec<String>, TurnError> {
        // 尚未 commit 的 declared 调用：正常路径逐个移除；turn 出错时兜底补发失败结果。
        let mut uncommitted_calls = input
            .batch
            .calls
            .iter()
            .map(|call| call.call_id.clone())
            .collect::<HashSet<_>>();
        let result = self
            .execute_declared_batch(&mut input, &mut uncommitted_calls)
            .await;
        if let Err(error) = &result {
            self.complete_pending_declared_as_failed(&mut input, &mut uncommitted_calls, error)
                .await;
        }
        result
    }

    async fn execute_declared_batch(
        &self,
        input: &mut ExecuteToolBatch<'_>,
        uncommitted_calls: &mut HashSet<String>,
    ) -> Result<Vec<String>, TurnError> {
        let mut discovered_tools = Vec::new();
        let tools = Arc::clone(&input.tools);
        let mut parallel_batch = Vec::new();
        let mut parallel_batch_start = None;

        for position in 0..input.batch.calls.len() {
            if self.cancellation_token().is_cancelled() {
                return Err(TurnError::Aborted);
            }
            let call = &input.batch.calls[position];

            // 并行调用加入当前并行批次；其余调用必须先 flush，保证 durable 事件有序且
            // 同 step 去重调用在读取前主调用结果已 finalize。
            let joins_parallel = matches!(
                &call.disposition,
                PreparedToolDisposition::Execute if call.mode == ExecutionMode::Parallel
            );
            if !joins_parallel {
                discovered_tools.extend(
                    self.flush_and_commit_parallel_batch(
                        &mut parallel_batch,
                        &mut parallel_batch_start,
                        input,
                        uncommitted_calls,
                        Arc::clone(&tools),
                    )
                    .await?,
                );
            }

            // 每个分支只产出本调用的 outcome；None 表示已加入并行批次，稍后统一提交。
            let call = &input.batch.calls[position];
            let outcome = match &call.disposition {
                PreparedToolDisposition::Rejected { error } => {
                    Some(ToolExecutionOutcome::failed(error.clone()))
                },
                PreparedToolDisposition::ReuseSameStep => Some(
                    input
                        .state
                        .tool_deduplicator()
                        .same_step_outcome(&call.call_id),
                ),
                PreparedToolDisposition::AwaitApprovals(approvals) => {
                    let approvals = approvals.clone();
                    Some(
                        self.request_approvals_and_resolve(
                            input,
                            position,
                            &approvals,
                            Arc::clone(&tools),
                        )
                        .await?,
                    )
                },
                PreparedToolDisposition::Execute if call.mode == ExecutionMode::Parallel => {
                    if parallel_batch_start.is_none() {
                        parallel_batch_start = Some(position);
                    }
                    parallel_batch.push(call.to_executable());
                    None
                },
                PreparedToolDisposition::Execute => {
                    let outcome = self
                        .execute_single_tool(call.to_executable(), Arc::clone(&tools))
                        .await;
                    Some(outcome)
                },
            };
            if let Some(outcome) = outcome {
                let was_cancelled = matches!(outcome, ToolExecutionOutcome::Cancelled { .. });
                discovered_tools.extend(
                    self.commit_single_prepared_call(
                        &input.batch.calls[position],
                        outcome,
                        uncommitted_calls,
                        input.state,
                        &input.publisher,
                    )
                    .await?,
                );
                if was_cancelled && self.cancellation_token().is_cancelled() {
                    return Err(TurnError::Aborted);
                }
            }
        }

        discovered_tools.extend(
            self.flush_and_commit_parallel_batch(
                &mut parallel_batch,
                &mut parallel_batch_start,
                input,
                uncommitted_calls,
                tools,
            )
            .await?,
        );

        if self.cancellation_token().is_cancelled() {
            return Err(TurnError::Aborted);
        }

        Ok(discovered_tools)
    }

    async fn complete_pending_declared_as_failed(
        &self,
        input: &mut ExecuteToolBatch<'_>,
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
        for call in &input.batch.calls {
            if !uncommitted_calls.contains(&call.call_id) {
                continue;
            }
            let outcome = match error {
                TurnError::Aborted => ToolExecutionOutcome::cancelled(message.clone(), None),
                _ => ToolExecutionOutcome::failed(message.clone()),
            };
            if let Err(commit_error) =
                finish_tool_call(&input.publisher, &call.call_id, &outcome).await
            {
                tracing::warn!(
                    call_id = %call.call_id,
                    error = %commit_error,
                    "failed to complete pending declared tool call after turn error"
                );
                continue;
            }
            uncommitted_calls.remove(&call.call_id);
        }
    }

    async fn request_approvals_and_resolve(
        &self,
        input: &ExecuteToolBatch<'_>,
        position: usize,
        approvals: &[PreparedToolApproval],
        tools: Arc<[ToolDefinition]>,
    ) -> Result<ToolExecutionOutcome, TurnError> {
        let call = &input.batch.calls[position];
        for PreparedToolApproval {
            prompt,
            rule_key,
            source,
        } in approvals
        {
            // 同批次前置调用可能刚刚记录了 AllowAlways / DenyAlways，需在弹窗前复查记忆。
            if let Some(key) = rule_key.as_deref() {
                if self.turn.shared.approval_history.is_denied_always(key) {
                    return Ok(ToolExecutionOutcome::failed(format!(
                        "Denied by session approval memory ({key})"
                    )));
                }
                if self.turn.shared.approval_history.is_allowed_always(key) {
                    continue;
                }
            }

            let (tx, rx) = oneshot::channel();
            let runtime = self.session.runtime();
            let _pending_approval =
                runtime.register_pending_approval(ToolCallId::from(call.call_id.as_str()), tx)?;
            input
                .publisher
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
                    let detail = "turn aborted while awaiting approval";
                    let _ = input
                        .publisher
                        .durable(DurableEventPayload::ToolApprovalResolved {
                            call_id: call.call_id.clone().into(),
                            decision: ApprovalDecision::DenyOnce,
                            detail: Some(detail.into()),
                        })
                        .await;
                    crate::turn_context::emit_lifecycle_best_effort(
                        self.extension_runner.as_ref(),
                        astrcode_core::hooks::LifecycleEvent::ToolApprovalResolved,
                        astrcode_core::hooks::runtime_lifecycle_context_with_metadata(
                            self.turn.shared.cleanup_lifecycle_ctx().call().clone(),
                            serde_json::json!({
                                "callId": call.call_id,
                                "toolName": call.name,
                                "decision": ApprovalDecision::DenyOnce,
                                "detail": detail,
                            }),
                        ),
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
            input
                .publisher
                .durable(DurableEventPayload::ToolApprovalResolved {
                    call_id: call.call_id.clone().into(),
                    decision,
                    detail: resolution_detail.clone(),
                })
                .await?;
            crate::turn_context::emit_lifecycle_best_effort(
                self.extension_runner.as_ref(),
                astrcode_core::hooks::LifecycleEvent::ToolApprovalResolved,
                self.turn
                    .shared
                    .lifecycle_ctx_with_metadata(serde_json::json!({
                        "callId": call.call_id,
                        "toolName": call.name,
                        "decision": decision,
                        "detail": resolution_detail,
                    })),
            )
            .await;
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
                    .unwrap_or_else(|| {
                        format!("Tool execution denied by user ({source:?}): {prompt}")
                    });
                return Ok(ToolExecutionOutcome::failed(reason));
            }
        }
        Ok(self.execute_single_tool(call.to_executable(), tools).await)
    }

    async fn flush_and_commit_parallel_batch(
        &self,
        parallel_batch: &mut Vec<ExecutableToolInvocation>,
        parallel_batch_start: &mut Option<usize>,
        input: &mut ExecuteToolBatch<'_>,
        uncommitted_calls: &mut HashSet<String>,
        tools: Arc<[ToolDefinition]>,
    ) -> Result<Vec<String>, TurnError> {
        let Some(batch_start) = parallel_batch_start.take() else {
            return Ok(Vec::new());
        };
        let batch_len = parallel_batch.len();
        let batch_end = batch_start + batch_len;
        // 连续性不变式：parallel_batch 条目按 position 升序逐调用压入（每个并行调用
        // 恰好一条），且批次只在遇到非并行调用时整体 flush——因此
        // `calls[batch_start..batch_end]` 与批次条目一一对应，可按下标回填 outcome。
        let mut outcomes = HashMap::new();

        self.flush_parallel_batch(parallel_batch, tools, &mut outcomes)
            .await?;

        self.commit_tool_outcomes(
            &input.batch.calls[batch_start..batch_end],
            outcomes,
            uncommitted_calls,
            input.state,
            &input.publisher,
        )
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
        let max_parallel = self.max_parallel_tool_calls();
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
        let index = call.index;
        let tool_name = call.name.clone();
        join_set.spawn(async move {
            match AssertUnwindSafe(execute_tool_call(tool_registry, ctx, call))
                .catch_unwind()
                .await
            {
                Ok(result) => result,
                Err(panic_payload) => {
                    let detail = panic_payload_message(panic_payload);
                    tracing::error!(tool = %tool_name, panic = %detail, "parallel tool task panicked");
                    (
                        index,
                        ToolExecutionOutcome::failed(format!(
                            "tool `{tool_name}` panicked during execution: {detail}"
                        )),
                    )
                },
            }
        });
    }

    async fn execute_single_tool(
        &self,
        call: ExecutableToolInvocation,
        tools: Arc<[ToolDefinition]>,
    ) -> ToolExecutionOutcome {
        let (_index, outcome) = execute_tool_call(
            Arc::clone(&self.tool_registry),
            self.make_runtime_context(tools),
            call,
        )
        .await;
        outcome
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
