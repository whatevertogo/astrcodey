//! Integration tests for Sandbox-First process approval and Codex-style interactive escalation.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use astrcode_core::{
    event::{DurableEventPayload, Event, EventPayload, ToolCallOutcome},
    llm::{LlmError, LlmEvent, LlmProvider, LlmRequest, testing::ScriptedLlm},
    permission::{ApprovalDecision, ApprovalSource},
    runtime_ports::{RuntimePortError, ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot},
    sandbox::{
        EscalationPolicy, NetworkPolicy, SANDBOX_DENIED_PREFIX, SandboxMode, SandboxSettings,
    },
    tool::{
        ExecutionMode, Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionPolicy,
        ToolExecutionResult, ToolOrigin, ToolPlanningContext, ToolResult,
        access::{HostResource, ResourceAccess, ToolPlan},
    },
    types::{ToolCallId, new_turn_id},
    user_input::UserInput,
};
use astrcode_storage::EventReader;
use tokio::sync::mpsc;

mod common;
use common::TestSessionBuilder;

struct StaticCatalog(Vec<Arc<dyn Tool>>);

#[async_trait::async_trait]
impl ToolCatalogProvider for StaticCatalog {
    fn revision(&self) -> u64 {
        1
    }

    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(1, self.0.clone()))
    }
}

#[derive(Clone, Copy)]
enum ConfinedFailureKind {
    None,
    /// Returns `ToolError::Execution` containing `[SANDBOX_DENIED]` when confined.
    HostSandboxDeniedError,
    /// Returns `ToolResult::error` with `[SANDBOX_DENIED]` network message when confined.
    NetworkSandboxDeniedResult,
    /// Simulates a `shell` subprocess failing with OS denial stderr and non-zero `exitCode`.
    OsSubprocessAccessDenied,
}

struct SandboxAwareTool {
    name: &'static str,
    mode: ExecutionMode,
    plan_resources: Vec<ResourceAccess>,
    confined_failure: ConfinedFailureKind,
    observed_policies: Arc<Mutex<Vec<(SandboxMode, NetworkPolicy)>>>,
}

#[async_trait::async_trait]
impl Tool for SandboxAwareTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }
    }

    fn execution_policy(&self) -> ToolExecutionPolicy {
        ToolExecutionPolicy {
            mode: self.mode,
            ..ToolExecutionPolicy::default()
        }
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        Ok(ToolPlan::new(self.plan_resources.clone()))
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        let sandbox = ctx
            .resource_lease()
            .expect("resource lease attached")
            .sandbox();
        self.observed_policies
            .lock()
            .unwrap()
            .push((sandbox.mode, sandbox.network));
        let network_blocked = sandbox.check_network().is_err();
        match self.confined_failure {
            ConfinedFailureKind::None => Ok(ToolResult::success("ok").into()),
            ConfinedFailureKind::NetworkSandboxDeniedResult if network_blocked => {
                Ok(ToolResult::error(format!(
                    "{SANDBOX_DENIED_PREFIX} Outbound network access is disabled by the current \
                     session sandbox policy."
                ))
                .into())
            },
            ConfinedFailureKind::HostSandboxDeniedError if sandbox.is_confined() => {
                Err(ToolError::Execution(format!(
                    "{SANDBOX_DENIED_PREFIX} Path `/etc/hosts` is outside the writable workspace."
                )))
            },
            ConfinedFailureKind::OsSubprocessAccessDenied if sandbox.is_confined() => {
                let metadata = BTreeMap::from([("exitCode".into(), serde_json::json!(5))]);
                Ok(
                    ToolResult::error("Process exited with code 5.\nOutput:\nAccess is denied.")
                        .with_metadata(metadata)
                        .into(),
                )
            },
            _ => Ok(ToolResult::success("escalated ok").into()),
        }
    }
}

struct CapturedApprovalRequest {
    call_id: ToolCallId,
    tool_name: String,
    source: ApprovalSource,
    rule_key: Option<String>,
    prompt: String,
}

async fn next_approval_request(
    events_rx: &mut mpsc::UnboundedReceiver<Arc<Event>>,
) -> CapturedApprovalRequest {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events_rx.recv().await {
            if let EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
                call_id,
                tool_name,
                source,
                rule_key,
                prompt,
                ..
            }) = &event.payload
            {
                return CapturedApprovalRequest {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    source: *source,
                    rule_key: rule_key.clone(),
                    prompt: prompt.clone(),
                };
            }
        }
        panic!("event channel closed before ToolApprovalRequested arrived");
    })
    .await
    .expect("timed out waiting for ToolApprovalRequested")
}

#[tokio::test]
async fn sandbox_first_skips_upfront_shell_approval_when_confined_and_asks_in_full_access() {
    // 1. Confined (`WorkspaceWrite`): `shell` executes immediately without upfront approval.
    let confined_modes = Arc::new(Mutex::new(Vec::new()));
    let confined_shell: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "shell",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::host(HostResource::Process)],
        confined_failure: ConfinedFailureKind::None,
        observed_policies: Arc::clone(&confined_modes),
    });
    let llm_confined = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "c-confined".into(),
                name: "shell".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));
    let test_confined = TestSessionBuilder::new(llm_confined)
        .tool_catalog(Arc::new(StaticCatalog(vec![confined_shell])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            ..SandboxSettings::default()
        })
        .build()
        .await;
    let handle = test_confined
        .submit(UserInput::text_only("run tests"), new_turn_id(), None)
        .await
        .unwrap();
    assert!(handle.wait().await.unwrap().output.is_ok());
    assert_eq!(
        *confined_modes.lock().unwrap(),
        vec![(SandboxMode::WorkspaceWrite, NetworkPolicy::Disabled)]
    );
    let stored = test_confined
        .store
        .replay_events(test_confined.id())
        .await
        .unwrap();
    assert!(
        !stored
            .iter()
            .any(|e| matches!(e.payload, DurableEventPayload::ToolApprovalRequested { .. })),
        "confined WorkspaceWrite must not trigger upfront manual ProcessResourceAskPolicy popup"
    );

    // 2. Unconfined (`FullAccess`): `shell` still prompts via Core approval.
    let full_modes = Arc::new(Mutex::new(Vec::new()));
    let full_shell: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "shell",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::host(HostResource::Process)],
        confined_failure: ConfinedFailureKind::None,
        observed_policies: Arc::clone(&full_modes),
    });
    let llm_full = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "c-full".into(),
                name: "shell".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));
    let mut test_full = TestSessionBuilder::new(llm_full)
        .tool_catalog(Arc::new(StaticCatalog(vec![full_shell])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::FullAccess,
            ..SandboxSettings::default()
        })
        .with_event_channel()
        .build()
        .await;
    let mut events_rx = test_full.events_rx.take().unwrap();
    let handle = test_full
        .submit(
            UserInput::text_only("run tests unconfined"),
            new_turn_id(),
            None,
        )
        .await
        .unwrap();
    let req = next_approval_request(&mut events_rx).await;
    assert_eq!(req.source, ApprovalSource::Core);
    test_full
        .runtime()
        .resolve_tool_approval(&req.call_id, ApprovalDecision::AllowOnce)
        .unwrap();
    assert!(handle.wait().await.unwrap().output.is_ok());
    assert_eq!(
        *full_modes.lock().unwrap(),
        vec![(SandboxMode::FullAccess, NetworkPolicy::Disabled)]
    );
}

#[tokio::test]
async fn reactive_escalation_retries_once_on_allow_and_honors_allow_always_and_deny() {
    let observed_modes = Arc::new(Mutex::new(Vec::new()));
    let fetch_tool: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "fetch_url",
        mode: ExecutionMode::Parallel,
        plan_resources: vec![ResourceAccess::host(HostResource::Network)],
        confined_failure: ConfinedFailureKind::NetworkSandboxDeniedResult,
        observed_policies: Arc::clone(&observed_modes),
    });
    let write_tool: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "write",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::write_file("/etc/hosts")],
        confined_failure: ConfinedFailureKind::HostSandboxDeniedError,
        observed_policies: Arc::clone(&observed_modes),
    });
    let llm = Arc::new(ScriptedLlm::new(vec![
        // Turn 1: two parallel network calls -> AllowAlways on first lets second escalate without
        // a second prompt.
        vec![
            LlmEvent::ToolCallStart {
                call_id: "net-1".into(),
                name: "fetch_url".into(),
                arguments: r#"{"url":"https://a.example"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "net-2".into(),
                name: "fetch_url".into(),
                arguments: r#"{"url":"https://b.example"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "network done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
        // Turn 2: outside-workspace write -> user denies escalation -> no retry.
        vec![
            LlmEvent::ToolCallStart {
                call_id: "fs-1".into(),
                name: "write".into(),
                arguments: r#"{"path":"/etc/hosts"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "write denied".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));

    let mut test = TestSessionBuilder::new(llm)
        .tool_catalog(Arc::new(StaticCatalog(vec![fetch_tool, write_tool])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            escalation: EscalationPolicy::OnFailure,
            ..SandboxSettings::default()
        })
        .with_event_channel()
        .build()
        .await;
    let mut events_rx = test.events_rx.take().unwrap();

    let h1 = test
        .submit(UserInput::text_only("fetch two urls"), new_turn_id(), None)
        .await
        .unwrap();
    let req1 = next_approval_request(&mut events_rx).await;
    assert_eq!(req1.tool_name, "fetch_url");
    assert_eq!(req1.source, ApprovalSource::Sandbox);
    assert_eq!(
        req1.rule_key.as_deref(),
        Some("sandbox-escalate:network:fetch_url")
    );
    test.runtime()
        .resolve_tool_approval(&req1.call_id, ApprovalDecision::AllowAlways)
        .unwrap();
    assert!(h1.wait().await.unwrap().output.is_ok());

    let h2 = test
        .submit(
            UserInput::text_only("write /etc/hosts"),
            new_turn_id(),
            None,
        )
        .await
        .unwrap();
    let req2 = next_approval_request(&mut events_rx).await;
    assert_eq!(req2.tool_name, "write");
    assert_eq!(req2.source, ApprovalSource::Sandbox);
    assert_eq!(req2.rule_key.as_deref(), Some("sandbox-escalate:fs:write"));
    test.runtime()
        .resolve_tool_approval(&req2.call_id, ApprovalDecision::DenyOnce)
        .unwrap();
    assert!(h2.wait().await.unwrap().output.is_ok());

    // 2 parallel confined attempts + 2 minimal-privilege network retries (staying WorkspaceWrite!)
    // + 1 confined write (no retry on deny) = 5.
    let policies = observed_modes.lock().unwrap().clone();
    assert_eq!(policies.len(), 5);
    assert_eq!(
        policies
            .iter()
            .filter(|(m, n)| *m == SandboxMode::WorkspaceWrite && *n == NetworkPolicy::Unrestricted)
            .count(),
        2,
        "network escalation must keep WorkspaceWrite filesystem confinement and only lift \
         network: {policies:?}"
    );
    assert_eq!(
        policies
            .iter()
            .filter(|(m, _)| *m == SandboxMode::FullAccess)
            .count(),
        0,
        "network-only escalation must not widen filesystem access to FullAccess"
    );

    let events = test.store.replay_events(test.id()).await.unwrap();
    let approval_requests = events
        .iter()
        .filter(|e| matches!(e.payload, DurableEventPayload::ToolApprovalRequested { .. }))
        .count();
    assert_eq!(
        approval_requests, 2,
        "net-2 must reuse AllowAlways without a second prompt"
    );

    let fs_settled = events.iter().find_map(|e| match &e.payload {
        DurableEventPayload::ToolCallSettled {
            call_id,
            outcome,
            result,
        } if *call_id == req2.call_id => Some((*outcome, result.content.clone())),
        _ => None,
    });
    assert!(matches!(
        fs_settled,
        Some((ToolCallOutcome::Failed, ref content))
            if content.contains(SANDBOX_DENIED_PREFIX)
                && content.contains("Sandbox escalation was not granted")
    ));
}

#[tokio::test]
async fn escalation_never_suppresses_prompt_and_os_denial_and_proactive_request_work() {
    // 1. EscalationPolicy::Never: never prompts or retries.
    let never_modes = Arc::new(Mutex::new(Vec::new()));
    let blocked_write: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "write",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::write_file("/etc/hosts")],
        confined_failure: ConfinedFailureKind::HostSandboxDeniedError,
        observed_policies: Arc::clone(&never_modes),
    });
    let llm_never = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "never-1".into(),
                name: "write".into(),
                arguments: r#"{"path":"/etc/hosts"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta { delta: "ok".into() },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));
    let test_never = TestSessionBuilder::new(llm_never)
        .tool_catalog(Arc::new(StaticCatalog(vec![blocked_write])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            escalation: EscalationPolicy::Never,
            ..SandboxSettings::default()
        })
        .build()
        .await;
    let h_never = test_never
        .submit(UserInput::text_only("write blocked"), new_turn_id(), None)
        .await
        .unwrap();
    assert!(h_never.wait().await.unwrap().output.is_ok());
    assert_eq!(
        *never_modes.lock().unwrap(),
        vec![(SandboxMode::WorkspaceWrite, NetworkPolicy::Disabled)]
    );
    let never_events = test_never
        .store
        .replay_events(test_never.id())
        .await
        .unwrap();
    assert!(
        !never_events
            .iter()
            .any(|e| matches!(e.payload, DurableEventPayload::ToolApprovalRequested { .. }))
    );

    // 2. Shell OS denial triggers reactive escalation with rule_key=None; proactive
    //    `sandboxPermissions="require_escalated"` prompts upfront and executes once in FullAccess.
    let shell_modes = Arc::new(Mutex::new(Vec::new()));
    let os_shell: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "shell",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::host(HostResource::Process)],
        confined_failure: ConfinedFailureKind::OsSubprocessAccessDenied,
        observed_policies: Arc::clone(&shell_modes),
    });
    let llm_shell = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "shell-reactive".into(),
                name: "shell".into(),
                arguments: r#"{"command":"touch /outside"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "shell-proactive".into(),
                name: "shell".into(),
                arguments: r#"{"command":"docker ps","sandboxPermissions":"require_escalated","justification":"Query host Docker daemon"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "both escalated".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));
    let mut test_shell = TestSessionBuilder::new(llm_shell)
        .tool_catalog(Arc::new(StaticCatalog(vec![os_shell])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            escalation: EscalationPolicy::OnRequest,
            ..SandboxSettings::default()
        })
        .with_event_channel()
        .build()
        .await;
    let mut events_rx = test_shell.events_rx.take().unwrap();
    let h_shell = test_shell
        .submit(UserInput::text_only("run both shells"), new_turn_id(), None)
        .await
        .unwrap();

    let reactive = next_approval_request(&mut events_rx).await;
    assert_eq!(reactive.tool_name, "shell");
    assert_eq!(reactive.source, ApprovalSource::Sandbox);
    assert_eq!(reactive.rule_key, None);
    assert!(
        reactive
            .prompt
            .contains("blocked by the `workspace_write` sandbox")
    );
    test_shell
        .runtime()
        .resolve_tool_approval(&reactive.call_id, ApprovalDecision::AllowOnce)
        .unwrap();

    let proactive = next_approval_request(&mut events_rx).await;
    assert_eq!(proactive.tool_name, "shell");
    assert_eq!(proactive.source, ApprovalSource::Sandbox);
    assert_eq!(proactive.rule_key, None);
    assert!(proactive.prompt.contains("Query host Docker daemon"));
    test_shell
        .runtime()
        .resolve_tool_approval(&proactive.call_id, ApprovalDecision::AllowOnce)
        .unwrap();

    assert!(h_shell.wait().await.unwrap().output.is_ok());

    // shell-reactive: confined -> escalated (2 executions); shell-proactive: escalated directly (1
    // execution).
    assert_eq!(
        *shell_modes.lock().unwrap(),
        vec![
            (SandboxMode::WorkspaceWrite, NetworkPolicy::Disabled),
            (SandboxMode::FullAccess, NetworkPolicy::Unrestricted),
            (SandboxMode::FullAccess, NetworkPolicy::Unrestricted),
        ]
    );
}

#[tokio::test]
async fn shell_poll_sandbox_denial_does_not_prompt_or_retry_under_full_access() {
    let poll_modes = Arc::new(Mutex::new(Vec::new()));
    let poll_tool: Arc<dyn Tool> = Arc::new(SandboxAwareTool {
        name: "shell_poll",
        mode: ExecutionMode::Sequential,
        plan_resources: vec![ResourceAccess::host(HostResource::Process)],
        confined_failure: ConfinedFailureKind::OsSubprocessAccessDenied,
        observed_policies: Arc::clone(&poll_modes),
    });
    let llm = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "poll-1".into(),
                name: "shell_poll".into(),
                arguments: r#"{"shellId":"proc-1"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "handled poll denial".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));

    let test = TestSessionBuilder::new(llm)
        .tool_catalog(Arc::new(StaticCatalog(vec![poll_tool])))
        .sandbox(SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            escalation: EscalationPolicy::OnRequest,
            ..SandboxSettings::default()
        })
        .build()
        .await;

    let handle = test
        .submit(
            UserInput::text_only("poll background shell"),
            new_turn_id(),
            None,
        )
        .await
        .unwrap();
    assert!(handle.wait().await.unwrap().output.is_ok());

    assert_eq!(
        *poll_modes.lock().unwrap(),
        vec![(SandboxMode::WorkspaceWrite, NetworkPolicy::Disabled)],
        "shell_poll must not be retried under FullAccess because the existing process handle is \
         bound to the original sandbox fingerprint"
    );
    let events = test.store.replay_events(test.id()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, DurableEventPayload::ToolApprovalRequested { .. })),
        "shell_poll denial must not prompt for a futile handle-poll escalation"
    );
}

struct CapturingToolsLlm {
    inner: ScriptedLlm,
    captured_tools: Arc<Mutex<Vec<ToolDefinition>>>,
}

#[async_trait::async_trait]
impl LlmProvider for CapturingToolsLlm {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        *self.captured_tools.lock().unwrap() = request.tools.to_vec();
        self.inner.generate_request(request).await
    }

    fn model_limits(&self) -> astrcode_core::llm::ModelLimits {
        self.inner.model_limits()
    }
}

struct SchemaShellTool;

#[async_trait::async_trait]
impl Tool for SchemaShellTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell".into(),
            description: String::new(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "intent": { "type": "string" }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            strict: true,
            origin: ToolOrigin::Bundled,
        }
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        Ok(ToolPlan::new(vec![ResourceAccess::host(
            HostResource::Process,
        )]))
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        Ok(ToolExecutionResult::completed(ToolResult::success("ok")))
    }
}

#[tokio::test]
async fn shell_tool_schema_exposes_sandbox_permissions_only_when_confined_on_request() {
    for (settings, expect_exposed) in [
        (SandboxSettings::default(), false),
        (
            SandboxSettings {
                mode: SandboxMode::WorkspaceWrite,
                escalation: EscalationPolicy::OnFailure,
                ..SandboxSettings::default()
            },
            false,
        ),
        (
            SandboxSettings {
                mode: SandboxMode::WorkspaceWrite,
                escalation: EscalationPolicy::OnRequest,
                ..SandboxSettings::default()
            },
            true,
        ),
    ] {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let llm = Arc::new(CapturingToolsLlm {
            inner: ScriptedLlm::new(vec![vec![
                LlmEvent::ContentDelta { delta: "ok".into() },
                LlmEvent::Done {
                    finish_reason: "stop".into(),
                },
            ]]),
            captured_tools: Arc::clone(&captured),
        });
        let test = TestSessionBuilder::new(llm)
            .tool_catalog(Arc::new(StaticCatalog(vec![Arc::new(SchemaShellTool)])))
            .sandbox(settings.clone())
            .build()
            .await;
        let handle = test
            .submit(UserInput::text_only("hi"), new_turn_id(), None)
            .await
            .unwrap();
        assert!(handle.wait().await.unwrap().output.is_ok());

        let tools = captured.lock().unwrap();
        let shell = tools
            .iter()
            .find(|def| def.name == "shell")
            .expect("shell tool definition");
        let prop = shell.parameters["properties"].get("sandboxPermissions");
        assert_eq!(
            prop.is_some(),
            expect_exposed,
            "mode={} escalation={}",
            settings.mode,
            settings.escalation
        );
        if expect_exposed {
            assert_eq!(
                prop.unwrap()["enum"],
                serde_json::json!(["use_default", "require_escalated"])
            );
        }
    }
}
