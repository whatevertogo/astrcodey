use std::{net::SocketAddr, sync::Arc, time::Duration};

use astrcode_core::{
    config::{
        ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings, ProviderAuthScheme,
        ProviderWireFormat,
    },
    llm::{LlmEvent, LlmProvider, testing::ScriptedLlm},
};
use astrcode_extensions::testing::extension_runner_with_extensions;
use astrcode_infra::daemon::{DaemonPaths, LiveEndpointProbe};
use astrcode_protocol::http::{
    DaemonClientKindDto, DaemonLeaseEventDto, DaemonModeDto, DaemonStatusResponseDto,
};
use astrcode_server::{
    bootstrap::{RuntimeApp, ServerRuntime},
    http::{
        DaemonCoordinator, DaemonLifecycleMode, DaemonServerOptions, HttpServerError,
        router_with_daemon, run_http_server,
    },
    test_support::{
        ConfigManager, SessionManager, TurnScheduler, assemble_server_runtime,
        bind_config_event_bus_for_test,
    },
};
use astrcode_storage::in_memory::InMemoryEventStore;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

async fn test_server_app() -> Arc<RuntimeApp> {
    let llm_provider: Arc<dyn LlmProvider> = Arc::new(ScriptedLlm::always(vec![LlmEvent::Done {
        finish_reason: "stop".into(),
    }]));
    let event_store = Arc::new(InMemoryEventStore::new());
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    // Keep tempdir alive across test process via leak? Better: store path inside std::env::temp_dir
    // uniquely so no leak occurs and FileConfigStore doesn't require the dir unless saved.
    drop(temp);
    let effective = EffectiveConfig {
        llm: LlmSettings {
            provider_kind: "mock".into(),
            base_url: String::new(),
            api_key: String::new(),
            wire_format: ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: ProviderAuthScheme::Bearer,
            model_id: "mock-model".into(),
            max_tokens: 1024,
            context_limit: 1024,
            connect_timeout_secs: 1,
            read_timeout_secs: 1,
            max_retries: 0,
            retry_base_delay_ms: 0,
            supports_prompt_cache_key: false,
            supports_stream_usage: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking: Default::default(),
            thinking_capability: None,
            thinking_configured: false,
        },
        context: ContextSettings {
            auto_compact_enabled: true,
            predictive_compact_enabled: false,
            compact_threshold_percent: 83.5,
            compact_max_retry_attempts: 3,
            compact_max_output_tokens: 20_000,
            compact_keep_recent_turns: None,
            predictive_compact_baseline_growth_tokens: 15_000,
            compact_circuit_breaker_threshold: 3,
            compact_circuit_breaker_cooldown_secs: 60,
            post_compact_max_files: 5,
            post_compact_token_budget: 50_000,
            post_compact_max_tokens_per_file: 5_000,
        },
        agent: astrcode_core::config::AgentSettings::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
        extensions: ExtensionSettings::default(),
    };
    let extension_runner = extension_runner_with_extensions(Duration::from_secs(1), None, vec![])
        .await
        .unwrap();
    let capabilities = astrcode_server::test_support::assemble_session_runtime_services_for_test(
        llm_provider,
        effective,
        extension_runner.clone(),
    );
    astrcode_server::test_support::bind_extension_host_router_for_test(
        &extension_runner,
        &capabilities,
        event_store.clone(),
        &std::env::temp_dir(),
    );
    let config = Arc::new(ConfigManager::new(
        Arc::new(astrcode_storage::config_store::FileConfigStore::new(
            config_path,
        )),
        astrcode_core::config::Config::default(),
        Arc::clone(&extension_runner),
        Arc::clone(&capabilities),
        std::path::PathBuf::from("."),
    ));
    let session_manager = Arc::new(SessionManager::new(
        Arc::clone(&event_store) as Arc<dyn astrcode_storage::SessionStore>,
        Arc::clone(&capabilities),
        vec![],
    ));
    bind_config_event_bus_for_test(&config, &session_manager);
    let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
    let runtime: Arc<ServerRuntime> = Arc::new(assemble_server_runtime(
        event_store,
        config,
        session_manager,
        scheduler,
        extension_runner,
        capabilities,
        std::env::temp_dir(),
    ));
    RuntimeApp::new(runtime)
}

async fn wait_for_live_endpoint(paths: &DaemonPaths) -> astrcode_infra::daemon::DaemonEndpoint {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let LiveEndpointProbe::Live(endpoint) = paths.probe_live_endpoint().unwrap() {
            return endpoint;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for live daemon endpoint"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn http_get_json<T: serde::de::DeserializeOwned>(addr: &str, path: &str) -> (u16, T) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8(response).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let decoded = serde_json::from_str(body).unwrap();
    (status, decoded)
}

type LeaseWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_lease(url: &str) -> (LeaseWs, DaemonLeaseEventDto) {
    let (mut ws, _resp) = tokio_tungstenite::connect_async(url).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = first.into_text().unwrap();
    let event: DaemonLeaseEventDto = serde_json::from_str(&text).unwrap();
    (ws, event)
}

#[tokio::test]
async fn managed_daemon_refcounts_multiple_clients_cancels_grace_on_reconnect_and_shuts_down_after_last_disconnect()
 {
    let runtime_dir = tempfile::tempdir().unwrap();
    let paths = DaemonPaths::from_runtime_dir(runtime_dir.path().to_path_buf());
    let server_app = test_server_app().await;
    let options = DaemonServerOptions {
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        runtime_dir: Some(runtime_dir.path().to_path_buf()),
        lifecycle: DaemonLifecycleMode::ManagedByLeases {
            startup_grace: Duration::from_secs(5),
            idle_grace: Duration::from_millis(200),
        },
        advertise_endpoint: true,
    };

    let server_task = tokio::spawn(run_http_server(server_app, options));
    let endpoint = wait_for_live_endpoint(&paths).await;
    assert_eq!(
        endpoint.mode,
        astrcode_infra::daemon::DaemonMode::ManagedByLeases
    );

    // Connect two clients of different kinds.
    let (mut ws_desktop, granted_a) =
        connect_lease(&endpoint.lease_ws_url("desktop", Some("desk-1"))).await;
    let (mut ws_web, granted_b) = connect_lease(&endpoint.lease_ws_url("web", Some("tab-1"))).await;
    assert!(matches!(
        granted_a,
        DaemonLeaseEventDto::LeaseGranted { .. }
    ));
    assert!(matches!(
        granted_b,
        DaemonLeaseEventDto::LeaseGranted { .. }
    ));

    let (status_code, status): (u16, DaemonStatusResponseDto) =
        http_get_json(&endpoint.addr, "/api/daemon/status").await;
    assert_eq!(status_code, 200);
    assert_eq!(status.mode, DaemonModeDto::ManagedByLeases);
    assert_eq!(status.active_leases, 2);
    assert!(
        status
            .client_counts
            .iter()
            .any(|c| c.kind == DaemonClientKindDto::Desktop && c.count == 1)
    );
    assert!(
        status
            .client_counts
            .iter()
            .any(|c| c.kind == DaemonClientKindDto::Web && c.count == 1)
    );

    // Closing the first client must keep the daemon alive past idle_grace.
    let _ = ws_desktop.close(None).await;
    drop(ws_desktop);
    tokio::time::sleep(Duration::from_millis(320)).await;
    let (status_code, status): (u16, DaemonStatusResponseDto) =
        http_get_json(&endpoint.addr, "/api/daemon/status").await;
    assert_eq!(status_code, 200);
    assert_eq!(status.active_leases, 1);

    // Closing the second client starts idle_grace; reconnecting within grace cancels shutdown.
    let _ = ws_web.close(None).await;
    drop(ws_web);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let (mut ws_cli, _) = connect_lease(&endpoint.lease_ws_url("cli", Some("cli-1"))).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status_code, status): (u16, DaemonStatusResponseDto) =
        http_get_json(&endpoint.addr, "/api/daemon/status").await;
    assert_eq!(status_code, 200);
    assert_eq!(status.active_leases, 1);

    // Dropping the final client triggers graceful shutdown after idle_grace.
    let _ = ws_cli.close(None).await;
    drop(ws_cli);

    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("managed daemon should shut down after last client disconnects")
        .unwrap()
        .unwrap();

    assert_eq!(
        paths.probe_live_endpoint().unwrap(),
        LiveEndpointProbe::NotRunning
    );
    assert!(!paths.endpoint_path().exists());
    assert!(!paths.is_daemon_lock_held().unwrap());
}

#[tokio::test]
async fn managed_daemon_exits_after_startup_grace_if_no_client_ever_attaches() {
    let runtime_dir = tempfile::tempdir().unwrap();
    let paths = DaemonPaths::from_runtime_dir(runtime_dir.path().to_path_buf());
    let server_app = test_server_app().await;
    let options = DaemonServerOptions {
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        runtime_dir: Some(runtime_dir.path().to_path_buf()),
        lifecycle: DaemonLifecycleMode::ManagedByLeases {
            startup_grace: Duration::from_millis(120),
            idle_grace: Duration::from_millis(120),
        },
        advertise_endpoint: true,
    };

    let server_task = tokio::spawn(run_http_server(server_app, options));
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("managed daemon should exit if no client attaches within startup grace")
        .unwrap()
        .unwrap();

    assert!(!paths.is_daemon_lock_held().unwrap());
    assert!(!paths.endpoint_path().exists());
}

#[tokio::test]
async fn second_daemon_in_same_runtime_scope_fails_fast_with_already_running() {
    let runtime_dir = tempfile::tempdir().unwrap();
    let paths = DaemonPaths::from_runtime_dir(runtime_dir.path().to_path_buf());

    let app1 = test_server_app().await;
    let shutdown_app1 = Arc::clone(&app1);
    let opts1 = DaemonServerOptions {
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        runtime_dir: Some(runtime_dir.path().to_path_buf()),
        lifecycle: DaemonLifecycleMode::Pinned,
        advertise_endpoint: true,
    };
    let task1 = tokio::spawn(run_http_server(app1, opts1));
    let _endpoint = wait_for_live_endpoint(&paths).await;

    let app2 = test_server_app().await;
    let opts2 = DaemonServerOptions {
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        runtime_dir: Some(runtime_dir.path().to_path_buf()),
        lifecycle: DaemonLifecycleMode::Pinned,
        advertise_endpoint: true,
    };
    let err = run_http_server(app2, opts2).await.unwrap_err();
    assert!(matches!(err, HttpServerError::AlreadyRunning { .. }));

    shutdown_app1.request_shutdown();
    tokio::time::timeout(Duration::from_secs(5), task1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn loopback_host_middleware_rejects_dns_rebinding_hosts() {
    let app = test_server_app().await;
    let daemon = Arc::new(DaemonCoordinator::new(DaemonLifecycleMode::Pinned));
    let router = router_with_daemon(app, daemon, true);

    for rejected_host in ["evil.example:3847", "[::1]:", "[::1]:99999", "127.0.0.1:"] {
        let rejected = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/daemon/status")
                    .header(header::HOST, rejected_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rejected.status(),
            StatusCode::FORBIDDEN,
            "expected forbidden for Host `{rejected_host}`"
        );
    }

    let missing_host = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/daemon/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_host.status(), StatusCode::FORBIDDEN);

    for allowed_host in ["127.0.0.1:3847", "[::1]", "[::1]:3847", "localhost:3847"] {
        let allowed = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/daemon/status")
                    .header(header::HOST, allowed_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            allowed.status(),
            StatusCode::OK,
            "expected allowed for Host `{allowed_host}`"
        );
    }
}
