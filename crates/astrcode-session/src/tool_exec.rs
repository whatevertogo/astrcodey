//! 工具调用执行实现。

use std::{sync::Arc, time::Instant};

use astrcode_core::{
    runtime_ports::SessionSandboxProvider,
    sandbox::{SANDBOX_DENIED_PREFIX, SandboxPolicy, SandboxSettings},
    tool::{
        FileObservation, FileObservationStore, ToolCapabilities, ToolDefinition, ToolError,
        ToolExecutionContext, ToolResultArtifactReader, access::ResourceLease,
    },
    types::TurnId,
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{
    deferred_tools::{suggest_tool_alias, tool_is_visible},
    session::Session,
    session_runtime_services::RuntimeGenerationView,
    tool_registry::ToolRegistry,
    tool_types::{ExecutableToolInvocation, ToolExecutionOutcome, ToolResultCommit},
};

// ─── Runtime context types ──────────────────────────────────────────────

/// Turn 级工具上下文：hook 共享字段 + session 基础设施能力。
#[derive(Clone)]
pub(crate) struct TurnToolContext {
    pub shared: crate::turn_context::SharedTurnContext,
    pub capabilities: ToolRuntimeCapabilities,
}

impl TurnToolContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_turn(
        session: &Session,
        runtime_generation: &RuntimeGenerationView,
        working_dir: String,
        llm_provider: Arc<dyn astrcode_core::llm::LlmProvider>,
        model_selection: astrcode_core::config::ModelSelection,
        turn_id: TurnId,
        tool_selection: astrcode_core::tool::SessionToolSelection,
        session_store_dir: Option<std::path::PathBuf>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let effective = runtime_generation.effective();
        let approval_history = session.runtime().approval_history();
        let permission_chain = runtime_generation.permission_chain();
        let shared = crate::turn_context::SharedTurnContext {
            session_id: session.id().clone(),
            turn_id,
            working_dir,
            model_selection,
            llm_provider,
            session_store_dir,
            turn_event_sender: None,
            approval_mode: effective.agent.approval_mode,
            tool_selection,
            permission_chain,
            approval_history,
            cancellation_token,
        };
        let capabilities = ToolRuntimeCapabilities::from_session(session, effective);
        Self {
            shared,
            capabilities,
        }
    }
}

/// 会话级工具运行时能力，从 [`TurnToolContext`] 透传到 [`ToolExecutionContext`]。
#[derive(Clone)]
pub(crate) struct ToolRuntimeCapabilities {
    /// 文件观察存储，用于 read/edit 协作的 read-before-edit 守卫。
    pub file_observation_store: Option<Arc<dyn FileObservationStore>>,
    /// 会话原子操作能力，供 agent 工具使用。
    pub session_ops: Option<Arc<dyn astrcode_core::tool::SessionOperations>>,
    /// 当前运行代的全局沙箱配置。
    pub sandbox_settings: SandboxSettings,
    /// 会话级沙箱覆写提供者（允许会话内动态调整沙箱策略）。
    pub sandbox_provider: Arc<dyn SessionSandboxProvider>,
}

impl ToolRuntimeCapabilities {
    fn from_session(session: &Session, effective: &astrcode_core::config::EffectiveConfig) -> Self {
        Self {
            file_observation_store: Some(session.runtime.file_observation_store()),
            session_ops: session.runtime_services().session_ops(),
            sandbox_settings: effective.sandbox.clone(),
            sandbox_provider: session.runtime_services().sandbox_provider(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ToolCallRuntimeContext {
    pub turn: TurnToolContext,
    pub tools: Arc<[ToolDefinition]>,
    pub tool_result_reader: Option<Arc<dyn ToolResultArtifactReader>>,
}

fn tool_failure_outcome(
    tool_name: &str,
    err: ToolError,
    visible_tools: &[ToolDefinition],
    duration: std::time::Duration,
) -> ToolExecutionOutcome {
    use astrcode_core::tool::tool_metadata;

    let (message, suggestion): (String, String) = match &err {
        ToolError::NotFound(name) => {
            if let Some(alias) = suggest_tool_alias(name)
                && tool_is_visible(visible_tools, alias)
            {
                (
                    format!("Tool `{name}` not found."),
                    format!("Use `{alias}` instead (exact name from the provider tool list)."),
                )
            } else if name.starts_with("mcp__") {
                (
                    format!("Tool `{name}` not found."),
                    "Call `tool_search_tool` first to load the MCP tool into the active tool \
                     list, then retry with the exact `mcp__...` name and schema."
                        .to_string(),
                )
            } else {
                (
                    format!("Tool `{name}` not found."),
                    "Use an exact tool name from the provider tool list. Match file paths with \
                     `glob` (`pattern` arg) and search contents with `grep`. For external MCP \
                     tools, call `tool_search_tool` first."
                        .to_string(),
                )
            }
        },
        ToolError::InvalidArguments(detail) => (
            format!("Invalid arguments for `{tool_name}`: {detail}"),
            "Re-read the parameter schema and retry with corrected arguments. Do not retry with \
             the same arguments."
                .to_string(),
        ),
        ToolError::Execution(detail) if detail.contains(SANDBOX_DENIED_PREFIX) => (
            format!("`{tool_name}` failed: {detail}"),
            "Adjust arguments to stay within the sandbox boundary, or ask the user to relax the \
             session sandbox policy."
                .to_string(),
        ),
        ToolError::Execution(detail) => (
            format!("`{tool_name}` failed: {detail}"),
            "Inspect the error above. Adjust arguments or pick a different approach. Do not retry \
             the identical call."
                .to_string(),
        ),
        ToolError::Blocked { reason } => (
            format!("`{tool_name}` was blocked: {reason}"),
            "A hook policy prevented this. Read the reason and adjust your approach instead of \
             retrying."
                .to_string(),
        ),
        ToolError::Timeout(ms) => (
            format!("`{tool_name}` timed out after {ms}ms."),
            "Retry with a smaller scope or a longer timeout if the command legitimately needs \
             more time."
                .to_string(),
        ),
    };

    // suggestion 拼接进 content,LLM 才能看到——单独放进 metadata 不会进 prompt。
    let llm_visible = format!("{message}\nSuggestion: {suggestion}");

    let mut metadata = tool_metadata([
        ("toolName", serde_json::json!(tool_name)),
        ("suggestion", serde_json::json!(suggestion)),
    ]);
    if let ToolError::Timeout(ms) = &err {
        metadata.insert("timeoutMs".into(), serde_json::json!(ms));
    }
    if let ToolError::Execution(detail) = &err
        && detail.contains(SANDBOX_DENIED_PREFIX)
    {
        metadata.insert("sandboxDenied".into(), serde_json::json!(true));
    }

    ToolExecutionOutcome::Failed {
        error: llm_visible,
        metadata,
        duration_ms: Some(duration.as_millis() as u64),
    }
}

fn tool_capabilities_from_runtime(
    turn: &TurnToolContext,
    tools: Arc<[astrcode_core::tool::ToolDefinition]>,
    tool_result_reader: Option<Arc<dyn ToolResultArtifactReader>>,
) -> ToolCapabilities {
    use astrcode_core::tool::{
        ToolFileServices, ToolHostServices, ToolModelAccess, ToolSessionControl, ToolSessionPaths,
    };

    let capabilities = &turn.capabilities;
    let model_id = (!turn.shared.model_selection.model.is_empty())
        .then(|| turn.shared.model_selection.model.clone());
    ToolCapabilities {
        models: ToolModelAccess { model_id },
        paths: ToolSessionPaths {
            store_dir: turn.shared.session_store_dir.clone(),
        },
        session: ToolSessionControl {
            ops: capabilities.session_ops.clone(),
        },
        files: ToolFileServices {
            observation_store: capabilities.file_observation_store.clone(),
        },
        host: ToolHostServices {
            llm_provider: Some(Arc::clone(&turn.shared.llm_provider)),
            result_reader: tool_result_reader,
            available_tools: Some(tools),
        },
    }
}

/// 执行单个工具调用并保留完成、失败、取消三种终态。
#[cfg(test)]
pub(crate) async fn execute_tool_call(
    tool_registry: Arc<ToolRegistry>,
    runtime: ToolCallRuntimeContext,
    call: ExecutableToolInvocation,
) -> (usize, ToolExecutionOutcome) {
    execute_tool_call_with_sandbox(tool_registry, runtime, call, None).await
}

/// 执行单个工具调用，允许在交互式沙箱提权通过后传入单次覆写的 [`SandboxPolicy`]。
pub(crate) async fn execute_tool_call_with_sandbox(
    tool_registry: Arc<ToolRegistry>,
    runtime: ToolCallRuntimeContext,
    call: ExecutableToolInvocation,
    explicit_sandbox: Option<SandboxPolicy>,
) -> (usize, ToolExecutionOutcome) {
    let cancellation_token = runtime.turn.shared.cancellation_token.clone();
    if cancellation_token.is_cancelled() {
        return (
            call.index,
            ToolExecutionOutcome::cancelled("tool execution cancelled", Some(0)),
        );
    }

    let started_at = Instant::now();
    let ExecutableToolInvocation {
        index,
        call_id,
        name: tool_name,
        tool_input,
        plan,
    } = call;
    let ToolCallRuntimeContext {
        turn,
        tools,
        tool_result_reader,
    } = runtime;
    let capabilities =
        tool_capabilities_from_runtime(&turn, Arc::clone(&tools), tool_result_reader);
    let sandbox_policy = explicit_sandbox.unwrap_or_else(|| {
        let sandbox_override = turn
            .capabilities
            .sandbox_provider
            .sandbox_override(turn.shared.session_id.as_str());
        SandboxPolicy::resolve(
            &turn.capabilities.sandbox_settings,
            &turn.shared.working_dir,
            sandbox_override.as_ref(),
        )
    });
    let tool_ctx = ToolExecutionContext::new(
        turn.shared.session_id.clone(),
        turn.shared.working_dir.clone(),
        Some(call_id.clone()),
        turn.shared.turn_event_tx(),
        capabilities,
    )
    .with_resource_lease(ResourceLease::with_sandbox(&plan, sandbox_policy))
    .with_cancellation(cancellation_token.clone())
    .with_turn_id(turn.shared.turn_id.clone());

    let outcome = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => ToolExecutionOutcome::cancelled(
            "tool execution cancelled",
            Some(started_at.elapsed().as_millis() as u64),
        ),
        result = async {
            if let Some(sender) = &turn.shared.turn_event_sender {
                sender.emit_live(
                    astrcode_core::event::LiveEventPayload::ToolExecutionStarted {
                        call_id: call_id.clone().into(),
                        tool_name: tool_name.clone(),
                    },
                );
            }
            tool_registry.execute(&tool_name, tool_input, &tool_ctx).await
        } => {
            match result {
                Ok(mut result) => {
                    result.result_mut().duration_ms =
                        Some(started_at.elapsed().as_millis() as u64);
                    ToolExecutionOutcome::Completed(ToolResultCommit::from_execution_result(result))
                },
                Err(error) => {
                    tool_failure_outcome(&tool_name, error, &tools, started_at.elapsed())
                },
            }
        },
    };
    drop(tool_ctx);
    if let Some(sender) = turn.shared.turn_event_sender.as_ref()
        && let Err(error) = sender.flush().await
    {
        // flush 只确认本调用入队的 live 事件已处理完毕，失败不代表工具结果丢失；
        // 用 ingress 错误覆盖 outcome 会把成功的工具执行伪装成失败。
        tracing::warn!(
            tool_name,
            call_id,
            error = %error,
            "failed to flush tool events after execution; keeping tool outcome"
        );
    }

    match &outcome {
        ToolExecutionOutcome::Completed(result) if result.is_error => {
            tracing::warn!(
                tool_name,
                call_id,
                duration_ms = result.duration_ms.unwrap_or_default(),
                error = result.error.as_deref().unwrap_or("unknown error"),
                "tool execution completed with error result"
            );
        },
        ToolExecutionOutcome::Completed(result) => {
            tracing::debug!(
                tool_name,
                call_id,
                duration_ms = result.duration_ms.unwrap_or_default(),
                "tool execution completed"
            );
        },
        ToolExecutionOutcome::Failed {
            error, duration_ms, ..
        } => {
            tracing::warn!(
                tool_name,
                call_id,
                duration_ms = duration_ms.unwrap_or_default(),
                error,
                "tool execution failed"
            );
        },
        ToolExecutionOutcome::Cancelled {
            reason,
            duration_ms,
        } => {
            tracing::debug!(
                tool_name,
                call_id,
                duration_ms = duration_ms.unwrap_or_default(),
                reason,
                "tool execution cancelled"
            );
        },
    }

    (index, outcome)
}

// ─── File observation store ──────────────────────────────────────────────────

/// 进程内文件观察存储，用于 read/edit 工具的 read-before-edit 守卫。
///
/// 以规范化路径为 key 记录最近一次 `read` 或成功 `edit` 后的文件快照。
/// 生命周期与 session 一致（由 `SessionRuntimeState` 持有）。
#[derive(Default)]
pub(crate) struct InMemoryFileObservationStore {
    observations: Mutex<std::collections::HashMap<String, FileObservation>>,
}

impl FileObservationStore for InMemoryFileObservationStore {
    fn remember(&self, observation: FileObservation) {
        let mut map = self.observations.lock();
        map.insert(observation.path.clone(), observation);
    }

    fn load(&self, path: &str) -> Option<FileObservation> {
        let map = self.observations.lock();
        map.get(path).cloned()
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        llm::testing::NeverLlm,
        permission::ApprovalMode,
        tool::{SessionToolSelection, Tool, ToolError, ToolOrigin, ToolResult},
        types::SessionId,
    };

    use super::*;
    use crate::{
        permission::{ApprovalHistoryStore, PermissionChain},
        turn_context::SharedTurnContext,
    };

    #[derive(Debug, PartialEq, Eq)]
    struct CapturedContext {
        session_id: String,
        turn_id: String,
        tool_call_id: String,
        working_dir: String,
    }

    struct ContextCaptureTool(Arc<Mutex<Option<CapturedContext>>>);

    #[async_trait::async_trait]
    impl Tool for ContextCaptureTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "capture_context".into(),
                description: String::new(),
                parameters: serde_json::json!({ "type": "object" }),
                strict: false,
                origin: ToolOrigin::Extension,
            }
        }

        async fn plan(
            &self,
            _arguments: &serde_json::Value,
            _ctx: &astrcode_core::tool::ToolPlanningContext,
        ) -> Result<astrcode_core::tool::access::ToolPlan, ToolError> {
            Ok(astrcode_core::tool::access::ToolPlan::default())
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            ctx: &ToolExecutionContext,
        ) -> Result<astrcode_core::tool::ToolExecutionResult, ToolError> {
            *self.0.lock() = Some(CapturedContext {
                session_id: ctx.scope.session_id.to_string(),
                turn_id: ctx.turn_id().expect("turn attribution").to_string(),
                tool_call_id: ctx
                    .scope
                    .tool_call_id
                    .clone()
                    .expect("tool call attribution"),
                working_dir: ctx.scope.working_dir.clone(),
            });
            Ok(ToolResult::success("captured").into())
        }
    }

    #[tokio::test]
    async fn turn_tool_context_reaches_tool_execution_context() {
        let captured = Arc::new(Mutex::new(None));
        let tool = Arc::new(ContextCaptureTool(Arc::clone(&captured)));
        let definition = tool.definition();
        let mut registry = ToolRegistry::new();
        registry.register(tool).expect("register capture tool");
        let runtime = ToolCallRuntimeContext {
            turn: TurnToolContext {
                shared: SharedTurnContext {
                    session_id: SessionId::new("session-source"),
                    turn_id: TurnId::new("turn-source"),
                    working_dir: "/workspace".into(),
                    model_selection: astrcode_core::config::ModelSelection::simple("model"),
                    llm_provider: Arc::new(NeverLlm::new("test does not call the LLM")),
                    session_store_dir: None,
                    turn_event_sender: None,
                    approval_mode: ApprovalMode::default(),
                    tool_selection: SessionToolSelection::default(),
                    permission_chain: Arc::new(PermissionChain::new(Vec::new())),
                    approval_history: Arc::new(ApprovalHistoryStore::default()),
                    cancellation_token: CancellationToken::new(),
                },
                capabilities: ToolRuntimeCapabilities {
                    file_observation_store: None,
                    session_ops: None,
                    sandbox_settings: SandboxSettings::default(),
                    sandbox_provider: Arc::new(astrcode_core::runtime_ports::NoopRuntimePorts),
                },
            },
            tools: Arc::from([definition]),
            tool_result_reader: None,
        };

        let (index, outcome) = execute_tool_call(
            Arc::new(registry),
            runtime,
            ExecutableToolInvocation {
                index: 7,
                call_id: "call-source".into(),
                name: "capture_context".into(),
                tool_input: serde_json::json!({}),
                plan: astrcode_core::tool::access::ToolPlan::default(),
            },
        )
        .await;

        assert_eq!(index, 7);
        assert!(matches!(outcome, ToolExecutionOutcome::Completed(_)));
        assert_eq!(
            captured.lock().as_ref(),
            Some(&CapturedContext {
                session_id: "session-source".into(),
                turn_id: "turn-source".into(),
                tool_call_id: "call-source".into(),
                working_dir: "/workspace".into(),
            })
        );
    }

    #[tokio::test]
    async fn execute_tool_call_applies_session_sandbox_override_to_resource_lease() {
        use astrcode_core::sandbox::{NetworkPolicy, SandboxMode, SandboxPolicyOverride};

        struct FixedOverrideProvider;
        impl SessionSandboxProvider for FixedOverrideProvider {
            fn sandbox_override(&self, session_id: &str) -> Option<SandboxPolicyOverride> {
                (session_id == "session-override").then_some(SandboxPolicyOverride {
                    mode: Some(SandboxMode::ReadOnly),
                    network: Some(NetworkPolicy::Unrestricted),
                    ..Default::default()
                })
            }
        }

        struct SandboxCaptureTool(Arc<Mutex<Option<(SandboxMode, NetworkPolicy)>>>);
        #[async_trait::async_trait]
        impl astrcode_core::tool::Tool for SandboxCaptureTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "capture_sandbox".into(),
                    description: "capture sandbox".into(),
                    parameters: serde_json::json!({"type": "object"}),
                    strict: false,
                    origin: ToolOrigin::Bundled,
                }
            }

            async fn plan(
                &self,
                _arguments: &serde_json::Value,
                _ctx: &astrcode_core::tool::ToolPlanningContext,
            ) -> Result<astrcode_core::tool::access::ToolPlan, ToolError> {
                Ok(astrcode_core::tool::access::ToolPlan::default())
            }

            async fn execute(
                &self,
                _arguments: serde_json::Value,
                ctx: &ToolExecutionContext,
            ) -> Result<astrcode_core::tool::ToolExecutionResult, ToolError> {
                let policy = ctx
                    .resource_lease()
                    .expect("resource lease attached")
                    .sandbox();
                *self.0.lock() = Some((policy.mode, policy.network));
                Ok(ToolResult::success("ok").into())
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let tool = Arc::new(SandboxCaptureTool(Arc::clone(&captured)));
        let definition = tool.definition();
        let mut registry = ToolRegistry::new();
        registry.register(tool).unwrap();
        let runtime = ToolCallRuntimeContext {
            turn: TurnToolContext {
                shared: SharedTurnContext {
                    session_id: SessionId::new("session-override"),
                    turn_id: TurnId::new("turn-1"),
                    working_dir: "/workspace".into(),
                    model_selection: astrcode_core::config::ModelSelection::simple("model"),
                    llm_provider: Arc::new(NeverLlm::new("unused")),
                    session_store_dir: None,
                    turn_event_sender: None,
                    approval_mode: ApprovalMode::default(),
                    tool_selection: SessionToolSelection::default(),
                    permission_chain: Arc::new(PermissionChain::new(Vec::new())),
                    approval_history: Arc::new(ApprovalHistoryStore::default()),
                    cancellation_token: CancellationToken::new(),
                },
                capabilities: ToolRuntimeCapabilities {
                    file_observation_store: None,
                    session_ops: None,
                    sandbox_settings: SandboxSettings::default(),
                    sandbox_provider: Arc::new(FixedOverrideProvider),
                },
            },
            tools: Arc::from([definition]),
            tool_result_reader: None,
        };

        let (_, outcome) = execute_tool_call(
            Arc::new(registry),
            runtime,
            ExecutableToolInvocation {
                index: 0,
                call_id: "call-1".into(),
                name: "capture_sandbox".into(),
                tool_input: serde_json::json!({}),
                plan: astrcode_core::tool::access::ToolPlan::default(),
            },
        )
        .await;
        assert!(matches!(outcome, ToolExecutionOutcome::Completed(_)));
        assert_eq!(
            *captured.lock(),
            Some((SandboxMode::ReadOnly, NetworkPolicy::Unrestricted))
        );
    }

    #[test]
    fn tool_failures_preserve_guidance_and_metadata() {
        let visible_tools = [ToolDefinition {
            name: "glob".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }];
        let cases: [(&str, ToolError, &[&str], Option<u64>); 4] = [
            (
                "my_tool",
                ToolError::NotFound("missing".into()),
                &["missing", "Suggestion"],
                None,
            ),
            ("find", ToolError::NotFound("find".into()), &["glob"], None),
            ("shell", ToolError::Timeout(5000), &["5000ms"], Some(5000)),
            (
                "shell",
                ToolError::Blocked {
                    reason: "policy reason".into(),
                },
                &["blocked", "policy reason"],
                None,
            ),
        ];

        for (tool_name, tool_error, expected_fragments, expected_timeout_ms) in cases {
            let outcome = tool_failure_outcome(
                tool_name,
                tool_error,
                &visible_tools,
                std::time::Duration::from_millis(50),
            );
            let ToolExecutionOutcome::Failed {
                error, metadata, ..
            } = outcome
            else {
                panic!("tool errors must produce a failed outcome");
            };
            for fragment in expected_fragments {
                assert!(
                    error.contains(fragment),
                    "expected {error:?} to contain {fragment:?}"
                );
            }
            assert_eq!(
                metadata
                    .get("timeoutMs")
                    .and_then(serde_json::Value::as_u64),
                expected_timeout_ms
            );
        }

        // Hidden aliases (e.g., `write` absent from `visible_tools`) must not be suggested.
        let hidden_outcome = tool_failure_outcome(
            "write_file",
            ToolError::NotFound("write_file".into()),
            &visible_tools,
            std::time::Duration::from_millis(10),
        );
        let ToolExecutionOutcome::Failed { error, .. } = hidden_outcome else {
            panic!("expected failed outcome");
        };
        assert!(
            !error.contains("Use `write` instead"),
            "must not suggest hidden alias `write`: {error}"
        );
    }
}
