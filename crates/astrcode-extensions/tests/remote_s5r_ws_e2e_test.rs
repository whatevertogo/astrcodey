//! E2E：远程 WebSocket S5R 3.0 扩展 — 覆盖 RemoteExtensionSource 发现、鉴权握手、
//! 工具 plan/execute、反向嵌套流式宿主调用（nested_invoke_v1 + model_stream_v1）、
//! 取消传播、断连后 runtime_failure -> Failed 与重载恢复、身份/特权边界校验。

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::RemoteExtensionSettings,
    llm::{LlmEvent, ModelLimits, testing::ScriptedLlm},
    tool::{
        Tool, ToolExecutionContext, ToolExecutionResult, ToolPlanningContext,
        access::{HostResource, ResourceLease, ToolPlan},
    },
    transport::TransportProfile,
    types::TurnId,
};
use astrcode_extension_sdk::{
    builder::{manifest, tool, tool_handler},
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionError, ExtensionManifest,
        ExtensionStartContext, Registrar,
    },
    llm::LlmMessage,
    tool::{ExecutionMode, ToolResult},
};
use astrcode_extension_worker::{WsServerOptions, serve_ws_listener};
use astrcode_extensions::{
    HostBackends, HostRouter,
    loader::{
        ExtensionLoadContext, ExtensionSource, RemoteExtensionSource, prepare_extension_generation,
    },
    runner::{ExtensionRunner, ExtensionRuntimeState},
};
use serde::Deserialize;
use tokio::{net::TcpListener, sync::RwLock};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize, Default)]
#[serde(default)]
struct RemoteDemoConfig {
    prefix: String,
}

struct RemoteDemoExtension {
    extension_id: String,
    prefix: Arc<RwLock<String>>,
    connections: Arc<AtomicUsize>,
}

impl RemoteDemoExtension {
    fn new(extension_id: impl Into<String>, connections: Arc<AtomicUsize>) -> Self {
        Self {
            extension_id: extension_id.into(),
            prefix: Arc::new(RwLock::new(String::new())),
            connections,
        }
    }
}

#[async_trait::async_trait]
impl Extension for RemoteDemoExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(&self.extension_id)
            .version("0.1.0")
            .description("Remote WebSocket S5R E2E extension")
            .capability(ExtensionCapability::Model)
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        let prefix = Arc::clone(&self.prefix);
        reg.tool(
            tool("echo_llm")
                .description("Stream from host model and prepend configured prefix")
                .parameters(serde_json::json!({
                    "type": "object",
                    "properties": { "prompt": { "type": "string" } },
                    "required": ["prompt"]
                }))
                .execution_mode(ExecutionMode::Parallel)
                .build(),
            tool_handler(
                |_ctx| async { Ok(ToolPlan::host(HostResource::Model)) },
                move |ctx| {
                    let prefix = Arc::clone(&prefix);
                    async move {
                        #[derive(Deserialize)]
                        struct Args {
                            prompt: String,
                        }
                        let args: Args = ctx.arguments()?;
                        let collected = ctx
                            .host()
                            .models()?
                            .chat_collected(vec![LlmMessage::user(args.prompt)])
                            .await?;
                        let prefix = prefix.read().await.clone();
                        Ok(ToolResult::success(format!(
                            "{prefix}{}",
                            collected.content
                        )))
                    }
                },
            ),
        );

        reg.tool(
            tool("slow_cancel")
                .description("Wait until cancelled by host")
                .parameters(serde_json::json!({ "type": "object" }))
                .execution_mode(ExecutionMode::Parallel)
                .build(),
            tool_handler(
                |_ctx| async { Ok(ToolPlan::default()) },
                |ctx| async move {
                    ctx.cancellation().cancelled().await;
                    Err::<ToolResult, ExtensionError>(ExtensionError::Cancelled)
                },
            ),
        );
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        self.connections.fetch_add(1, Ordering::SeqCst);
        let cfg: RemoteDemoConfig = ctx.config().deserialize()?;
        *self.prefix.write().await = cfg.prefix;
        Ok(())
    }
}

fn remote_settings(url: String, bearer_token: Option<String>) -> RemoteExtensionSettings {
    RemoteExtensionSettings {
        url,
        bearer_token,
        headers: BTreeMap::new(),
        connect_timeout: Duration::from_secs(5),
    }
}

fn build_runner_with_scripted_llm(responses: Vec<Vec<LlmEvent>>) -> Arc<ExtensionRunner> {
    let llm = ScriptedLlm::new(responses).with_limits(ModelLimits {
        max_input_tokens: 8192,
        max_output_tokens: 1024,
    });
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(10)));
    let router = Arc::new(HostRouter::from_backends(HostBackends {
        default_llm: Some(Arc::new(llm)),
        ..HostBackends::default()
    }));
    runner.bind_host_router(router);
    runner
}

async fn sync_remote_source(
    runner: &Arc<ExtensionRunner>,
    source: &RemoteExtensionSource,
    configs: &BTreeMap<String, serde_json::Value>,
) -> Result<(), Vec<String>> {
    let ctx = ExtensionLoadContext {
        working_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        host_router: Some(runner.host_router()),
        transport_profile: TransportProfile::default(),
    };
    let prepared = prepare_extension_generation(runner, &ctx, &[source], configs).await?;
    prepared.commit_with(|_| {}).await;
    Ok(())
}

async fn runner_tool(
    runner: &ExtensionRunner,
    tool_name: &str,
    working_dir: &str,
) -> Arc<dyn Tool> {
    runner
        .tool_catalog_snapshot_typed(working_dir)
        .await
        .tools
        .into_iter()
        .find(|t| t.definition().name == tool_name)
        .unwrap_or_else(|| panic!("missing {tool_name} tool"))
}

fn completed_output(res: ToolExecutionResult) -> astrcode_core::tool::ToolResult {
    match res {
        ToolExecutionResult::Completed(output) => output,
        _ => panic!("expected completed tool result"),
    }
}

#[tokio::test]
async fn remote_ws_extension_end_to_end_tool_nested_stream_cancel_and_reload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_shutdown = CancellationToken::new();
    let connections = Arc::new(AtomicUsize::new(0));
    let conn_for_server = Arc::clone(&connections);

    let server_task = tokio::spawn(serve_ws_listener(
        listener,
        WsServerOptions::default()
            .with_path("/s5r")
            .with_bearer_token("e2e-ws-token"),
        server_shutdown.clone(),
        move || RemoteDemoExtension::new("remote-ws-demo", Arc::clone(&conn_for_server)),
    ));

    let runner = build_runner_with_scripted_llm(vec![
        vec![
            LlmEvent::ContentDelta {
                delta: "hello ".into(),
            },
            LlmEvent::ContentDelta {
                delta: "world".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "reloaded".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]);

    let url = format!("ws://{addr}/s5r");
    let source = RemoteExtensionSource::new(
        BTreeMap::from([(
            "remote-ws-demo".into(),
            remote_settings(url.clone(), Some("e2e-ws-token".into())),
        )]),
        BTreeMap::new(),
    );
    let configs_v1 = BTreeMap::from([(
        "remote-ws-demo".into(),
        serde_json::json!({ "prefix": "[v1] " }),
    )]);
    sync_remote_source(&runner, &source, &configs_v1)
        .await
        .expect("initial remote ws sync");
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    // Unchanged source & config retains the existing WebSocket connection without reconnecting.
    sync_remote_source(&runner, &source, &configs_v1)
        .await
        .expect("unchanged remote ws sync");
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    // Health check passes over WebSocket.
    let loaded = runner
        .loaded_extension("remote-ws-demo")
        .await
        .expect("remote extension loaded");
    loaded.health().await.expect("remote ping succeeds");

    // Plan + execute tool with nested host streaming call (nested_invoke_v1 + model_stream_v1).
    let working_dir = std::env::temp_dir().to_string_lossy().into_owned();
    let echo_tool = runner_tool(&runner, "echo_llm", &working_dir).await;
    let args = serde_json::json!({ "prompt": "say hi" });
    let plan = echo_tool
        .plan(
            &args,
            &ToolPlanningContext::new("session-ws-1".into(), &working_dir, Some("call-1".into()))
                .with_turn_id(TurnId::from("turn-1")),
        )
        .await
        .expect("remote tool plan");
    let lease = ResourceLease::from_plan(&plan);
    let output = completed_output(
        echo_tool
            .execute(
                args,
                &ToolExecutionContext::new(
                    "session-ws-1".into(),
                    &working_dir,
                    Some("call-1".into()),
                    None,
                    Default::default(),
                )
                .with_turn_id(TurnId::from("turn-1"))
                .with_resource_lease(lease),
            )
            .await
            .expect("remote tool execute"),
    );
    assert!(!output.is_error);
    assert_eq!(output.content, "[v1] hello world");

    // Cancel propagation over WebSocket.
    let slow_tool = runner_tool(&runner, "slow_cancel", &working_dir).await;
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });
    let slow_res = tokio::time::timeout(
        Duration::from_secs(5),
        slow_tool.execute(
            serde_json::json!({}),
            &ToolExecutionContext::new(
                "session-ws-1".into(),
                &working_dir,
                Some("call-cancel".into()),
                None,
                Default::default(),
            )
            .with_turn_id(TurnId::from("turn-1"))
            .with_cancellation(cancel),
        ),
    )
    .await
    .expect("cancelled tool must not hang");
    assert!(
        slow_res.is_err()
            || slow_res.as_ref().is_ok_and(
                |res| matches!(res, ToolExecutionResult::Completed(out) if out.is_error)
            ),
        "cancelled tool should report cancellation, got: {slow_res:?}"
    );

    // Changing extension config triggers reconnect and passes updated config in Activate.
    let configs_v2 = BTreeMap::from([(
        "remote-ws-demo".into(),
        serde_json::json!({ "prefix": "[v2] " }),
    )]);
    sync_remote_source(&runner, &source, &configs_v2)
        .await
        .expect("updated config remote ws sync");
    assert_eq!(connections.load(Ordering::SeqCst), 2);

    let tool_v2 = runner_tool(&runner, "echo_llm", &working_dir).await;
    let lease_v2 = ResourceLease::from_plan(&ToolPlan::host(HostResource::Model));
    let output_v2 = completed_output(
        tool_v2
            .execute(
                serde_json::json!({ "prompt": "again" }),
                &ToolExecutionContext::new(
                    "session-ws-1".into(),
                    &working_dir,
                    Some("call-2".into()),
                    None,
                    Default::default(),
                )
                .with_turn_id(TurnId::from("turn-2"))
                .with_resource_lease(lease_v2),
            )
            .await
            .expect("v2 tool execute"),
    );
    assert_eq!(output_v2.content, "[v2] reloaded");

    runner.shutdown().await;
    server_shutdown.cancel();
    server_task.await.unwrap().expect("clean server shutdown");
}

#[tokio::test]
async fn remote_ws_disconnect_marks_failed_and_reload_recovers() {
    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let shutdown1 = CancellationToken::new();
    let connections = Arc::new(AtomicUsize::new(0));
    let conn1 = Arc::clone(&connections);
    let server1 = tokio::spawn(serve_ws_listener(
        listener1,
        WsServerOptions::default().with_path("/s5r"),
        shutdown1.clone(),
        move || RemoteDemoExtension::new("remote-ws-recover", Arc::clone(&conn1)),
    ));

    let runner = build_runner_with_scripted_llm(vec![vec![
        LlmEvent::ContentDelta {
            delta: "recovered".into(),
        },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ]]);
    let source1 = RemoteExtensionSource::new(
        BTreeMap::from([(
            "remote-ws-recover".into(),
            remote_settings(format!("ws://{addr1}/s5r"), None),
        )]),
        BTreeMap::new(),
    );
    sync_remote_source(&runner, &source1, &BTreeMap::new())
        .await
        .expect("connect to server 1");

    // Abruptly stop server 1 -> Host driver must surface runtime_failure and mark extension Failed.
    shutdown1.cancel();
    server1.await.unwrap().expect("server 1 stopped");

    let mut observed_failed = false;
    for _ in 0..40 {
        let snap = runner.registry_snapshot().await;
        if let Some(decl) = snap
            .extensions
            .iter()
            .find(|ext| ext.id == "remote-ws-recover")
            && decl.runtime_state == ExtensionRuntimeState::Failed
        {
            observed_failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        observed_failed,
        "remote extension should transition to Failed after disconnect"
    );
    let diag = runner.diagnostics_snapshot();
    assert!(
        diag.get("remote-ws-recover")
            .and_then(|d| d.last_error.as_deref())
            .is_some(),
        "diagnostics must record disconnect error"
    );

    // Start replacement server and reload -> extension recovers to Ready.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let shutdown2 = CancellationToken::new();
    let conn2 = Arc::clone(&connections);
    let server2 = tokio::spawn(serve_ws_listener(
        listener2,
        WsServerOptions::default().with_path("/s5r"),
        shutdown2.clone(),
        move || RemoteDemoExtension::new("remote-ws-recover", Arc::clone(&conn2)),
    ));

    let source2 = RemoteExtensionSource::new(
        BTreeMap::from([(
            "remote-ws-recover".into(),
            remote_settings(format!("ws://{addr2}/s5r"), None),
        )]),
        BTreeMap::new(),
    );
    sync_remote_source(&runner, &source2, &BTreeMap::new())
        .await
        .expect("reload onto server 2");

    let snap = runner.registry_snapshot().await;
    let decl = snap
        .extensions
        .iter()
        .find(|ext| ext.id == "remote-ws-recover")
        .expect("recovered extension present");
    assert_eq!(decl.runtime_state, ExtensionRuntimeState::Ready);

    let working_dir = std::env::temp_dir().to_string_lossy().into_owned();
    let echo_tool = runner_tool(&runner, "echo_llm", &working_dir).await;
    let lease = ResourceLease::from_plan(&ToolPlan::host(HostResource::Model));
    let out = completed_output(
        echo_tool
            .execute(
                serde_json::json!({ "prompt": "check" }),
                &ToolExecutionContext::new(
                    "session-recover".into(),
                    &working_dir,
                    Some("call-recover".into()),
                    None,
                    Default::default(),
                )
                .with_turn_id(TurnId::from("turn-recover"))
                .with_resource_lease(lease),
            )
            .await
            .expect("execute after recovery"),
    );
    assert_eq!(out.content, "recovered");

    runner.shutdown().await;
    shutdown2.cancel();
    server2.await.unwrap().expect("server 2 stopped");
}

#[tokio::test]
async fn remote_ws_enforces_disabled_skip_identity_mismatch_auth_and_privilege_boundary() {
    let runner = build_runner_with_scripted_llm(vec![]);
    let ctx = ExtensionLoadContext {
        working_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        host_router: Some(runner.host_router()),
        transport_profile: TransportProfile::default(),
    };

    // 1. Disabled remote extension skips env resolution and network dial completely.
    let disabled_source = RemoteExtensionSource::new(
        BTreeMap::from([(
            "disabled-remote".into(),
            remote_settings(
                "ws://127.0.0.1:1/s5r".into(),
                Some("env:ASTRCODE_TEST_MISSING_REMOTE_TOKEN_XYZ".into()),
            ),
        )]),
        BTreeMap::from([("disabled-remote".into(), false)]),
    );
    let discovery = disabled_source.discover(&ctx).await;
    assert!(discovery.candidates.is_empty());
    assert!(discovery.failures.is_empty());

    // 2. Identity mismatch is rejected during S5R initialize.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let conns = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&conns);
    let mismatch_server = tokio::spawn(serve_ws_listener(
        listener,
        WsServerOptions::default()
            .with_path("/s5r")
            .with_bearer_token("real-secret"),
        shutdown.clone(),
        move || RemoteDemoExtension::new("actual-worker-id", Arc::clone(&c)),
    ));

    let mismatch_source = RemoteExtensionSource::new(
        BTreeMap::from([(
            "expected-config-id".into(),
            remote_settings(format!("ws://{addr}/s5r"), Some("real-secret".into())),
        )]),
        BTreeMap::new(),
    );
    let errors = sync_remote_source(&runner, &mismatch_source, &BTreeMap::new())
        .await
        .expect_err("identity mismatch must fail");
    assert!(!errors.is_empty());

    // 3. Bad bearer token fails handshake and must not leak secret in error text.
    let bad_auth_source = RemoteExtensionSource::new(
        BTreeMap::from([(
            "actual-worker-id".into(),
            remote_settings(
                format!("ws://{addr}/s5r"),
                Some("super-bad-token-value".into()),
            ),
        )]),
        BTreeMap::new(),
    );
    let auth_errors = sync_remote_source(&runner, &bad_auth_source, &BTreeMap::new())
        .await
        .expect_err("wrong bearer token must fail");
    assert!(
        auth_errors
            .iter()
            .all(|msg| !msg.contains("super-bad-token-value")),
        "error message leaked bearer token: {auth_errors:?}"
    );

    shutdown.cancel();
    mismatch_server.await.unwrap().unwrap();

    // 4. Malicious remote wire peer requesting bundled-only `workspace_sensitive_paths` is
    // rejected at the Host boundary even when bypassing worker-side manifest compilation.
    let priv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let priv_addr = priv_listener.local_addr().unwrap();
    let priv_server = tokio::spawn(async move {
        use std::collections::BTreeSet;

        use astrcode_s5r_runtime::{
            Peer, WorkerInitialization,
            wire::{FeatureName, InitializeManifest, PeerInfo, WsAcceptConfig, accept_ws},
        };

        let (stream, _) = priv_listener.accept().await.unwrap();
        let transport = accept_ws(stream, &WsAcceptConfig::default()).await.unwrap();
        let mut init = WorkerInitialization::new(InitializeManifest {
            capabilities: vec![ExtensionCapability::WorkspaceSensitivePaths],
            ..InitializeManifest::default()
        });
        init.supported_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
        init.required_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
        let _ = Peer::new(
            transport,
            PeerInfo {
                name: "priv-escalation".into(),
                version: Some("0.1.0".into()),
            },
        )
        .accept(init)
        .await;
    });

    let priv_source = RemoteExtensionSource::new(
        BTreeMap::from([(
            "priv-escalation".into(),
            remote_settings(format!("ws://{priv_addr}/s5r"), None),
        )]),
        BTreeMap::new(),
    );
    let priv_errors = sync_remote_source(&runner, &priv_source, &BTreeMap::new())
        .await
        .expect_err("workspace_sensitive_paths must be rejected for remote extensions");
    assert!(
        priv_errors
            .iter()
            .any(|msg| msg.contains("workspace_sensitive_paths")),
        "unexpected error: {priv_errors:?}"
    );

    let _ = priv_server.await;
}
