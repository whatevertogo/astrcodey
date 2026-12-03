//! 服务器组装：路由注册、TCP 启动、`run.json` 写入。

use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
};

use astrcode_protocol::http::RunInfoDto;
use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post, put},
};
use tower_http::cors::{AllowOrigin, CorsLayer};

use super::{
    HttpState,
    auth::{HttpAuth, collect_allowed_origins},
    conversation_timeline::EventLogConversationTimeline,
    routes::{
        config, event_consumers, extensions, filesystem, lifecycle, models, sessions, ui_kit,
    },
    stream,
};
use crate::bootstrap::ServerApp;

const MAX_PROMPT_HTTP_BODY_BYTES: usize = astrcode_runtime::turn_scheduler::MAX_PROMPT_TEXT_BYTES
    + astrcode_core::message_attachment::MAX_ATTACHMENTS
        * astrcode_core::message_attachment::MAX_ATTACHMENT_WIRE_CONTENT_BYTES
    + 64 * 1024;
const RUN_INFO_TEMPFILE_PREFIX: &str = ".run.json.";

/// HTTP server startup and runtime errors.
#[derive(Debug, thiserror::Error)]
pub enum HttpServerError {
    /// I/O error during server operation.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Invalid HTTP authentication configuration.
    #[error("invalid HTTP authentication configuration")]
    Authentication,
    /// A non-loopback listener cannot start without authentication.
    #[error("ASTRCODE_HTTP_TOKEN is required when listening on a non-loopback address")]
    MissingAuthToken,
}

/// Build an axum router for the HTTP/SSE API.
pub fn router(server_app: Arc<ServerApp>) -> Result<Router, HttpServerError> {
    let auth = HttpAuth::from_environment().map_err(|_| HttpServerError::Authentication)?;
    Ok(router_parts(server_app, auth))
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn router_with_token(
    server_app: Arc<ServerApp>,
    token: Option<&str>,
) -> Result<Router, HttpServerError> {
    let auth = HttpAuth::with_token(token.map(str::to_owned))
        .map_err(|_| HttpServerError::Authentication)?;
    Ok(router_parts(server_app, auth))
}

fn router_parts(server_app: Arc<ServerApp>, auth: HttpAuth) -> Router {
    let conversation_timeline = Arc::new(EventLogConversationTimeline::new(Arc::clone(
        server_app.runtime().event_store(),
    )));
    let state = HttpState {
        app: server_app,
        conversation_timeline,
    };

    let allowed_origins = collect_allowed_origins();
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
            "/api/sessions/{id}/conversation",
            get(sessions::conversation_snapshot),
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
        .route("/api/models/current", get(models::get_current_model))
        .route("/api/models", get(models::list_models))
        .route("/api/models/test", post(models::test_model))
        .route("/api/shutdown", post(lifecycle::shutdown))
        .layer(middleware::from_fn_with_state(auth, require_bearer_token));

    let public_extension_http = Router::new()
        .fallback(extensions::dispatch_public_http)
        .layer(DefaultBodyLimit::max(
            astrcode_extension_sdk::extension::MAX_EXTENSION_HTTP_BODY_BYTES,
        ));
    Router::new()
        .merge(management_api)
        .merge(public_extension_http)
        .layer(cors)
        .with_state(state)
}

async fn require_bearer_token(
    State(auth): State<HttpAuth>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if auth.allows(request.headers()) {
        return next.run(request).await;
    }
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn validate_listener_auth(
    addr: std::net::SocketAddr,
    auth: &HttpAuth,
) -> Result<(), HttpServerError> {
    if !addr.ip().is_loopback() && !auth.is_enabled() {
        return Err(HttpServerError::MissingAuthToken);
    }
    Ok(())
}

/// Convenience wrapper: build an axum router and run until graceful shutdown.
pub async fn run_http_server(
    server_app: Arc<ServerApp>,
    addr: std::net::SocketAddr,
) -> Result<(), HttpServerError> {
    let auth = HttpAuth::from_environment().map_err(|_| HttpServerError::Authentication)?;
    validate_listener_auth(addr, &auth)?;

    server_app.initialize().await;
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    let app = router_parts(Arc::clone(&server_app), auth);

    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|error| {
        tracing::error!(%addr, error = %error, "failed to bind HTTP server");
        HttpServerError::Io(error)
    })?;
    let local_addr = listener.local_addr()?;
    let local_port = local_addr.port();
    write_run_info(local_port);
    tracing::info!(%local_addr, "HTTP server ready");
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_token.cancelled().await;
            tracing::info!("graceful shutdown triggered");
        })
        .await;
    server_app.shutdown().await;
    remove_run_info_if_current(local_port);
    result?;
    Ok(())
}

/// 将运行时端口写入 `~/.astrcode/run.json`，供前端 dev server 发现后端地址。
fn write_run_info(port: u16) {
    let dir = astrcode_core::config::defaults::astrcode_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(path = %dir.display(), error = %e, "failed to create astrcode dir for run.json");
        return;
    }
    let path = dir.join("run.json");
    write_run_info_at(&path, port);
}

fn write_run_info_at(path: &Path, port: u16) {
    let run_info = RunInfoDto { port };
    let Ok(content) = serde_json::to_string(&run_info) else {
        tracing::error!("failed to serialize run.json");
        return;
    };
    if let Err(e) = replace_run_info(path, content.as_bytes()) {
        tracing::warn!(path = %path.display(), error = %e, "failed to write run.json");
    }
}

fn replace_run_info(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "run.json path must have a parent directory",
        )
    })?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(RUN_INFO_TEMPFILE_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }

    let mut temporary = builder.tempfile_in(parent)?;
    temporary.write_all(content)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .map(|_| ())
        .map_err(|error| error.error)
}

/// 退出时清理 `run.json`。
fn remove_run_info_if_current(port: u16) {
    let path = astrcode_core::config::defaults::astrcode_dir().join("run.json");
    remove_run_info_if_current_at(&path, port);
}

fn remove_run_info_if_current_at(path: &Path, port: u16) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(run_info) = serde_json::from_str::<RunInfoDto>(&content) else {
        return;
    };
    if run_info.port == port {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use astrcode_protocol::http::RunInfoDto;

    use super::{
        HttpAuth, HttpServerError, RUN_INFO_TEMPFILE_PREFIX,
        remove_run_info_if_current_at, replace_run_info, validate_listener_auth, write_run_info_at,
    };
    use crate::http::auth::HttpAuthError;

    #[test]
    fn run_info_is_replaced_completely_and_removed_only_by_current_server() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run.json");
        fs::write(&path, vec![b'x'; 4096]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        write_run_info_at(&path, 2222);
        let content = fs::read_to_string(&path).unwrap();
        let run_info: RunInfoDto = serde_json::from_str(&content).unwrap();
        assert_eq!(run_info.port, 2222);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let blocked_path = root.path().join("occupied");
        fs::create_dir(&blocked_path).unwrap();
        fs::write(blocked_path.join("old"), "old").unwrap();
        assert!(replace_run_info(&blocked_path, b"new").is_err());
        assert_eq!(fs::read_to_string(blocked_path.join("old")).unwrap(), "old");
        assert!(fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(RUN_INFO_TEMPFILE_PREFIX)
        }));

        remove_run_info_if_current_at(&path, 1111);
        assert!(path.exists());

        remove_run_info_if_current_at(&path, 2222);
        assert!(!path.exists());
    }

    #[test]
    fn non_loopback_listener_requires_authentication() {
        let no_auth = HttpAuth::with_token(None).unwrap();
        assert!(validate_listener_auth("127.0.0.1:3847".parse().unwrap(), &no_auth).is_ok());
        assert!(validate_listener_auth("[::1]:3847".parse().unwrap(), &no_auth).is_ok());
        assert!(matches!(
            validate_listener_auth("0.0.0.0:3847".parse().unwrap(), &no_auth),
            Err(HttpServerError::MissingAuthToken)
        ));
        assert!(matches!(
            validate_listener_auth("[::]:3847".parse().unwrap(), &no_auth),
            Err(HttpServerError::MissingAuthToken)
        ));

        let with_auth = HttpAuth::with_token(Some("test-token".into())).unwrap();
        assert!(validate_listener_auth("0.0.0.0:3847".parse().unwrap(), &with_auth).is_ok());
    }

    #[test]
    fn configured_http_tokens_must_be_valid_bearer_credentials() {
        for invalid in ["", "  ", "with spaces", "\n"] {
            assert!(matches!(
                HttpAuth::with_token(Some(invalid.into())),
                Err(HttpAuthError::InvalidToken)
            ));
        }
    }
}
