use std::{path::Path, sync::Arc};

use astrcode_core::{
    event::TurnCompletionReason,
    hooks::{HookInput, PreToolUseAdmission, PreToolUsePayload},
    permission::ApprovalSource,
    sandbox::EscalationPolicy,
    tool::{ExecutionMode, ToolDefinition, ToolError, ToolPlanningContext, access::ToolPlan},
};

const SANDBOX_PERMISSIONS_ARG: &str = "sandboxPermissions";
const SANDBOX_PERMISSIONS_REQUIRE_ESCALATED: &str = "require_escalated";
const SANDBOX_JUSTIFICATION_ARG: &str = "justification";

use super::{ToolCalls, events::declare_tool_batch};
use crate::{
    deferred_tools::{tool_is_visible, unavailable_tool_guidance},
    permission::{PermissionContext, PermissionResolution, RequirementMemoryDecision},
    tool_deduplicator::{SameStepCheck, ToolCallDeduplicator},
    tool_types::{
        PreparedToolApproval, PreparedToolDisposition, PreparedToolInvocation, StreamedToolCall,
    },
    turn_context::TurnError,
    turn_publish::TurnEvents,
    turn_stages::TurnState,
};

impl ToolCalls {
    /// 准备单个工具调用：JSON 解析、可见性检查、参数规范化、只读并行去重、资源规划、PreToolUse
    /// 与权限链。
    async fn prepare_single_tool_call(
        &self,
        tc: &StreamedToolCall,
        index: usize,
        tools: &Arc<[ToolDefinition]>,
        deduplicator: &mut ToolCallDeduplicator,
        response_finish_reason: Option<TurnCompletionReason>,
    ) -> Result<PreparedToolInvocation, TurnError> {
        let args = if response_finish_reason == Some(TurnCompletionReason::Length) {
            // 输出因 max_output_tokens 截断时禁止自动补全参数 JSON，防止对 write/edit 等
            // 副作用工具静默写入半截内容。
            match serde_json::from_str(&tc.arguments) {
                Ok(arguments) => arguments,
                Err(error) => return Ok(reject_unparseable_tool_call(tc, index, true, &error)),
            }
        } else {
            match parse_and_repair_executable_json(&tc.arguments, &tc.name) {
                Ok(arguments) => arguments,
                Err(error) => return Ok(reject_unparseable_tool_call(tc, index, false, &error)),
            }
        };

        if !tool_is_visible(tools, &tc.name) {
            let guidance =
                unavailable_tool_guidance(&tc.name, tools, self.tool_registry.contains(&tc.name));
            return Ok(reject_prepared_tool_call(tc, index, args, guidance));
        }

        let mut tool_input = if self
            .extension_runner
            .has_tool_input_transform_hooks(&tc.name)
        {
            let transform_ctx = HookInput::new(
                self.turn.shared.hook_call_context(),
                PreToolUsePayload::new(
                    tc.call_id.clone().into(),
                    tc.name.clone(),
                    args,
                    self.turn.shared.approval_mode,
                    Arc::clone(tools),
                ),
            );
            self.extension_runner
                .transform_tool_input(transform_ctx)
                .await?
        } else {
            args
        };
        let declared_mode = self.tool_registry.execution_mode(&tc.name);

        if let Err(error) = self
            .tool_registry
            .normalize_final_arguments(&tc.name, &mut tool_input)
        {
            return Ok(self.build_prepared_invocation(
                tc,
                index,
                tool_input,
                ToolPlan::default(),
                declared_mode,
                PreparedToolDisposition::Rejected {
                    error: format!("failed to normalize final tool arguments: {error}"),
                },
            ));
        }

        if declared_mode != ExecutionMode::Parallel {
            deduplicator.break_same_step_cache();
        } else if let SameStepCheck::Duplicate { primary_call_id } =
            deduplicator.check_same_step(&tc.call_id, &tc.name, &tool_input)
        {
            // 同 step 仅对幂等并行只读工具复用 Primary 结果，且跳过重复 PreToolUse / plan / 审批，
            // 保证 PreToolUse 与 PostToolUse 严格成对，也不误跳有副作用的串行工具（shell/write
            // 等）。
            return Ok(self.build_prepared_invocation(
                tc,
                index,
                tool_input,
                ToolPlan::default(),
                declared_mode,
                PreparedToolDisposition::ReuseSameStep { primary_call_id },
            ));
        }

        let plan = match self
            .tool_registry
            .plan(
                &tc.name,
                &tool_input,
                &tool_planning_context(
                    &self.turn.shared,
                    &tc.call_id,
                    self.cancellation_token().clone(),
                ),
            )
            .await
        {
            Ok(planned) => planned,
            Err(_) if self.cancellation_token().is_cancelled() => {
                return Err(TurnError::Aborted);
            },
            Err(error) => {
                let message = match error {
                    ToolError::InvalidArguments(_) => error.to_string(),
                    other => format!("failed to plan tool resources: {other}"),
                };
                return Ok(self.build_prepared_invocation(
                    tc,
                    index,
                    tool_input,
                    ToolPlan::default(),
                    declared_mode,
                    PreparedToolDisposition::Rejected { error: message },
                ));
            },
        };

        let sandbox_policy = self.resolve_sandbox_policy();
        let permission_ctx = PermissionContext::new(
            &tc.name,
            &tool_input,
            Path::new(&self.turn.shared.working_dir),
            plan.resources(),
            self.turn.shared.approval_mode,
            Some(&self.turn.shared.tool_selection),
        )
        .with_process_sandbox_enforced(sandbox_policy.enforces_process_sandbox());

        // 静态 `permissions.deny` 与会话工具选择边界必须先于 `PreToolUse` 钩子生效，
        // 避免已被静态拒绝的工具仍触发扩展副作用钩子。
        if let Some(reason) = self
            .turn
            .shared
            .permission_chain
            .check_static_deny(&permission_ctx)
        {
            return Ok(self.build_prepared_invocation(
                tc,
                index,
                tool_input,
                plan,
                declared_mode,
                PreparedToolDisposition::Rejected { error: reason },
            ));
        }

        let mut approvals = Vec::new();
        if self.extension_runner.has_pre_tool_use_hooks(&tc.name) {
            let admission_ctx = HookInput::new(
                self.turn.shared.hook_call_context(),
                PreToolUsePayload::new(
                    tc.call_id.clone().into(),
                    tc.name.clone(),
                    tool_input.clone(),
                    self.turn.shared.approval_mode,
                    Arc::clone(tools),
                )
                .with_planned_resources(plan.resources().to_vec()),
            );
            match self
                .extension_runner
                .emit_pre_tool_use(admission_ctx)
                .await?
            {
                PreToolUseAdmission::Allow => {},
                PreToolUseAdmission::Block { reason } => {
                    return Ok(self.build_prepared_invocation(
                        tc,
                        index,
                        tool_input,
                        plan,
                        declared_mode,
                        PreparedToolDisposition::Rejected {
                            error: format!("Tool execution blocked by hook: {reason}"),
                        },
                    ));
                },
                PreToolUseAdmission::Ask { requirements } => {
                    for requirement in requirements {
                        match self.turn.shared.approval_history.resolve_requirement(
                            requirement.rule_key.as_deref(),
                            self.turn.shared.approval_mode,
                            Some("extension"),
                        ) {
                            RequirementMemoryDecision::Deny { reason } => {
                                return Ok(self.build_prepared_invocation(
                                    tc,
                                    index,
                                    tool_input,
                                    plan,
                                    declared_mode,
                                    PreparedToolDisposition::Rejected { error: reason },
                                ));
                            },
                            RequirementMemoryDecision::Allow => {},
                            RequirementMemoryDecision::Ask => {
                                approvals.push(PreparedToolApproval {
                                    prompt: requirement.prompt,
                                    rule_key: requirement.rule_key,
                                    source: ApprovalSource::Extension,
                                })
                            },
                        }
                    }
                },
            }
        }

        let resolution = self
            .turn
            .shared
            .permission_chain
            .decide_post_hook(&permission_ctx, &self.turn.shared.approval_history);

        // 主动提权（Codex 风格 `sandboxPermissions: "require_escalated"`）：
        // 仅当沙箱处于受限模式且 `escalation == OnRequest` 时允许前置申请以 `FullAccess` 运行。
        let mut escalated_sandbox = false;
        let requested_escalation = tool_input
            .get(SANDBOX_PERMISSIONS_ARG)
            .and_then(serde_json::Value::as_str)
            == Some(SANDBOX_PERMISSIONS_REQUIRE_ESCALATED);
        if requested_escalation
            && sandbox_policy.is_confined()
            && sandbox_policy.escalation == EscalationPolicy::OnRequest
            && !matches!(resolution, PermissionResolution::Deny { .. })
        {
            match self.turn.shared.approval_history.resolve_requirement(
                None,
                self.turn.shared.approval_mode,
                Some("sandbox"),
            ) {
                RequirementMemoryDecision::Deny { reason } => {
                    return Ok(self.build_prepared_invocation(
                        tc,
                        index,
                        tool_input,
                        plan,
                        declared_mode,
                        PreparedToolDisposition::Rejected { error: reason },
                    ));
                },
                RequirementMemoryDecision::Allow => {
                    escalated_sandbox = true;
                },
                RequirementMemoryDecision::Ask => {
                    let justification = tool_input
                        .get(SANDBOX_JUSTIFICATION_ARG)
                        .or_else(|| tool_input.get("intent"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let prompt = match justification {
                        Some(reason) => format!(
                            "Allow `{}` to run outside the `{}` sandbox?\nJustification: {reason}",
                            tc.name, sandbox_policy.mode
                        ),
                        None => format!(
                            "Allow `{}` to run outside the `{}` sandbox (full access for this \
                             call)?",
                            tc.name, sandbox_policy.mode
                        ),
                    };
                    approvals.push(PreparedToolApproval {
                        prompt,
                        rule_key: None,
                        source: ApprovalSource::Sandbox,
                    });
                    escalated_sandbox = true;
                },
            }
        }

        let disposition = compose_permission_resolution(approvals, resolution);
        let mut prepared =
            self.build_prepared_invocation(tc, index, tool_input, plan, declared_mode, disposition);
        if escalated_sandbox {
            prepared.escalated_sandbox = true;
            prepared.mode = ExecutionMode::Sequential;
        }
        Ok(prepared)
    }

    fn build_prepared_invocation(
        &self,
        tc: &StreamedToolCall,
        index: usize,
        tool_input: serde_json::Value,
        plan: ToolPlan,
        declared_mode: ExecutionMode,
        disposition: PreparedToolDisposition,
    ) -> PreparedToolInvocation {
        let mode = match &disposition {
            PreparedToolDisposition::Execute => declared_mode,
            PreparedToolDisposition::Rejected { .. }
            | PreparedToolDisposition::ReuseSameStep { .. }
            | PreparedToolDisposition::AwaitApprovals(_) => ExecutionMode::Sequential,
        };

        PreparedToolInvocation {
            index,
            call_id: tc.call_id.clone(),
            provider_call_id: tc.provider_call_id.clone(),
            name: tc.name.clone(),
            tool_input,
            raw_arguments: tc.arguments.clone(),
            plan,
            mode,
            discovery_gate: self
                .tool_registry
                .find_prompt_metadata(&tc.name)
                .and_then(|metadata| metadata.deferred_discovery_gate),
            disposition,
            escalated_sandbox: false,
        }
    }

    pub(crate) async fn prepare_tool_batch(
        &self,
        tool_calls: &[StreamedToolCall],
        visible_tools: &Arc<[ToolDefinition]>,
        state: &mut TurnState,
        response_finish_reason: Option<TurnCompletionReason>,
    ) -> Result<Vec<PreparedToolInvocation>, TurnError> {
        let mut prepared = Vec::with_capacity(tool_calls.len());

        for (index, tool_call) in tool_calls.iter().enumerate() {
            let prepared_call = self
                .prepare_single_tool_call(
                    tool_call,
                    index,
                    visible_tools,
                    &mut state.tool_deduplicator,
                    response_finish_reason,
                )
                .await?;
            prepared.push(prepared_call);
        }

        Ok(prepared)
    }

    /// Persist provider tool requests after the assistant message has been durably recorded.
    ///
    /// The durable transcript preserves the provider protocol order:
    /// assistant(tool_calls) -> tool requests -> tool results.
    pub(crate) async fn declare_tool_batch(
        &self,
        batch: &[PreparedToolInvocation],
        publisher: &TurnEvents,
    ) -> Result<(), TurnError> {
        declare_tool_batch(publisher, batch).await
    }
}

fn parse_and_repair_executable_json(
    arguments: &str,
    tool_name: &str,
) -> serde_json::Result<serde_json::Value> {
    match serde_json::from_str(arguments) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            tracing::warn!(
                tool = %tool_name,
                arguments_len = arguments.len(),
                "Failed to parse tool call arguments, attempting lossless syntax repair"
            );
            match astrcode_core::tool::parse_executable_tool_arguments(arguments) {
                Ok(value) => {
                    tracing::debug!(tool = %tool_name, "Successfully repaired tool call syntax");
                    Ok(value)
                },
                Err(_) => {
                    tracing::error!(
                        tool = %tool_name,
                        error = %original_error,
                        "Tool call argument repair rejected (malformed or truncated)"
                    );
                    Err(original_error)
                },
            }
        },
    }
}

fn compose_permission_resolution(
    mut approvals: Vec<PreparedToolApproval>,
    resolution: PermissionResolution,
) -> PreparedToolDisposition {
    match resolution {
        PermissionResolution::Allow if approvals.is_empty() => PreparedToolDisposition::Execute,
        PermissionResolution::Allow => PreparedToolDisposition::AwaitApprovals(approvals),
        PermissionResolution::Deny { reason } => {
            PreparedToolDisposition::Rejected { error: reason }
        },
        PermissionResolution::Ask { requirements } => {
            approvals.extend(
                requirements
                    .into_iter()
                    .map(|requirement| PreparedToolApproval {
                        prompt: requirement.prompt,
                        rule_key: requirement.rule_key,
                        source: ApprovalSource::Core,
                    }),
            );
            PreparedToolDisposition::AwaitApprovals(approvals)
        },
    }
}

fn tool_planning_context(
    turn: &crate::turn_context::SharedTurnContext,
    tool_call_id: &str,
    cancellation: tokio_util::sync::CancellationToken,
) -> ToolPlanningContext {
    ToolPlanningContext::new(
        turn.session_id.clone(),
        turn.working_dir.clone(),
        Some(tool_call_id.to_owned()),
    )
    .with_cancellation(cancellation)
    .with_turn_id(turn.turn_id.clone())
}

fn reject_unparseable_tool_call(
    tool_call: &StreamedToolCall,
    index: usize,
    truncated: bool,
    error: &serde_json::Error,
) -> PreparedToolInvocation {
    let message = if truncated {
        format!(
            "tool call arguments were truncated because the model hit the output token limit \
             (finish_reason=length; parse error: {error}). `{}` was NOT executed. Retry with \
             smaller arguments or split the change into smaller edits",
            tool_call.name
        )
    } else {
        format!(
            "tool call arguments are invalid JSON: {error}. Generate a new `{}` call with valid \
             JSON matching its schema",
            tool_call.name
        )
    };
    // `Value::String` keeps the provider output serializable and exact in
    // ToolCallRequested instead of disguising a parse failure as `{}`.
    reject_prepared_tool_call(
        tool_call,
        index,
        serde_json::Value::String(tool_call.arguments.clone()),
        message,
    )
}

fn reject_prepared_tool_call(
    tool_call: &StreamedToolCall,
    index: usize,
    tool_input: serde_json::Value,
    error: String,
) -> PreparedToolInvocation {
    PreparedToolInvocation {
        index,
        call_id: tool_call.call_id.clone(),
        provider_call_id: tool_call.provider_call_id.clone(),
        name: tool_call.name.clone(),
        tool_input,
        raw_arguments: tool_call.arguments.clone(),
        plan: ToolPlan::default(),
        mode: ExecutionMode::Sequential,
        discovery_gate: None,
        disposition: PreparedToolDisposition::Rejected { error },
        escalated_sandbox: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use astrcode_core::{
        hooks::{PreToolUseAdmission, PreToolUseRequirement, RuntimePreToolUseContext},
        runtime_ports::{RuntimePortError, TurnHooks},
        tool::{
            Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionResult, ToolOrigin,
            ToolPlanningContext,
        },
        types::{new_session_id, new_turn_id},
    };
    use astrcode_storage::in_memory::InMemoryEventStore;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        permission::{
            PermissionChain, PermissionContext, PermissionPolicy, PermissionRequirement,
            PolicyDecision,
        },
        session::{Session, SessionCreateParams},
        session_runtime::SessionRuntimeState,
        test_support::test_runtime_services_with_hooks,
        tool_deduplicator::ToolCallDeduplicator,
        tool_exec::TurnToolContext,
        tool_registry::ToolRegistry,
    };

    #[derive(Default)]
    struct PreparationObservations {
        admission: Mutex<Vec<serde_json::Value>>,
        planning: Mutex<Vec<serde_json::Value>>,
        permission: Mutex<Vec<serde_json::Value>>,
    }

    struct CanonicalInputHooks(Arc<PreparationObservations>);

    #[async_trait::async_trait]
    impl TurnHooks for CanonicalInputHooks {
        async fn transform_tool_input(
            &self,
            _ctx: RuntimePreToolUseContext,
        ) -> Result<serde_json::Value, RuntimePortError> {
            Ok(serde_json::json!({"enabled": "true", "optional": null}))
        }

        async fn emit_pre_tool_use(
            &self,
            ctx: RuntimePreToolUseContext,
        ) -> Result<PreToolUseAdmission, RuntimePortError> {
            self.0
                .admission
                .lock()
                .unwrap()
                .push(ctx.tool_input().clone());
            Ok(PreToolUseAdmission::Ask {
                requirements: vec![PreToolUseRequirement {
                    prompt: "extension approval".into(),
                    rule_key: Some("extension:probe:canonical".into()),
                }],
            })
        }
    }

    struct RecordingPlanTool(Arc<PreparationObservations>);

    #[async_trait::async_trait]
    impl Tool for RecordingPlanTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "canonicalProbe".into(),
                description: String::new(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "enabled": {"type": "boolean"},
                        "optional": {"type": "string"}
                    },
                    "required": ["enabled"]
                }),
                strict: true,
                origin: ToolOrigin::Extension,
            }
        }

        async fn plan(
            &self,
            arguments: &serde_json::Value,
            _ctx: &ToolPlanningContext,
        ) -> Result<ToolPlan, ToolError> {
            self.0.planning.lock().unwrap().push(arguments.clone());
            Ok(ToolPlan::default())
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolExecutionResult, ToolError> {
            unreachable!("preparation test does not execute tools")
        }
    }

    struct RecordingPermission(Arc<PreparationObservations>);

    impl PermissionPolicy for RecordingPermission {
        fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
            self.0
                .permission
                .lock()
                .unwrap()
                .push(ctx.tool_input.clone());
            PolicyDecision::Allow
        }
    }

    #[test]
    fn malformed_tool_call_preserves_provider_arguments_and_is_blocked() {
        let raw = r#"{"segments":[{"emotion":"NORMAL","text">"news"}]}"#;
        let tool_call = StreamedToolCall {
            provider_call_id: "call-invalid".to_owned(),
            call_id: "call-invalid".into(),
            name: "interact".into(),
            arguments: raw.into(),
        };
        let error = serde_json::from_str::<serde_json::Value>(raw)
            .expect_err("fixture should be malformed JSON");

        let prepared = reject_unparseable_tool_call(&tool_call, 3, false, &error);

        assert_eq!(prepared.index, 3);
        assert_eq!(prepared.tool_input, serde_json::Value::String(raw.into()));
        assert_eq!(prepared.raw_arguments, raw);
        let PreparedToolDisposition::Rejected { error } = prepared.disposition else {
            panic!("malformed arguments must never be executable");
        };
        assert!(error.contains("invalid JSON"));
        assert!(error.contains("expected `:`"));
    }

    #[tokio::test]
    async fn preparation_uses_one_canonical_input_for_admission_plan_and_permission() {
        let observations = Arc::new(PreparationObservations::default());
        let hooks: Arc<dyn TurnHooks> = Arc::new(CanonicalInputHooks(Arc::clone(&observations)));
        let runtime_services = test_runtime_services_with_hooks(Arc::clone(&hooks));
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let session_id = new_session_id();
        let runtime = Arc::new(SessionRuntimeState::new(session_id, store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: Arc::clone(&runtime_services),
        })
        .await
        .unwrap();
        session
            .runtime()
            .approval_history()
            .ensure_loaded(None)
            .await
            .unwrap();

        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(RecordingPlanTool(Arc::clone(&observations))))
            .unwrap();
        let registry = Arc::new(registry);
        let visible_tools: Arc<[ToolDefinition]> = registry
            .list_tool_snapshots()
            .into_iter()
            .map(|s| s.definition)
            .collect::<Vec<_>>()
            .into();
        let cancellation = CancellationToken::new();
        let state = session.read_model().await.unwrap();
        let (runtime_generation, _) = runtime_services.pin_turn_generation().await.unwrap();
        let (llm, model_selection) = runtime_generation
            .resolve_session_llm(&state.identity)
            .unwrap();
        let mut turn = TurnToolContext::for_turn(
            &session,
            &runtime_generation,
            state.identity.working_dir.clone(),
            llm,
            model_selection,
            new_turn_id(),
            Default::default(),
            None,
            cancellation.clone(),
        );
        turn.shared.permission_chain = Arc::new(PermissionChain::new(vec![Box::new(
            RecordingPermission(Arc::clone(&observations)),
        )]));
        let calls = ToolCalls::new(turn, Arc::clone(&registry), hooks, session, 1);
        let tool_call = StreamedToolCall {
            provider_call_id: "call-canonical".to_owned(),
            call_id: "call-canonical".into(),
            name: "canonicalProbe".into(),
            arguments: serde_json::json!({"provider": "raw"}).to_string(),
        };

        let prepared = calls
            .prepare_single_tool_call(
                &tool_call,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::ToolCalls),
            )
            .await
            .unwrap();

        let canonical = serde_json::json!({"enabled": true});
        assert_eq!(prepared.tool_input, canonical);
        assert_eq!(prepared.raw_arguments, tool_call.arguments);
        assert!(matches!(
            prepared.disposition,
            PreparedToolDisposition::AwaitApprovals(ref approvals)
                if approvals.len() == 1
                    && approvals[0].prompt == "extension approval"
                    && matches!(approvals[0].source, ApprovalSource::Extension)
        ));
        assert_eq!(
            observations.admission.lock().unwrap().as_slice(),
            std::slice::from_ref(&canonical)
        );
        assert_eq!(
            observations.planning.lock().unwrap().as_slice(),
            std::slice::from_ref(&canonical)
        );
        assert_eq!(
            observations.permission.lock().unwrap().as_slice(),
            std::slice::from_ref(&canonical)
        );
    }

    #[test]
    fn extension_and_core_approval_requirements_compose_while_denial_wins() {
        let extension = PreparedToolApproval {
            prompt: "extension gate".into(),
            rule_key: Some("extension:guard:dangerous".into()),
            source: ApprovalSource::Extension,
        };
        let disposition = compose_permission_resolution(
            vec![extension.clone()],
            PermissionResolution::Ask {
                requirements: vec![
                    PermissionRequirement {
                        prompt: "process access".into(),
                        rule_key: Some("process-resource:run_tests".into()),
                    },
                    PermissionRequirement {
                        prompt: "opaque side effect".into(),
                        rule_key: Some("opaque-resource:run_tests".into()),
                    },
                ],
            },
        );
        let PreparedToolDisposition::AwaitApprovals(approvals) = disposition else {
            panic!("independent approval requirements must compose");
        };
        assert_eq!(approvals.len(), 3);
        assert!(matches!(approvals[0].source, ApprovalSource::Extension));
        assert!(matches!(approvals[1].source, ApprovalSource::Core));
        assert!(matches!(approvals[2].source, ApprovalSource::Core));

        assert!(matches!(
            compose_permission_resolution(
                vec![extension],
                PermissionResolution::Deny {
                    reason: "blocked".into(),
                },
            ),
            PreparedToolDisposition::Rejected { error } if error == "blocked"
        ));
    }

    #[tokio::test]
    async fn length_truncated_tool_call_is_never_repaired_or_executed() {
        let observations = Arc::new(PreparationObservations::default());
        let hooks: Arc<dyn TurnHooks> = Arc::new(astrcode_core::runtime_ports::NoopRuntimePorts);
        let runtime_services = test_runtime_services_with_hooks(Arc::clone(&hooks));
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new(new_session_id(), store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: Arc::clone(&runtime_services),
        })
        .await
        .unwrap();
        session
            .runtime()
            .approval_history()
            .ensure_loaded(None)
            .await
            .unwrap();

        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(RecordingPlanTool(Arc::clone(&observations))))
            .unwrap();
        let registry = Arc::new(registry);
        let visible_tools: Arc<[ToolDefinition]> = registry
            .list_tool_snapshots()
            .into_iter()
            .map(|s| s.definition)
            .collect::<Vec<_>>()
            .into();
        let state = session.read_model().await.unwrap();
        let (runtime_generation, _) = runtime_services.pin_turn_generation().await.unwrap();
        let (llm, model_selection) = runtime_generation
            .resolve_session_llm(&state.identity)
            .unwrap();
        let turn = TurnToolContext::for_turn(
            &session,
            &runtime_generation,
            state.identity.working_dir.clone(),
            llm,
            model_selection,
            new_turn_id(),
            Default::default(),
            None,
            CancellationToken::new(),
        );
        let calls = ToolCalls::new(turn, Arc::clone(&registry), hooks, session, 1);

        // 可被旧 `parse_tool_arguments` 补全的截断 JSON，在 finish_reason=length
        // 与普通停止下均不得执行。
        let truncated = StreamedToolCall {
            provider_call_id: "call-trunc".into(),
            call_id: "call-trunc".into(),
            name: "canonicalProbe".into(),
            arguments: r#"{"enabled": true, "optional": "half-written file content"#.into(),
        };

        let on_length = calls
            .prepare_single_tool_call(
                &truncated,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::Length),
            )
            .await
            .unwrap();
        assert!(matches!(
            on_length.disposition,
            PreparedToolDisposition::Rejected { ref error }
                if error.contains("finish_reason=length") && error.contains("NOT executed")
        ));

        let on_tool_calls = calls
            .prepare_single_tool_call(
                &truncated,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::ToolCalls),
            )
            .await
            .unwrap();
        assert!(matches!(
            on_tool_calls.disposition,
            PreparedToolDisposition::Rejected { ref error } if error.contains("invalid JSON")
        ));
        assert!(observations.planning.lock().unwrap().is_empty());

        // finish_reason=length 下语法完整、合法的 JSON 仍允许进入执行链。
        let complete = StreamedToolCall {
            provider_call_id: "call-ok".into(),
            call_id: "call-ok".into(),
            name: "canonicalProbe".into(),
            arguments: r#"{"enabled": true}"#.into(),
        };
        let on_length_complete = calls
            .prepare_single_tool_call(
                &complete,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::Length),
            )
            .await
            .unwrap();
        assert!(
            !matches!(
                on_length_complete.disposition,
                PreparedToolDisposition::Rejected { .. }
            ),
            "complete JSON tool call must still pass preparation"
        );
    }

    #[tokio::test]
    async fn static_deny_rejects_tool_before_pre_tool_use_hook_runs() {
        let observations = Arc::new(PreparationObservations::default());
        let hooks: Arc<dyn TurnHooks> = Arc::new(CanonicalInputHooks(Arc::clone(&observations)));
        let runtime_services = test_runtime_services_with_hooks(Arc::clone(&hooks));
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new(new_session_id(), store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: Arc::clone(&runtime_services),
        })
        .await
        .unwrap();
        session
            .runtime()
            .approval_history()
            .ensure_loaded(None)
            .await
            .unwrap();

        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(RecordingPlanTool(Arc::clone(&observations))))
            .unwrap();
        let registry = Arc::new(registry);
        let visible_tools: Arc<[ToolDefinition]> = registry
            .list_tool_snapshots()
            .into_iter()
            .map(|s| s.definition)
            .collect::<Vec<_>>()
            .into();
        let state = session.read_model().await.unwrap();
        let (runtime_generation, _) = runtime_services.pin_turn_generation().await.unwrap();
        let (llm, model_selection) = runtime_generation
            .resolve_session_llm(&state.identity)
            .unwrap();
        let mut turn = TurnToolContext::for_turn(
            &session,
            &runtime_generation,
            state.identity.working_dir.clone(),
            llm,
            model_selection,
            new_turn_id(),
            Default::default(),
            None,
            CancellationToken::new(),
        );
        let mut effective = runtime_generation.effective().clone();
        effective
            .permissions
            .deny
            .push(astrcode_core::permission::PermissionRule {
                tool: "canonicalProbe".into(),
                pattern: None,
                path: None,
            });
        turn.shared.permission_chain = crate::permission::build_default_chain(&effective);
        let calls = ToolCalls::new(turn, Arc::clone(&registry), hooks, session, 1);
        let tool_call = StreamedToolCall {
            provider_call_id: "call-denied".into(),
            call_id: "call-denied".into(),
            name: "canonicalProbe".into(),
            arguments: r#"{"enabled": true}"#.into(),
        };

        let prepared = calls
            .prepare_single_tool_call(
                &tool_call,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::ToolCalls),
            )
            .await
            .unwrap();

        assert!(matches!(
            prepared.disposition,
            PreparedToolDisposition::Rejected { ref error } if error.contains("Denied by user rule")
        ));
        assert!(
            observations.admission.lock().unwrap().is_empty(),
            "PreToolUse hook must NOT run for statically denied tools"
        );
    }

    #[tokio::test]
    async fn plan_rejection_preserves_invalid_arguments_without_resource_prefix() {
        struct FailingPlanTool;

        #[async_trait::async_trait]
        impl Tool for FailingPlanTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "failingPlan".into(),
                    description: String::new(),
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "mode": {"type": "string"}
                        },
                        "required": ["mode"]
                    }),
                    strict: false,
                    origin: ToolOrigin::Extension,
                }
            }

            async fn plan(
                &self,
                arguments: &serde_json::Value,
                _ctx: &ToolPlanningContext,
            ) -> Result<ToolPlan, ToolError> {
                match arguments.get("mode").and_then(|v| v.as_str()) {
                    Some("invalid") => Err(ToolError::InvalidArguments(
                        "timeout must be between 1 and 600 seconds".into(),
                    )),
                    _ => Err(ToolError::Execution("planner crashed".into())),
                }
            }

            async fn execute(
                &self,
                _arguments: serde_json::Value,
                _ctx: &ToolExecutionContext,
            ) -> Result<ToolExecutionResult, ToolError> {
                unreachable!("failing plan test does not execute tools")
            }
        }

        let hooks: Arc<dyn TurnHooks> = Arc::new(astrcode_core::runtime_ports::NoopRuntimePorts);
        let runtime_services = test_runtime_services_with_hooks(Arc::clone(&hooks));
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new(new_session_id(), store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: Arc::clone(&runtime_services),
        })
        .await
        .unwrap();
        session
            .runtime()
            .approval_history()
            .ensure_loaded(None)
            .await
            .unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FailingPlanTool)).unwrap();
        let registry = Arc::new(registry);
        let visible_tools: Arc<[ToolDefinition]> = registry
            .list_tool_snapshots()
            .into_iter()
            .map(|s| s.definition)
            .collect::<Vec<_>>()
            .into();
        let state = session.read_model().await.unwrap();
        let (runtime_generation, _) = runtime_services.pin_turn_generation().await.unwrap();
        let (llm, model_selection) = runtime_generation
            .resolve_session_llm(&state.identity)
            .unwrap();
        let turn = TurnToolContext::for_turn(
            &session,
            &runtime_generation,
            state.identity.working_dir.clone(),
            llm,
            model_selection,
            new_turn_id(),
            Default::default(),
            None,
            CancellationToken::new(),
        );
        let calls = ToolCalls::new(turn, Arc::clone(&registry), hooks, session, 1);

        let invalid_call = StreamedToolCall {
            provider_call_id: "call-invalid-arg".into(),
            call_id: "call-invalid-arg".into(),
            name: "failingPlan".into(),
            arguments: r#"{"mode": "invalid"}"#.into(),
        };
        let invalid_prepared = calls
            .prepare_single_tool_call(
                &invalid_call,
                0,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::ToolCalls),
            )
            .await
            .unwrap();
        assert!(matches!(
            invalid_prepared.disposition,
            PreparedToolDisposition::Rejected { ref error }
                if error == "Invalid arguments: timeout must be between 1 and 600 seconds"
        ));

        let exec_call = StreamedToolCall {
            provider_call_id: "call-plan-err".into(),
            call_id: "call-plan-err".into(),
            name: "failingPlan".into(),
            arguments: r#"{"mode": "boom"}"#.into(),
        };
        let exec_prepared = calls
            .prepare_single_tool_call(
                &exec_call,
                1,
                &visible_tools,
                &mut ToolCallDeduplicator::new(),
                Some(TurnCompletionReason::ToolCalls),
            )
            .await
            .unwrap();
        assert!(matches!(
            exec_prepared.disposition,
            PreparedToolDisposition::Rejected { ref error }
                if error == "failed to plan tool resources: Execution error: planner crashed"
        ));
    }
}
