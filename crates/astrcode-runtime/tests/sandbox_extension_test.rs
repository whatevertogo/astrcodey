//! End-to-end integration tests for the built-in pure-SDK `astrcode-sandbox` extension wired
//! through `ExtensionRunner` and `HostRouter`.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use astrcode_core::{
    config::ModelSelection,
    hooks::{LifecycleEvent, LifecyclePayload, RuntimeHookCallContext, RuntimeLifecycleContext},
    runtime_ports::SessionSandboxProvider,
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode},
    tool::{ToolCapabilities, ToolExecutionContext, ToolPlanningContext, access::ResourceLease},
    transport::TransportProfile,
    types::SessionId,
};
use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest},
    extension::{
        Extension, ExtensionCall, ExtensionCommandResult, ExtensionError, ExtensionHttpMethod,
        ExtensionHttpRequest, Registrar, ServiceKey, ToolContext, ToolHandler, ToolPlanContext,
    },
    tool::{HostResource, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult},
};
use astrcode_extensions::{
    runner::{ExtensionHttpDispatchResult, ExtensionHttpSessionScope, ExtensionRunner},
    testing::extension_runner_with_extensions,
};
use serde_json::{Value, json};

/// Minimal caller extension that invokes `sandbox.status@1` and `sandbox.session.bind@1` services.
struct ServiceCallerExtension;

#[async_trait::async_trait]
impl Extension for ServiceCallerExtension {
    fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
        manifest("test-sandbox-service-caller")
            .version("0.1.0")
            .allow_service("sandbox.status@1".parse().unwrap())
            .allow_service("sandbox.session.bind@1".parse().unwrap())
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        reg.tool(
            ExtensionToolDefinition::from_definition(ToolDefinition {
                name: "call_sandbox_service".into(),
                description: "Invoke a sandbox.*@1 service".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "service": { "type": "string" },
                        "input": { "type": "object" }
                    },
                    "required": ["service", "input"],
                    "additionalProperties": false
                }),
                strict: true,
                origin: ToolOrigin::Extension,
            }),
            Arc::new(ServiceCallerTool),
        );
    }
}

struct ServiceCallerTool;

#[async_trait::async_trait]
impl ToolHandler for ServiceCallerTool {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::ExtensionService))
    }

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: Value = ctx.arguments()?;
        let service = args["service"].as_str().unwrap();
        let key: ServiceKey = service.parse().unwrap();
        let input = args["input"].clone();
        let response = ctx.host().services()?.invoke(&key, input).await?;
        Ok(ToolResult::success(response.to_string()).into())
    }
}

async fn sandbox_runner(with_service_caller: bool) -> Arc<ExtensionRunner> {
    let states = BTreeMap::from([("astrcode-sandbox".to_owned(), true)]);
    let sandbox_ext = astrcode_bundled_extensions::bundled_extensions(&states)
        .into_iter()
        .find(|ext| ext.manifest().id() == "astrcode-sandbox")
        .expect("astrcode-sandbox should be returned when explicitly enabled");
    let mut extensions = vec![sandbox_ext];
    if with_service_caller {
        extensions.push(Arc::new(ServiceCallerExtension));
    }
    extension_runner_with_extensions(Duration::from_secs(5), None, extensions)
        .await
        .unwrap()
}

#[tokio::test]
async fn astrcode_sandbox_is_disabled_by_default_and_controls_session_policy_when_enabled() {
    // 1. Default catalog omits `astrcode-sandbox`.
    let default_ids: Vec<String> =
        astrcode_bundled_extensions::bundled_extensions(&BTreeMap::new())
            .into_iter()
            .map(|ext| ext.manifest().id().to_owned())
            .collect();
    assert!(
        !default_ids.iter().any(|id| id == "astrcode-sandbox"),
        "astrcode-sandbox must remain disabled by default"
    );

    // 2. When explicitly enabled, `/sandbox` controls live session overrides + Workbench `/status`.
    let runner = sandbox_runner(true).await;
    let workspace = tempfile::tempdir().unwrap();
    let working_dir = workspace.path().to_string_lossy().into_owned();
    let session_id = SessionId::new("sandbox-e2e-session");
    let hook_ctx = RuntimeHookCallContext::new(
        session_id.as_str(),
        working_dir.clone(),
        ModelSelection::simple("mock-model"),
        None,
    );

    let cmd = runner
        .resolve_commands_for_typed(&working_dir)
        .await
        .into_iter()
        .find(|resolved| resolved.command.name == "sandbox")
        .expect("/sandbox slash command should be registered");

    let initial = runner
        .invoke_resolved_command_typed(&cmd, "status", &hook_ctx)
        .await
        .unwrap();
    let ExtensionCommandResult::Display { content, is_error } = initial else {
        panic!("expected Display result for /sandbox status");
    };
    assert!(!is_error);
    assert!(content.contains("full_access"));
    assert!(content.contains("global default"));

    // Update mode, network, escalation via `/sandbox`.
    for (arg, expected) in [
        ("mode read_only", "read_only"),
        ("network unrestricted", "unrestricted"),
        ("escalation on_failure", "on_failure"),
    ] {
        let out = runner
            .invoke_resolved_command_typed(&cmd, arg, &hook_ctx)
            .await
            .unwrap();
        let ExtensionCommandResult::Display { content, is_error } = out else {
            panic!("expected Display result for /sandbox {arg}");
        };
        assert!(!is_error, "unexpected error for /sandbox {arg}: {content}");
        assert!(content.contains(expected), "{content}");
    }

    let override_state = runner
        .sandbox_override(session_id.as_str())
        .expect("session override should be active");
    assert_eq!(override_state.mode, Some(SandboxMode::ReadOnly));
    assert_eq!(override_state.network, Some(NetworkPolicy::Unrestricted));
    assert_eq!(override_state.escalation, Some(EscalationPolicy::OnFailure));

    // Authenticated Workbench `/status` route reflects live session sandbox policy + container
    // pool.
    let http_result = runner
        .dispatch_authenticated_http_route(
            "astrcode-sandbox",
            Some(ExtensionHttpSessionScope {
                session_id: session_id.clone(),
                working_dir: working_dir.clone().into(),
                session_store_dir: None,
            }),
            ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/status"),
            &[],
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(response) = http_result else {
        panic!("expected Response from /status route");
    };
    assert_eq!(response.status, 200);
    let payload = &response.body;
    assert_eq!(payload["hostStatus"]["policy"]["mode"], "read_only");
    assert_eq!(payload["hostStatus"]["policy"]["network"], "unrestricted");
    assert_eq!(payload["hostStatus"]["policy"]["escalation"], "on_failure");
    assert_eq!(payload["hostStatus"]["sessionOverrideActive"], true);
    assert_eq!(payload["containerPool"]["backend"], "none");

    // Authenticated `/health` route reports `none` backend state cleanly.
    let health_result = runner
        .dispatch_authenticated_http_route(
            "astrcode-sandbox",
            None,
            ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/health"),
            &[],
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(health_resp) = health_result else {
        panic!("expected Response from /health route");
    };
    assert_eq!(health_resp.status, 200);
    assert_eq!(health_resp.body["backend"], "none");
    assert_eq!(health_resp.body["available"], false);

    // Authenticated `/session-policy` route updates and resets session override directly.
    let session_policy_body =
        serde_json::to_vec(&json!({ "mode": "workspace_write", "network": "disabled" })).unwrap();
    let session_policy_resp = runner
        .dispatch_authenticated_http_route(
            "astrcode-sandbox",
            Some(ExtensionHttpSessionScope {
                session_id: session_id.clone(),
                working_dir: working_dir.clone().into(),
                session_store_dir: None,
            }),
            ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/session-policy"),
            &session_policy_body,
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(session_policy_resp) = session_policy_resp else {
        panic!("expected Response from /session-policy route");
    };
    assert_eq!(session_policy_resp.status, 200);
    assert_eq!(
        session_policy_resp.body["hostStatus"]["policy"]["mode"],
        "workspace_write"
    );
    assert_eq!(
        session_policy_resp.body["hostStatus"]["policy"]["network"],
        "disabled"
    );
    // Restore back to read_only for downstream service assertions below.
    let _ = runner
        .invoke_resolved_command_typed(&cmd, "mode read_only", &hook_ctx)
        .await
        .unwrap();

    // Downstream extension calls `sandbox.status@1` and `sandbox.session.bind@1` via services.
    let tools = runner.tool_catalog_snapshot_typed(&working_dir).await.tools;
    let service_tool = tools
        .iter()
        .find(|t| t.definition().name == "call_sandbox_service")
        .unwrap();
    let call_ctx = ToolExecutionContext::new(
        session_id.clone(),
        working_dir.clone(),
        Some("call-svc".into()),
        None,
        ToolCapabilities::default(),
    )
    .with_resource_lease(ResourceLease::from_plan(&ToolPlan::host(
        HostResource::ExtensionService,
    )));

    let status_out = service_tool
        .execute(
            json!({ "service": "sandbox.status@1", "input": {} }),
            &call_ctx,
        )
        .await
        .unwrap()
        .into_parts()
        .0;
    assert!(!status_out.is_error, "{}", status_out.content);
    let status_json: Value = serde_json::from_str(&status_out.content).unwrap();
    assert_eq!(status_json["hostSandbox"]["policy"]["mode"], "read_only");
    assert_eq!(status_json["containers"]["backend"], "none");

    let bind_out = service_tool
        .execute(
            json!({
                "service": "sandbox.session.bind@1",
                "input": { "mode": "workspace_write", "network": "disabled" }
            }),
            &call_ctx,
        )
        .await
        .unwrap()
        .into_parts()
        .0;
    assert!(!bind_out.is_error, "{}", bind_out.content);
    assert_eq!(
        runner.sandbox_override(session_id.as_str()).unwrap().mode,
        Some(SandboxMode::WorkspaceWrite)
    );

    // `/sandbox reset` clears session override completely.
    let reset_out = runner
        .invoke_resolved_command_typed(&cmd, "reset", &hook_ctx)
        .await
        .unwrap();
    assert!(matches!(
        reset_out,
        ExtensionCommandResult::Display {
            is_error: false,
            ..
        }
    ));
    assert!(runner.sandbox_override(session_id.as_str()).is_none());

    // `sandbox_exec` with default `backend = none` fails cleanly with actionable hint.
    let sandbox_exec = tools
        .iter()
        .find(|t| t.definition().name == "sandbox_exec")
        .expect("sandbox_exec tool should be registered");
    let exec_args = json!({ "command": "echo hi" });
    let plan = sandbox_exec
        .plan(
            &exec_args,
            &ToolPlanningContext::new(session_id.clone(), working_dir.clone(), None),
        )
        .await
        .unwrap();
    let exec_ctx = ToolExecutionContext::new(
        session_id,
        working_dir,
        Some("call-exec".into()),
        None,
        ToolCapabilities::default(),
    )
    .with_resource_lease(ResourceLease::from_plan(&plan));
    let exec_res = sandbox_exec
        .execute(exec_args, &exec_ctx)
        .await
        .unwrap()
        .into_parts()
        .0;
    assert!(exec_res.is_error);
    assert!(exec_res.content.contains("backend is set to `none`"));
}

#[tokio::test]
async fn astrcode_sandbox_container_tools_services_command_and_session_shutdown_cleanup() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls_server = Arc::clone(&delete_calls);

    let server = tokio::spawn(async move {
        let mut file_content = String::new();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0_u8; 16_384];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            let first_line = raw.lines().next().unwrap_or_default();
            let body_start = raw.find("\r\n\r\n").map(|i| i + 4).unwrap_or(raw.len());
            let body = &raw[body_start..];
            let (status, resp_body) = if first_line.starts_with("GET /health ") {
                ("200 OK", json!({"ok": true}).to_string())
            } else if first_line.starts_with("POST /v1/bays ") {
                (
                    "200 OK",
                    json!({"id": "bay-e2e-1", "workdir": "/workspace"}).to_string(),
                )
            } else if first_line.starts_with("POST /v1/bays/bay-e2e-1/exec ") {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let stdout = if parsed["command"].as_str() == Some("python3 -") {
                    format!("py:{}", parsed["stdin"].as_str().unwrap_or_default())
                } else {
                    format!("sh:{}", parsed["command"].as_str().unwrap_or_default())
                };
                (
                    "200 OK",
                    json!({
                        "exit_code": 0,
                        "stdout": stdout,
                        "stderr": "",
                        "timed_out": false
                    })
                    .to_string(),
                )
            } else if first_line.starts_with("PUT /v1/bays/bay-e2e-1/files ") {
                let parsed: Value = serde_json::from_str(body).unwrap();
                file_content = parsed["content"].as_str().unwrap().to_owned();
                ("200 OK", json!({"ok": true}).to_string())
            } else if first_line.starts_with("GET /v1/bays/bay-e2e-1/files?") {
                ("200 OK", json!({"content": file_content}).to_string())
            } else if first_line.starts_with("GET /v1/bays/bay-e2e-1/files/list?") {
                (
                    "200 OK",
                    json!({
                        "entries": [
                            {"name": "hello.py", "path": "/workspace/hello.py", "is_dir": false}
                        ]
                    })
                    .to_string(),
                )
            } else if first_line.starts_with("DELETE /v1/bays/bay-e2e-1 ") {
                delete_calls_server.fetch_add(1, Ordering::SeqCst);
                ("200 OK", json!({"deleted": true}).to_string())
            } else {
                ("404 Not Found", json!({"error": first_line}).to_string())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
                 {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let mut states: BTreeMap<String, bool> = astrcode_bundled_extensions::bundled_extension_ids()
        .into_iter()
        .map(|id| (id.to_owned(), false))
        .collect();
    states.insert("astrcode-sandbox".to_owned(), true);
    let source = astrcode_bundled_extensions::BundledExtensionSource::new(states);
    let config = BTreeMap::from([(
        "astrcode-sandbox".to_owned(),
        json!({
            "backend": "shipyard",
            "shipyard": {
                "baseUrl": format!("http://{addr}"),
                "token": "e2e-secret"
            }
        }),
    )]);
    let runner = Arc::new(ExtensionRunner::builder(Duration::from_secs(5)).build());
    let load_ctx = astrcode_extensions::loader::ExtensionLoadContext {
        working_dir: None,
        host_router: None,
        transport_profile: TransportProfile::default(),
    };
    let prepared = astrcode_extensions::loader::prepare_extension_generation(
        &runner,
        &load_ctx,
        &[&source],
        &config,
    )
    .await
    .unwrap();
    prepared.commit_with(|_| {}).await;

    let workspace = tempfile::tempdir().unwrap();
    let working_dir = workspace.path().to_string_lossy().into_owned();
    let session_id = SessionId::new("sandbox-container-e2e");
    let hook_ctx = RuntimeHookCallContext::new(
        session_id.as_str(),
        working_dir.clone(),
        ModelSelection::simple("mock-model"),
        None,
    );
    let tools = runner.tool_catalog_snapshot_typed(&working_dir).await.tools;

    let run_tool = |name: &str, args: Value| {
        let tool = tools
            .iter()
            .find(|t| t.definition().name == name)
            .unwrap()
            .clone();
        let sid = session_id.clone();
        let wd = working_dir.clone();
        let call_id = format!("call-{name}");
        async move {
            let plan = tool
                .plan(
                    &args,
                    &ToolPlanningContext::new(sid.clone(), wd.clone(), None),
                )
                .await
                .unwrap();
            let ctx = ToolExecutionContext::new(
                sid,
                wd,
                Some(call_id),
                None,
                ToolCapabilities::default(),
            )
            .with_resource_lease(ResourceLease::from_plan(&plan));
            tool.execute(args, &ctx).await.unwrap().into_parts().0
        }
    };

    let exec_out = run_tool("sandbox_exec", json!({"command": "uname -a"})).await;
    assert!(!exec_out.is_error, "{}", exec_out.content);
    assert!(exec_out.content.contains("sh:uname -a"));

    let py_out = run_tool("sandbox_python", json!({"code": "print(1+1)"})).await;
    assert!(!py_out.is_error, "{}", py_out.content);
    assert!(py_out.content.contains("py:print(1+1)"));

    let write_out = run_tool(
        "sandbox_files",
        json!({"action": "write", "path": "hello.py", "content": "print('hi')"}),
    )
    .await;
    assert!(!write_out.is_error, "{}", write_out.content);

    let read_out = run_tool(
        "sandbox_files",
        json!({"action": "read", "path": "hello.py"}),
    )
    .await;
    assert!(!read_out.is_error, "{}", read_out.content);
    assert_eq!(read_out.content, "print('hi')");

    let list_out = run_tool("sandbox_files", json!({"action": "list", "path": "."})).await;
    assert!(!list_out.is_error, "{}", list_out.content);
    assert!(list_out.content.contains("hello.py"));

    // `/sandbox container status` shows 1 active pooled bay.
    let cmd = runner
        .resolve_commands_for_typed(&working_dir)
        .await
        .into_iter()
        .find(|resolved| resolved.command.name == "sandbox")
        .unwrap();
    let container_status = runner
        .invoke_resolved_command_typed(&cmd, "container status", &hook_ctx)
        .await
        .unwrap();
    let ExtensionCommandResult::Display { content, is_error } = container_status else {
        panic!("expected Display for /sandbox container status");
    };
    assert!(!is_error);
    assert!(
        content.contains("backend: shipyard") || content.contains("Container backend: shipyard")
    );
    assert!(content.contains("bay-e2e-1"));

    // `SessionShutdown` lifecycle hook automatically destroys the session container!
    runner
        .turn_hooks()
        .await
        .emit_lifecycle(
            LifecycleEvent::SessionShutdown,
            RuntimeLifecycleContext::new(hook_ctx, LifecyclePayload::new(None)),
        )
        .await
        .unwrap();
    // NonBlocking hook runs in background task; poll briefly for DELETE call.
    tokio::time::timeout(Duration::from_secs(3), async {
        while delete_calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("SessionShutdown should trigger container DELETE");
    assert_eq!(delete_calls.load(Ordering::SeqCst), 1);

    server.abort();
}

#[tokio::test]
async fn sandbox_workbench_global_config_persists_without_reloading_extensions() {
    use astrcode_core::{
        config::ConfigStore, permission::ApprovalMode, runtime_ports::RuntimeSnapshotProvider,
    };
    use astrcode_runtime::bootstrap::{BootstrapOptions, bootstrap_with};

    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let workspace = root.path().join("workspace");
    let extra_root = root.path().join("extra-writable");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&extra_root).unwrap();
    std::fs::write(
        &config_path,
        r#"version = "1"
activeProfile = "test"
activeModel = "test-model"

[[profiles]]
name = "test"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "bearer"
baseUrl = "https://example.com"
apiKey = "test-key"

[[profiles.models]]
id = "test-model"

[runtime.extensionStates]
"astrcode-sandbox" = true
"#,
    )
    .unwrap();

    let runtime = bootstrap_with(BootstrapOptions {
        config_path: Some(config_path.clone()),
        working_dir: Some(workspace.clone()),
        event_store: Some(Arc::new(
            astrcode_storage::in_memory::InMemoryEventStore::new(),
        )),
        ..BootstrapOptions::default()
    })
    .await
    .unwrap();

    let generation_before = runtime.extension_runner().runtime_snapshot_state();

    // 1. Initial GET /status returns persisted globalConfig defaults.
    let initial = runtime
        .extension_runner()
        .dispatch_authenticated_http_route(
            "astrcode-sandbox",
            None,
            ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/status"),
            &[],
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(initial_resp) = initial else {
        panic!("expected Response from /status");
    };
    assert_eq!(initial_resp.status, 200);
    assert_eq!(
        initial_resp.body["hostStatus"]["globalConfig"]["mode"],
        "full_access"
    );
    assert_eq!(
        initial_resp.body["hostStatus"]["globalConfig"]["approvalMode"],
        "manual"
    );

    // 2. POST /global-config persists [sandbox] + runtime.approvalMode and hot-updates runtime
    //    without bumping extension generation.
    let global_config_body = serde_json::to_vec(&json!({
        "approvalMode": "yolo",
        "mode": "workspace_write",
        "network": "unrestricted",
        "escalation": "on_failure",
        "failClosed": false,
        "writableRoots": [extra_root.to_string_lossy().into_owned()],
        "protectedSubpaths": [".git/hooks", ".git/config", ".astrcode"],
        "deniedReadPaths": ["~/.ssh", "~/.aws", "~/.gnupg", "~/.kube", "~/.astrcode/config.toml"]
    }))
    .unwrap();
    let updated = runtime
        .extension_runner()
        .dispatch_authenticated_http_route(
            "astrcode-sandbox",
            None,
            ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/global-config"),
            &global_config_body,
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(updated_resp) = updated else {
        panic!("expected Response from /global-config");
    };
    assert_eq!(updated_resp.status, 200, "{:?}", updated_resp.body);
    assert_eq!(
        updated_resp.body["hostStatus"]["globalConfig"]["approvalMode"],
        "yolo"
    );
    assert_eq!(
        updated_resp.body["hostStatus"]["globalConfig"]["mode"],
        "workspace_write"
    );
    assert_eq!(
        updated_resp.body["hostStatus"]["policy"]["mode"],
        "workspace_write"
    );
    assert_eq!(
        runtime.extension_runner().runtime_snapshot_state(),
        generation_before,
        "saving global sandbox config must not reload extensions or destroy containers"
    );

    let effective = runtime.config_manager().read_effective();
    assert_eq!(effective.agent.approval_mode, ApprovalMode::Yolo);
    assert_eq!(effective.sandbox.mode, SandboxMode::WorkspaceWrite);
    assert_eq!(effective.sandbox.network, NetworkPolicy::Unrestricted);
    assert_eq!(effective.sandbox.escalation, EscalationPolicy::OnFailure);
    assert!(!effective.sandbox.fail_closed);

    // 3. Reloading config.toml from disk confirms changes persisted cleanly.
    let persisted = astrcode_storage::config_store::FileConfigStore::new(config_path)
        .load()
        .await
        .unwrap();
    assert_eq!(persisted.runtime.approval_mode.as_deref(), Some("yolo"));
    let sandbox_section = persisted
        .sandbox
        .expect("[sandbox] section should be persisted");
    assert_eq!(sandbox_section.mode, Some(SandboxMode::WorkspaceWrite));
    assert_eq!(sandbox_section.network, Some(NetworkPolicy::Unrestricted));
    assert_eq!(
        sandbox_section.escalation,
        Some(EscalationPolicy::OnFailure)
    );
    assert_eq!(sandbox_section.fail_closed, Some(false));
    assert!(
        sandbox_section.protected_subpaths.is_none(),
        "default protected_subpaths should stay omitted from config.toml"
    );
    assert!(
        sandbox_section.denied_read_paths.is_none(),
        "default denied_read_paths should stay omitted from config.toml"
    );

    astrcode_runtime::test_support::shutdown_extensions_for_test(&runtime).await;
}
