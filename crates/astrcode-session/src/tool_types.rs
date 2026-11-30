//! Agent 工具调用的数据类型定义。
//!
//! 包含工具调用从 LLM 流式响应中积累、预处理、到最终执行各阶段的类型。

use std::collections::BTreeMap;

use astrcode_core::{
    permission::ApprovalSource,
    tool::{ExecutionMode, ToolDefinition, ToolExecutionResult, ToolResult, access::ToolPlan},
};

use super::turn_publish::TurnEvents;
use crate::turn_stages::TurnState;

/// Provider stream 中解析出的工具调用草稿，参数可能仍是逐段拼接的原始 JSON 字符串。
#[derive(Debug)]
pub(crate) struct StreamedToolCall {
    pub(crate) call_id: String,
    pub(crate) provider_call_id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

#[derive(Clone)]
pub(crate) struct PreparedToolInvocation {
    pub(crate) index: usize,
    pub(crate) call_id: String,
    pub(crate) provider_call_id: String,
    pub(crate) name: String,
    pub(crate) tool_input: serde_json::Value,
    pub(crate) raw_arguments: String,
    pub(crate) plan: ToolPlan,
    pub(crate) mode: ExecutionMode,
    pub(crate) discovery_gate: Option<String>,
    pub(crate) disposition: PreparedToolDisposition,
}

/// 一个 agent step 中已完成预处理、待执行的工具调用集合（prepare 阶段的纯数据产物）。
///
/// `calls` 保持 provider 原始顺序。该批次被 `execute_and_commit` 消费后即失效。
pub(crate) struct ToolBatch {
    pub(crate) calls: Vec<PreparedToolInvocation>,
}

/// 执行阶段的批次包装：批数据 + 执行所需的运行期依赖。
///
/// 与 [`ToolBatch`] 的区别：`ToolBatch` 只承载数据，`ExecuteToolBatch` 额外附加
/// 工具定义、turn 状态与事件发布器，生命周期仅限单次 `execute_and_commit` 调用。
pub(crate) struct ExecuteToolBatch<'a> {
    pub(crate) batch: ToolBatch,
    pub(crate) tools: std::sync::Arc<[ToolDefinition]>,
    pub(crate) state: &'a mut TurnState,
    pub(crate) publisher: std::sync::Arc<TurnEvents>,
}

#[derive(Clone)]
pub(crate) enum PreparedToolDisposition {
    Execute,
    Rejected {
        error: String,
    },
    /// 同 step 内与先前调用相同 `(toolName, args)`，复用 Primary 的最终结果。
    ReuseSameStep,
    /// 所有尚未被会话记忆消解的审批条件，按声明顺序逐项确认。
    AwaitApprovals(Vec<PreparedToolApproval>),
}

#[derive(Clone)]
pub(crate) struct PreparedToolApproval {
    pub(crate) prompt: String,
    pub(crate) rule_key: Option<String>,
    pub(crate) source: ApprovalSource,
}

/// 一次工具调用在 session 编排层的终态。
///
/// `Completed` 包含工具正常返回的结果，结果本身仍可为业务错误；`Failed`
/// 表示执行或编排失败；`Cancelled` 只表示显式取消。
#[derive(Clone, Debug)]
pub(crate) enum ToolExecutionOutcome {
    Completed(ToolResultCommit),
    Failed {
        error: String,
        metadata: BTreeMap<String, serde_json::Value>,
        duration_ms: Option<u64>,
    },
    Cancelled {
        reason: String,
        duration_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolResultArtifactState {
    Inline,
    Persisted,
}

/// Session-private commit state kept outside the wire-facing [`ToolResult`].
#[derive(Clone, Debug)]
pub(crate) struct ToolResultCommit {
    result: ToolResult,
    pub(crate) discovered_tool_names: Vec<String>,
    artifact_state: ToolResultArtifactState,
}

impl ToolResultCommit {
    #[cfg(test)]
    pub(crate) fn completed(result: ToolResult) -> Self {
        Self {
            result,
            discovered_tool_names: Vec::new(),
            artifact_state: ToolResultArtifactState::Inline,
        }
    }

    pub(crate) fn from_execution_result(result: ToolExecutionResult) -> Self {
        let (result, discovered_tool_names) = result.into_parts();
        Self {
            result,
            discovered_tool_names,
            artifact_state: ToolResultArtifactState::Inline,
        }
    }

    pub(crate) fn result(&self) -> &ToolResult {
        &self.result
    }

    pub(crate) fn artifact_state(&self) -> ToolResultArtifactState {
        self.artifact_state
    }

    pub(crate) fn normalize_missing_error_text(&mut self) {
        if self.result.is_error && self.result.error.is_none() {
            self.result.error = Some(self.result.content.clone());
        }
    }

    pub(crate) fn replace_content(&mut self, content: String) {
        if self.artifact_state == ToolResultArtifactState::Persisted {
            self.result.metadata.remove("artifactBytes");
            self.result.metadata.remove("artifactId");
        }
        let error = self.result.is_error.then(|| content.clone());
        self.result.content = content;
        self.result.error = error;
        self.artifact_state = ToolResultArtifactState::Inline;
    }

    pub(crate) fn block_by_hook(&mut self, reason: String) {
        if self.artifact_state == ToolResultArtifactState::Persisted {
            self.result.metadata.remove("artifactBytes");
            self.result.metadata.remove("artifactId");
        }
        self.result.content = format!("Tool result blocked by hook: {reason}");
        self.result.is_error = true;
        self.result.error = Some(reason);
        self.discovered_tool_names.clear();
        self.artifact_state = ToolResultArtifactState::Inline;
    }

    pub(crate) fn take_content_for_persistence(&mut self) -> String {
        std::mem::take(&mut self.result.content)
    }

    pub(crate) fn mark_persisted(
        &mut self,
        reference: &astrcode_storage::ToolResultArtifactRef,
        summary: String,
    ) {
        let metadata = &mut self.result.metadata;
        metadata.insert("artifactBytes".into(), serde_json::json!(reference.bytes));
        metadata.insert(
            "artifactId".into(),
            serde_json::json!(&reference.artifact_id),
        );
        if self.result.is_error {
            self.result.error = Some(summary.clone());
        }
        self.result.content = summary;
        self.artifact_state = ToolResultArtifactState::Persisted;
    }
}

impl std::ops::Deref for ToolResultCommit {
    type Target = ToolResult;

    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

impl ToolExecutionOutcome {
    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self::Failed {
            error: error.into(),
            metadata: BTreeMap::new(),
            duration_ms: None,
        }
    }

    pub(crate) fn cancelled(reason: impl Into<String>, duration_ms: Option<u64>) -> Self {
        Self::Cancelled {
            reason: reason.into(),
            duration_ms,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ExecutableToolInvocation {
    pub(crate) index: usize,
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) tool_input: serde_json::Value,
    pub(crate) plan: ToolPlan,
}

impl PreparedToolInvocation {
    pub(crate) fn to_executable(&self) -> ExecutableToolInvocation {
        ExecutableToolInvocation {
            index: self.index,
            call_id: self.call_id.clone(),
            name: self.name.clone(),
            tool_input: self.tool_input.clone(),
            plan: self.plan.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use astrcode_storage::ToolResultArtifactRef;

    use super::*;
    use crate::tool_results::{TOOL_RESULT_INLINE_LIMIT_BYTES, should_auto_persist_tool_result};

    #[test]
    fn replace_content_resets_persisted_artifact_state_to_inline() {
        let mut commit = ToolResultCommit::completed(ToolResult::success("initial"));
        commit.mark_persisted(
            &ToolResultArtifactRef {
                artifact_id: "artifact-1".into(),
                bytes: 128 * 1024,
            },
            "persisted summary".into(),
        );
        assert_eq!(commit.artifact_state(), ToolResultArtifactState::Persisted);
        assert!(commit.metadata.contains_key("artifactId"));

        let rewritten = "x".repeat(TOOL_RESULT_INLINE_LIMIT_BYTES + 64);
        commit.replace_content(rewritten.clone());

        assert_eq!(commit.artifact_state(), ToolResultArtifactState::Inline);
        assert_eq!(commit.content, rewritten);
        assert!(!commit.metadata.contains_key("artifactId"));
        assert!(!commit.metadata.contains_key("artifactBytes"));
        assert!(should_auto_persist_tool_result(commit.result()));
    }
}
