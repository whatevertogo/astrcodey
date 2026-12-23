//! Tool execution pipeline — preparation, execution, commit, and persistence.

mod commit;
mod events;
mod execute;
mod prepare;

use std::sync::Arc;

use astrcode_core::{
    runtime_ports::TurnHooks,
    tool::{ToolDefinition, ToolResultArtifactReader},
};
use tokio_util::sync::CancellationToken;

use crate::{
    session::Session,
    tool_exec::{ToolCallRuntimeContext, TurnToolContext},
    tool_registry::ToolRegistry,
    turn_context::SharedTurnContext,
};

pub(crate) struct ToolCalls {
    turn: TurnToolContext,
    tool_registry: Arc<ToolRegistry>,
    extension_runner: Arc<dyn TurnHooks>,
    session: Session,
    tool_result_reader: Arc<dyn ToolResultArtifactReader>,
    max_parallel_tool_calls: usize,
}

impl ToolCalls {
    pub(crate) fn new(
        turn: TurnToolContext,
        tool_registry: Arc<ToolRegistry>,
        extension_runner: Arc<dyn TurnHooks>,
        session: Session,
        max_parallel_tool_calls: usize,
    ) -> Self {
        let tool_result_reader: Arc<dyn ToolResultArtifactReader> = Arc::new(session.clone());
        Self {
            turn,
            tool_registry,
            extension_runner,
            session,
            tool_result_reader,
            max_parallel_tool_calls: max_parallel_tool_calls.max(1),
        }
    }

    pub(crate) fn list_tool_snapshots(&self) -> Vec<crate::deferred_tools::ToolSnapshot> {
        self.tool_registry.list_tool_snapshots()
    }

    pub(crate) fn shared(&self) -> &SharedTurnContext {
        &self.turn.shared
    }

    pub(crate) fn shared_mut(&mut self) -> &mut SharedTurnContext {
        &mut self.turn.shared
    }

    pub(crate) fn cancellation_token(&self) -> &CancellationToken {
        &self.turn.shared.cancellation_token
    }

    pub(crate) fn max_parallel_tool_calls(&self) -> usize {
        self.max_parallel_tool_calls
    }

    /// 构建工具调用的运行时上下文。
    pub(crate) fn make_runtime_context(
        &self,
        tools: Arc<[ToolDefinition]>,
    ) -> ToolCallRuntimeContext {
        ToolCallRuntimeContext {
            turn: self.turn.clone(),
            tools,
            tool_result_reader: Some(Arc::clone(&self.tool_result_reader)),
        }
    }

    /// 解析当前会话生效的沙箱策略（合并全局配置与会话级动态覆写）。
    pub(crate) fn resolve_sandbox_policy(&self) -> astrcode_core::sandbox::SandboxPolicy {
        let sandbox_override = self
            .turn
            .capabilities
            .sandbox_provider
            .sandbox_override(self.turn.shared.session_id.as_str());
        astrcode_core::sandbox::SandboxPolicy::resolve(
            &self.turn.capabilities.sandbox_settings,
            &self.turn.shared.working_dir,
            sandbox_override.as_ref(),
        )
    }
}
