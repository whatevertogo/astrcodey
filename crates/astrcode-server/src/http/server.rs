//! 服务器组装：路由注册、TCP 启动、共享 daemon 锁与 `endpoint.json` 发布。

use std::{path::PathBuf, sync::Arc};

use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    http::{Method, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, delete, get, post, put},
};
use tower_http::cors::{AllowOrigin, CorsLayer};

use super::{
    HttpState,
    auth::{collect_allowed_origins, enforce_allowed_http_origin},
    conversation_timeline::{
        ConversationTimelineReader, EventLogConversationTimeline,
        sqlite::SqliteConversationTimeline,
    },
    daemon::{
        DaemonCoordinator, DaemonLifecycleMode, DaemonServerOptions, enforce_loopback_host,
        run_idle_watcher,
    },
    routes::{
        acp, config, daemon as daemon_routes, event_consumers, extensions, filesystem, models,
        sessions, ui_kit, workspace,
    },
    stream,
};
use crate::bootstrap::ServerApp;

pub(in crate::http) const MAX_PROMPT_HTTP_BODY_BYTES: usize =
    astrcode_runtime::turn_scheduler::MAX_PROMPT_TEXT_BYTES
        + astrcode_core::message_attachment::MAX_ATTACHMENTS
            * astrcode_core::message_attachment::MAX_ATTACHMENT_WIRE_CONTENT_BYTES
        + 64 * 1024;

/// HTTP server startup and runtime errors.
#[derive(Debug, thiserror::Error)]
pub enum HttpServerError {
    /// I/O error during server operation.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Another daemon instance already holds `daemon.lock` for this runtime scope.
    #[error("another AstrCode daemon is already running for runtime scope {}", runtime_dir.display())]
    AlreadyRunning { runtime_dir: PathBuf },
}

/// Build an axum router for the HTTP/SSE API with a default pinned daemon coordinator.
pub fn router(server_app: Arc<ServerApp>) -> Router {
    router_with_daemon(
        server_app,
        Arc::new(DaemonCoordinator::new(DaemonLifecycleMode::Pinned)),
        false,
    )
}

fn build_conversation_timeline(
    event_store: Arc<dyn astrcode_storage::SessionStore>,
) -> Arc<dyn ConversationTimelineReader> {
    if std::env::var("ASTRCODE_TIMELINE_BACKEND")
        .ok()
        .is_some_and(|value| value.eq_ignore_ascii_case("jsonl"))
    {
        return Arc::new(EventLogConversationTimeline::new(event_store));
    }
    #[cfg(any(test, feature = "testing"))]
    {
        Arc::new(SqliteConversationTimeline::in_memory(event_store))
    }
    #[cfg(not(any(test, feature = "testing")))]
    {
        let projects_base = astrcode_core::config::defaults::astrcode_dir().join("projects");
        Arc::new(SqliteConversationTimeline::open_in_projects_dir(
            &projects_base,
            event_store,
        ))
    }
}

/// Build an axum router wired to an explicit [`DaemonCoordinator`] and optional loopback `Host`
/// validation (blocking DNS rebinding).
pub fn router_with_daemon(
    server_app: Arc<ServerApp>,
    daemon: Arc<DaemonCoordinator>,
    enforce_loopback_host_header: bool,
) -> Router {
    let conversation_timeline =
        build_conversation_timeline(Arc::clone(server_app.runtime().event_store()));
    let allowed_origins = collect_allowed_origins();
    let state = HttpState {
        app: server_app,
        daemon,
        conversation_timeline,
        allowed_origins: Arc::from(allowed_origins.clone()),
    };

    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(allowed_origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::CACHE_CONTROL,
        ]);

    let management_api = Router::new()
        .route(
            "/api/sessions",
            post(sessions::create_session).get(sessions::list_sessions),
        )
        .route(
            "/api/sessions/{id}/conversation/state",
            get(sessions::conversation_state),
        )
        .route(
            "/api/sessions/{id}/conversation/items",
            get(sessions::conversation_items),
        )
        .route(
            "/api/sessions/{id}/blobs/{blob_id}",
            get(sessions::get_session_blob),
        )
        .route(
            "/api/sessions/{id}/tools",
            put(sessions::configure_session_tools),
        )
        .route(
            "/api/sessions/{id}/model",
            get(sessions::get_session_model).put(sessions::configure_session_model),
        )
        .route("/api/sessions/{id}/stream", get(stream::session_stream))
        .route(
            "/api/sessions/{id}/event-consumers",
            get(event_consumers::list_event_consumers),
        )
        .route(
            "/api/sessions/{id}/event-consumers/control",
            post(event_consumers::control_event_consumer),
        )
        .route(
            "/api/sessions/{id}/prompt",
            post(sessions::submit_prompt).layer(DefaultBodyLimit::max(MAX_PROMPT_HTTP_BODY_BYTES)),
        )
        .route(
            "/api/sessions/{id}/inject",
            post(sessions::inject_message).layer(DefaultBodyLimit::max(MAX_PROMPT_HTTP_BODY_BYTES)),
        )
        .route(
            "/api/sessions/{id}/approve",
            post(sessions::resolve_tool_approval),
        )
        .route("/api/sessions/{id}/commands", get(sessions::list_commands))
        .route(
            "/api/sessions/{id}/commands/{name}/complete",
            post(sessions::complete_command),
        )
        .route(
            "/api/sessions/{id}/commands/{name}",
            post(sessions::invoke_command),
        )
        .route(
            "/api/sessions/{id}/compact",
            post(sessions::compact_session),
        )
        .route("/api/sessions/{id}/abort", post(sessions::abort_session))
        .route("/api/sessions/{id}/fork", post(sessions::fork_session))
        .route("/api/sessions/{id}", delete(sessions::delete_session))
        .route(
            "/api/sessions/{id}/workspace/tree",
            get(workspace::list_tree),
        )
        .route(
            "/api/sessions/{id}/workspace/file",
            get(workspace::read_file)
                .put(workspace::write_file)
                .layer(DefaultBodyLimit::max(
                    astrcode_runtime::workspace::MAX_WORKSPACE_WRITE_BYTES + 64 * 1024,
                )),
        )
        .route(
            "/api/sessions/{id}/workspace/search",
            get(workspace::search_files),
        )
        .route(
            "/api/sessions/{id}/workspace/changes",
            get(workspace::list_changes),
        )
        .route(
            "/api/sessions/{id}/workspace/diff",
            get(workspace::file_diff),
        )
        .route("/api/projects", delete(sessions::delete_project))
        .route(
            "/api/fs/directories",
            get(filesystem::list_directories).post(filesystem::create_directory),
        )
        .route("/api/config", get(config::get_config))
        .route(
            "/api/config/provider-catalog",
            get(config::get_provider_catalog),
        )
        .route("/api/config/profiles/remove", post(config::remove_profile))
        .route(
            "/api/config/profiles/upsert",
            post(config::upsert_profile_route),
        )
        .route(
            "/api/config/profiles/fetch-models",
            post(config::fetch_profile_models),
        )
        .route("/api/config/reload", post(config::reload_config))
        .route(
            "/api/config/active-selection",
            post(config::update_active_selection),
        )
        .route(
            "/api/config/model-options",
            post(config::update_model_options),
        )
        .route("/api/extensions", get(extensions::list_extensions))
        .route(
            "/api/extensions/reload",
            post(extensions::reload_extensions),
        )
        .route("/api/extensions/set-enabled", post(extensions::set_enabled))
        .route(
            "/api/extensions/{extension_id}/config",
            get(extensions::get_extension_config).post(extensions::update_extension_config),
        )
        .route(
            "/api/extensions/{extension_id}/ui/{*asset}",
            get(extensions::serve_workbench_asset),
        )
        .route(
            "/api/extensions/{extension_id}/{*path}",
            any(extensions::dispatch_authenticated_http),
        )
        .route("/api/ui-kit/astrcode-ui.css", get(ui_kit::serve_css))
        .route(
            "/api/ui-kit/astrcode-bridge.js",
            get(ui_kit::serve_bridge_js),
        )
        .route("/api/acp", get(acp::upgrade_acp_websocket))
        .route("/api/daemon/status", get(daemon_routes::daemon_status))
        .route(
            "/api/daemon/lease",
            get(daemon_routes::upgrade_daemon_lease_websocket),
        )
        .route("/api/models/current", get(models::get_current_model))
        .route("/api/models", get(models::list_models))
        .route("/api/models/test", post(models::test_model))
        .route("/api/shutdown", post(shutdown));

    let public_extension_http = Router::new()
        .fallback(extensions::dispatch_public_http)
        .layer(DefaultBodyLimit::max(
            astrcode_extension_sdk::extension::MAX_EXTENSION_HTTP_BODY_BYTES,
        ));
    let router = Router::new()
        .merge(management_api)
        .merge(public_extension_http)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_allowed_http_origin,
        ))
        .layer(cors)
        .with_state(state);
    if enforce_loopback_host_header {
        router.layer(middleware::from_fn(enforce_loopback_host))
    } else {
        router
    }
}

/// Run the HTTP/SSE/WS daemon with explicit lifecycle and runtime discovery options.
pub async fn run_http_server(
    server_app: Arc<ServerApp>,
    options: DaemonServerOptions,
) -> Result<(), HttpServerError> {
    let advertised_paths = options
        .advertise_endpoint
        .then(|| astrcode_infra::daemon::DaemonPaths::resolve(options.runtime_dir.clone()));
    let daemon_lock = match advertised_paths.as_ref() {
        Some(paths) => {
            let paths_clone = paths.clone();
            let acquired =
                tokio::task::spawn_blocking(move || paths_clone.try_acquire_daemon_lock())
                    .await
                    .map_err(std::io::Error::other)??;
            let Some(guard) = acquired else {
                return Err(HttpServerError::AlreadyRunning {
                    runtime_dir: paths.root().to_path_buf(),
                });
            };
            Some(guard)
        },
        None => None,
    };

    if !options.addr.ip().is_loopback() {
        tracing::warn!(
            addr = %options.addr,
            "HTTP server has no authentication and is binding to a non-loopback address"
        );
    }

    server_app.initialize().await;
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    let daemon = Arc::new(DaemonCoordinator::new(options.lifecycle));

    let listener = tokio::net::TcpListener::bind(options.addr)
        .await
        .map_err(|error| {
            tracing::error!("failed to bind HTTP server at {}: {error}", options.addr);
            HttpServerError::Io(error)
        })?;
    let local_addr = listener.local_addr()?;
    daemon.set_bound_addr(local_addr);

    let app = router_with_daemon(
        Arc::clone(&server_app),
        Arc::clone(&daemon),
        options.addr.ip().is_loopback(),
    );

    if let Some(paths) = advertised_paths.as_ref() {
        let endpoint = daemon.endpoint(local_addr);
        let paths_clone = paths.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || paths_clone.write_endpoint(&endpoint))
                .await
                .map_err(std::io::Error::other)
                .and_then(|res| res)
        {
            tracing::warn!(
                path = %paths.endpoint_path().display(),
                %error,
                "failed to publish daemon endpoint.json"
            );
        }
    }

    let idle_watcher = match options.lifecycle {
        DaemonLifecycleMode::Pinned => None,
        DaemonLifecycleMode::ManagedByLeases {
            startup_grace,
            idle_grace,
        } => Some(tokio::spawn(run_idle_watcher(
            Arc::clone(&daemon),
            Arc::clone(&server_app),
            advertised_paths.clone(),
            startup_grace,
            idle_grace,
        ))),
    };

    tracing::info!(
        addr = %local_addr,
        instance_id = daemon.instance_id(),
        mode = ?options.lifecycle,
        "HTTP daemon ready at http://{local_addr}"
    );
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_token.cancelled().await;
            tracing::info!("graceful shutdown triggered");
        })
        .await;

    if let Some(watcher) = idle_watcher {
        watcher.abort();
        let _ = watcher.await;
    }

    daemon.force_begin_drain();
    server_app.shutdown().await;

    if let Some(paths) = advertised_paths.clone() {
        let instance_id = daemon.instance_id().to_owned();
        let endpoint_path = paths.endpoint_path().to_path_buf();
        match tokio::task::spawn_blocking(move || paths.remove_endpoint_if_matching(&instance_id))
            .await
        {
            Ok(Ok(_)) => {},
            Ok(Err(error)) => {
                tracing::warn!(
                    path = %endpoint_path.display(),
                    %error,
                    "failed to remove daemon endpoint.json during shutdown"
                );
            },
            Err(error) => {
                tracing::warn!(
                    path = %endpoint_path.display(),
                    %error,
                    "endpoint cleanup task failed during shutdown"
                );
            },
        }
    }

    // Lock release ordering invariant: release `daemon.lock` before releasing any idle-drain
    // `bootstrap.lock` so a waiting client immediately sees a free `daemon.lock`.
    drop(daemon_lock);
    drop(daemon.take_drain_bootstrap_lock());

    result?;
    Ok(())
}

/// Spawns a background task that triggers graceful [`ServerApp`] shutdown on `SIGINT` / `SIGTERM`.
pub fn spawn_shutdown_signal_listener(server_app: Arc<ServerApp>) {
    tokio::spawn(async move {
        let shutdown_token = server_app.runtime().shutdown_token().clone();
        #[cfg(unix)]
        let mut sigterm =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => Some(signal),
                Err(error) => {
                    tracing::warn!(%error, "failed to install SIGTERM listener");
                    None
                },
            };

        #[cfg(unix)]
        tokio::select! {
            () = shutdown_token.cancelled() => return,
            res = tokio::signal::ctrl_c() => {
                if let Err(error) = res {
                    tracing::warn!(%error, "ctrl_c listener failed");
                    return;
                }
                tracing::info!("received SIGINT; requesting graceful daemon shutdown");
            },
            _ = async {
                match sigterm.as_mut() {
                    Some(signal) => {
                        signal.recv().await;
                    },
                    None => std::future::pending::<()>().await,
                }
            } => {
                tracing::info!("received SIGTERM; requesting graceful daemon shutdown");
            }
        }

        #[cfg(not(unix))]
        tokio::select! {
            () = shutdown_token.cancelled() => return,
            res = tokio::signal::ctrl_c() => {
                if let Err(error) = res {
                    tracing::warn!(%error, "ctrl_c listener failed");
                    return;
                }
                tracing::info!("received Ctrl+C; requesting graceful daemon shutdown");
            },
        }

        server_app.request_shutdown();
    });
}

async fn shutdown(State(state): State<HttpState>) -> Response {
    tracing::info!("shutdown requested via HTTP");
    state.daemon.force_begin_drain();
    state.app.request_shutdown();
    StatusCode::NO_CONTENT.into_response()
}
