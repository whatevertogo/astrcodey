use std::collections::{HashMap, HashSet};

use astrcode_core::{
    event::DurableEventPayload,
    hooks::{PostToolUseResult, runtime_post_tool_use_context},
    types::ToolCallId,
};

use super::{
    ToolCalls,
    events::{finish_tool_call, missing_tool_outcome},
};
use crate::{
    tool_results::{
        TOOL_RESULT_PREVIEW_CHARS, persisted_tool_result_summary, should_auto_persist_tool_result,
        tool_result_preview,
    },
    tool_types::{
        PreparedToolDisposition, PreparedToolInvocation, ToolExecutionOutcome,
        ToolResultArtifactState, ToolResultCommit,
    },
    turn_context::TurnError,
    turn_publish::TurnEvents,
    turn_stages::TurnState,
};

impl ToolCalls {
    /// 提交工具执行终态。
    ///
    /// 逐条完成：校验发现工具 -> PostToolUse -> 大结果持久化 -> 去重终态登记 -> durable 落盘，
    /// 保证同 step 重复调用直接复用已持久化摘要，且单条提交失败不会把已成功提交的前置调用回写为
    /// Failed。
    pub(crate) async fn commit_tool_outcomes(
        &self,
        prepared: &[PreparedToolInvocation],
        mut outcomes: HashMap<usize, ToolExecutionOutcome>,
        uncommitted_calls: &mut HashSet<String>,
        state: &mut TurnState,
        publisher: &TurnEvents,
    ) -> Result<(), TurnError> {
        for call in prepared {
            let outcome = match outcomes.remove(&call.index) {
                Some(outcome) => outcome,
                None => missing_tool_outcome(call),
            };
            self.commit_single_prepared_call(call, outcome, uncommitted_calls, state, publisher)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn commit_single_prepared_call(
        &self,
        call: &PreparedToolInvocation,
        mut outcome: ToolExecutionOutcome,
        uncommitted_calls: &mut HashSet<String>,
        state: &mut TurnState,
        publisher: &TurnEvents,
    ) -> Result<(), TurnError> {
        self.validate_discovered_tools(call, &mut outcome);
        self.apply_post_tool_use(call, &mut outcome).await?;

        if let ToolExecutionOutcome::Completed(result) = &mut outcome {
            crate::session_blobs::externalize_image_tool_result(&self.session, result).await?;
            self.persist_large_tool_result(&call.name, &call.call_id, result)
                .await?;
        }

        if !matches!(&call.disposition, PreparedToolDisposition::ReuseSameStep) {
            if call.mode == astrcode_core::tool::ExecutionMode::Parallel {
                state
                    .tool_deduplicator
                    .finalize_outcome(&call.call_id, &outcome);
            } else {
                state
                    .tool_deduplicator
                    .record_step_call(&call.name, &call.tool_input);
            }
        }

        let discovered_tools = match &outcome {
            ToolExecutionOutcome::Completed(result) => result.discovered_tool_names.clone(),
            _ => Vec::new(),
        };
        finish_tool_call(publisher, &call.call_id, &outcome).await?;
        uncommitted_calls.remove(&call.call_id);
        let newly_activated = state.activate_deferred_tools(discovered_tools);
        if !newly_activated.is_empty() {
            publisher
                .durable(DurableEventPayload::DeferredToolsActivated {
                    call_id: Some(ToolCallId::from(call.call_id.as_str())),
                    tool_names: newly_activated,
                })
                .await?;
        }

        if !matches!(call.disposition, PreparedToolDisposition::ReuseSameStep) {
            match &outcome {
                ToolExecutionOutcome::Failed { error, .. } => {
                    crate::turn_context::emit_lifecycle_best_effort(
                        self.extension_runner.as_ref(),
                        astrcode_core::hooks::LifecycleEvent::PostToolUseFailure,
                        self.turn
                            .shared
                            .lifecycle_ctx_with_metadata(serde_json::json!({
                                "callId": call.call_id,
                                "toolName": call.name,
                                "outcome": "failed",
                                "error": error,
                            })),
                    )
                    .await;
                },
                ToolExecutionOutcome::Cancelled { reason, .. } => {
                    crate::turn_context::emit_lifecycle_best_effort(
                        self.extension_runner.as_ref(),
                        astrcode_core::hooks::LifecycleEvent::PostToolUseFailure,
                        self.turn
                            .shared
                            .cleanup_lifecycle_ctx_with_metadata(serde_json::json!({
                                "callId": call.call_id,
                                "toolName": call.name,
                                "outcome": "cancelled",
                                "error": reason,
                            })),
                    )
                    .await;
                },
                ToolExecutionOutcome::Completed(_) => {},
            }
        }

        Ok(())
    }

    async fn apply_post_tool_use(
        &self,
        call: &PreparedToolInvocation,
        outcome: &mut ToolExecutionOutcome,
    ) -> Result<(), TurnError> {
        if matches!(call.disposition, PreparedToolDisposition::ReuseSameStep) {
            return Ok(());
        }
        let ToolExecutionOutcome::Completed(result) = outcome else {
            return Ok(());
        };
        result.normalize_missing_error_text();

        let hook_call = self.turn.shared.hook_call_context();
        let post_ctx = runtime_post_tool_use_context(
            hook_call,
            call.call_id.clone().into(),
            call.name.clone(),
            call.tool_input.clone(),
            result.result().clone(),
        );

        match self.extension_runner.emit_post_tool_use(post_ctx).await? {
            PostToolUseResult::ModifyResult { content } => {
                result.replace_content(content);
            },
            PostToolUseResult::Block { reason } => {
                result.block_by_hook(reason);
            },
            PostToolUseResult::Allow => {},
        }
        Ok(())
    }

    fn validate_discovered_tools(
        &self,
        call: &PreparedToolInvocation,
        outcome: &mut ToolExecutionOutcome,
    ) {
        let ToolExecutionOutcome::Completed(commit) = outcome else {
            return;
        };
        if commit.discovered_tool_names.is_empty() {
            return;
        }
        if let Err(error) = self.tool_registry.validate_discovered_tools(
            &call.name,
            call.discovery_gate.as_deref(),
            &commit.discovered_tool_names,
        ) {
            *outcome = ToolExecutionOutcome::failed(error);
        }
    }

    /// 检查工具结果是否超过 inline 限制，超限则持久化到磁盘并替换为摘要引用。
    async fn persist_large_tool_result(
        &self,
        tool_name: &str,
        call_id: &str,
        result: &mut ToolResultCommit,
    ) -> Result<(), TurnError> {
        if result.artifact_state() == ToolResultArtifactState::Persisted
            || !should_auto_persist_tool_result(result.result())
        {
            return Ok(());
        }
        let original_content = result.take_content_for_persistence();
        let preview = tool_result_preview(&original_content, TOOL_RESULT_PREVIEW_CHARS);
        let reference = self
            .session
            .write_tool_artifact(astrcode_storage::ToolResultArtifactInput {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                content: original_content,
            })
            .await?;
        result.mark_persisted(
            &reference,
            persisted_tool_result_summary(&reference, &preview),
        );
        Ok(())
    }
}
