use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use astrcode_context::prompt_engine::discover_nested_rule_files;
use astrcode_core::{
    event::DurableEventPayload,
    hooks::{PostToolUseResult, runtime_post_tool_use_context},
    tool::read_image::ReadToolInlinePayload,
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
            self.append_nested_rule_reminders(call, result).await;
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
        let touched_paths: Vec<PathBuf> = extract_touched_file_paths(&call.name, &call.tool_input)
            .into_iter()
            .filter(|path| {
                path.is_absolute()
                    || path.parent().is_some_and(|parent| {
                        !parent.as_os_str().is_empty() && parent != std::path::Path::new(".")
                    })
            })
            .collect();
        if touched_paths.is_empty() {
            return;
        }
        let working_dir = PathBuf::from(&self.turn.shared.working_dir);
        let discovered = tokio::task::spawn_blocking(move || {
            let mut rules = Vec::new();
            for rel in touched_paths {
                rules.extend(discover_nested_rule_files(&working_dir, &rel));
            }
            rules
        })
        .await
        .unwrap_or_default();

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

fn extract_touched_file_paths(tool_name: &str, input: &serde_json::Value) -> Vec<PathBuf> {
    match tool_name {
        "read" | "edit" | "write" => input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .collect(),
        "patch" => input
            .get("patch")
            .and_then(serde_json::Value::as_str)
            .map(extract_unified_diff_target_paths)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn extract_unified_diff_target_paths(patch: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let raw = if let Some(rest) = line.strip_prefix("+++ ") {
            rest
        } else if let Some(rest) = line.strip_prefix("--- ") {
            rest
        } else {
            continue;
        };
        let path = raw.split('\t').next().unwrap_or(raw).trim();
        let path = path
            .strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path);
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        paths.push(PathBuf::from(path));
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_touched_file_paths_handles_read_edit_write_and_patch() {
        assert_eq!(
            extract_touched_file_paths("read", &serde_json::json!({ "path": "crates/a/lib.rs" })),
            vec![PathBuf::from("crates/a/lib.rs")]
        );
        assert_eq!(
            extract_touched_file_paths(
                "patch",
                &serde_json::json!({
                    "patch": "--- a/crates/a/lib.rs\n+++ b/crates/a/lib.rs\n@@ -1 +1 @@\n-x\n+y\n"
                })
            ),
            vec![
                PathBuf::from("crates/a/lib.rs"),
                PathBuf::from("crates/a/lib.rs"),
            ]
        );
        assert!(
            extract_touched_file_paths("shell", &serde_json::json!({ "command": "ls" })).is_empty()
        );
    }
}
