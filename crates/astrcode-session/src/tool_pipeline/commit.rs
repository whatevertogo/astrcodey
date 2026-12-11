use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use astrcode_context::prompt_engine::discover_nested_rule_files;
use astrcode_core::{
    event::DurableEventPayload,
    hooks::{HookInput, PostToolUsePayload, PostToolUseResult},
    tool::{
        access::{FileOperation, ResourceAccess},
        read_image::ReadToolInlinePayload,
    },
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
        let is_reuse = matches!(
            &call.disposition,
            PreparedToolDisposition::ReuseSameStep { .. }
        );
        if !is_reuse {
            self.validate_discovered_tools(call, &mut outcome);
            self.apply_post_tool_use(call, &mut outcome).await?;
        }

        if !is_reuse && let ToolExecutionOutcome::Completed(result) = &mut outcome {
            crate::session_blobs::externalize_image_tool_result(&self.session, result).await?;
            self.persist_large_tool_result(&call.name, &call.call_id, result)
                .await?;
            self.append_nested_rule_reminders(call, result).await;
        }

        if !is_reuse
            && !state
                .tool_deduplicator
                .finalize_outcome(&call.call_id, &outcome)
        {
            state
                .tool_deduplicator
                .record_step_call(&call.name, &call.tool_input);
        }

        let discovered_tools = if is_reuse {
            Vec::new()
        } else {
            match &mut outcome {
                ToolExecutionOutcome::Completed(result) => {
                    std::mem::take(&mut result.discovered_tool_names)
                },
                _ => Vec::new(),
            }
        };
        let failure_hook_meta = if is_reuse {
            None
        } else {
            match &outcome {
                ToolExecutionOutcome::Failed { error, .. } => Some((false, error.clone())),
                ToolExecutionOutcome::Cancelled { reason, .. } => Some((true, reason.clone())),
                ToolExecutionOutcome::Completed(_) => None,
            }
        };
        finish_tool_call(publisher, &call.call_id, outcome).await?;
        uncommitted_calls.remove(&call.call_id);

        // 先 durable 落盘再修改内存 `TurnState`，避免落盘失败后状态漂移。
        let newly_activated = state.plan_deferred_tool_activations(&discovered_tools);
        if !newly_activated.is_empty() {
            publisher
                .durable(DurableEventPayload::DeferredToolsActivated {
                    call_id: Some(ToolCallId::from(call.call_id.as_str())),
                    tool_names: newly_activated.clone(),
                })
                .await?;
            state.activate_deferred_tools(newly_activated);
        }

        if let Some((cancelled, message)) = failure_hook_meta {
            self.emit_post_tool_use_failure(call, cancelled, &message)
                .await;
        }

        Ok(())
    }

    pub(super) async fn emit_post_tool_use_failure(
        &self,
        call: &PreparedToolInvocation,
        cancelled: bool,
        message: &str,
    ) {
        let metadata = serde_json::json!({
            "callId": call.call_id,
            "toolName": call.name,
            "outcome": if cancelled { "cancelled" } else { "failed" },
            "error": message,
        });
        let ctx = if cancelled {
            self.turn
                .shared
                .cleanup_lifecycle_ctx_with_metadata(metadata)
        } else {
            self.turn.shared.lifecycle_ctx_with_metadata(metadata)
        };
        crate::turn_context::emit_lifecycle_best_effort(
            self.extension_runner.as_ref(),
            astrcode_core::hooks::LifecycleEvent::PostToolUseFailure,
            ctx,
        )
        .await;
    }

    async fn apply_post_tool_use(
        &self,
        call: &PreparedToolInvocation,
        outcome: &mut ToolExecutionOutcome,
    ) -> Result<(), TurnError> {
        if matches!(
            call.disposition,
            PreparedToolDisposition::ReuseSameStep { .. }
        ) {
            return Ok(());
        }
        let ToolExecutionOutcome::Completed(result) = outcome else {
            return Ok(());
        };
        result.normalize_missing_error_text();
        if !self.extension_runner.has_post_tool_use_hooks(&call.name) {
            return Ok(());
        }

        let hook_call = self.turn.shared.hook_call_context();
        let post_ctx = HookInput::new(
            hook_call,
            PostToolUsePayload::new(
                call.call_id.clone().into(),
                call.name.clone(),
                call.tool_input.clone(),
                result.result().clone(),
            ),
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

    /// 首次触及含 `AGENTS.md`/`CLAUDE.md` 的子目录时，在工具结果尾部一次性注入
    /// `<system-reminder>`， 既保持 token 0 system prompt KV cache 不失效，又使规则随 durable
    /// ToolResult 持久化。
    async fn append_nested_rule_reminders(
        &self,
        call: &PreparedToolInvocation,
        result: &mut ToolResultCommit,
    ) {
        if result.result().is_error {
            return;
        }
        let content = result.result().content.as_str();
        if ReadToolInlinePayload::parse_image_blob(content).is_some()
            || ReadToolInlinePayload::is_inline_image_json(content)
        {
            return;
        }
        let touched_paths = extract_planned_file_paths(call.plan.resources());
        if touched_paths.is_empty() {
            return;
        }
        let working_dir = PathBuf::from(&self.turn.shared.working_dir);
        let discovered = match tokio::task::spawn_blocking(move || {
            let mut rules = Vec::new();
            for rel in touched_paths {
                rules.extend(discover_nested_rule_files(&working_dir, &rel));
            }
            rules
        })
        .await
        {
            Ok(rules) => rules,
            Err(error) => {
                tracing::warn!(
                    call_id = %call.call_id,
                    tool = %call.name,
                    %error,
                    "nested rule discovery task failed"
                );
                return;
            },
        };

        let mut appended = String::new();
        for rule in discovered {
            if self
                .session
                .runtime()
                .mark_rule_file_loaded(rule.canonical_path)
            {
                appended.push_str(&format!(
                    "\n\n<system-reminder>\nAdditional directory instructions from {} (follow \
                     these rules when working in this directory):\n{}\n</system-reminder>",
                    rule.display_path, rule.content
                ));
            }
        }
        if !appended.is_empty() {
            result.append_content(&appended);
        }
    }
}

fn extract_planned_file_paths(resources: &[ResourceAccess]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for access in resources {
        if let ResourceAccess::File {
            path, operation, ..
        } = access
        {
            let trimmed = path.trim();
            if trimmed.is_empty() || trimmed == "." {
                continue;
            }
            let candidate = PathBuf::from(trimmed);
            let may_be_nested = candidate.is_absolute()
                || matches!(operation, FileOperation::Search)
                || candidate.parent().is_some_and(|parent| {
                    !parent.as_os_str().is_empty() && parent != std::path::Path::new(".")
                });
            if may_be_nested && seen.insert(candidate.clone()) {
                paths.push(candidate);
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::{
        ToolDefinition, ToolOrigin, ToolPromptMetadata, access::HostResource,
    };

    use super::*;
    use crate::{deferred_tools::ToolSnapshot, turn_stages::TurnState};

    #[test]
    fn extract_planned_file_paths_deduplicates_and_filters_non_nested_entries() {
        let resources = vec![
            ResourceAccess::read_file("crates/a/lib.rs"),
            ResourceAccess::write_file("crates/a/lib.rs"),
            ResourceAccess::search_file("sub", true),
            ResourceAccess::search_file(".", true),
            ResourceAccess::read_file("README.md"),
            ResourceAccess::host(HostResource::Process),
            ResourceAccess::Opaque,
        ];

        assert_eq!(
            extract_planned_file_paths(&resources),
            vec![PathBuf::from("crates/a/lib.rs"), PathBuf::from("sub")]
        );
    }

    #[test]
    fn planning_deferred_activations_does_not_mutate_turn_state_before_commit() {
        let deferred = ToolSnapshot {
            definition: ToolDefinition {
                name: "mcp__demo__query".into(),
                description: String::new(),
                parameters: serde_json::json!({}),
                strict: false,
                origin: ToolOrigin::Extension,
            },
            prompt_metadata: Some(ToolPromptMetadata::default().deferred_discovery_group("mcp")),
        };
        let mut state = TurnState::new(vec![deferred], None, &[]);
        assert!(state.visible_tools_shared().is_empty());

        let planned = state.plan_deferred_tool_activations(&[
            "mcp__demo__query".into(),
            "mcp__demo__query".into(),
        ]);
        assert_eq!(planned, vec!["mcp__demo__query"]);
        // Planning alone must not mutate TurnState until durable persistence succeeds.
        assert!(state.visible_tools_shared().is_empty());

        let activated = state.activate_deferred_tools(planned);
        assert_eq!(activated, vec!["mcp__demo__query"]);
        assert_eq!(state.visible_tools_shared().len(), 1);
    }
}
