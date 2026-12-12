//! HTTP/SSE and WebSocket ACP daemon binary (used by desktop auto-spawn and standalone hosting).

#![windows_subsystem = "windows"]

use std::{net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc, time::Duration};

use astrcode_extension_sdk::transport::{TransportFeature, TransportProfile};
use astrcode_server::http::{
    DEFAULT_DAEMON_IDLE_GRACE, DEFAULT_DAEMON_STARTUP_GRACE, DaemonLifecycleMode,
    DaemonServerOptions, HttpServerError, run_http_server, spawn_shutdown_signal_listener,
};

struct HttpMainArgs {
    addr: SocketAddr,
    auto_shutdown: bool,
    idle_grace: Duration,
    startup_grace: Duration,
    runtime_dir: Option<PathBuf>,
}

fn parse_bool_env(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn parse_ms_env(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
}

fn parse_args() -> Result<HttpMainArgs, String> {
    let mut addr: SocketAddr = std::env::var("ASTRCODE_HTTP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3847".into())
        .parse()
        .map_err(|error| format!("Invalid ASTRCODE_HTTP_ADDR: {error}"))?;
    let mut auto_shutdown = parse_bool_env("ASTRCODE_DAEMON_AUTO_SHUTDOWN");
    let mut idle_grace =
        parse_ms_env("ASTRCODE_DAEMON_IDLE_GRACE_MS").unwrap_or(DEFAULT_DAEMON_IDLE_GRACE);
    let mut startup_grace =
        parse_ms_env("ASTRCODE_DAEMON_STARTUP_GRACE_MS").unwrap_or(DEFAULT_DAEMON_STARTUP_GRACE);
    let mut runtime_dir: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--addr requires a SocketAddr value".to_owned())?;
                addr = raw
                    .parse()
                    .map_err(|error| format!("invalid --addr `{raw}`: {error}"))?;
            },
            "--auto-shutdown" => {
                auto_shutdown = true;
            },
            "--pinned" => {
                auto_shutdown = false;
            },
            "--idle-grace-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--idle-grace-ms requires a millisecond value".to_owned())?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|error| format!("invalid --idle-grace-ms `{raw}`: {error}"))?;
                idle_grace = Duration::from_millis(ms);
            },
            "--startup-grace-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--startup-grace-ms requires a millisecond value".to_owned())?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|error| format!("invalid --startup-grace-ms `{raw}`: {error}"))?;
                startup_grace = Duration::from_millis(ms);
            },
            "--runtime-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--runtime-dir requires a path value".to_owned())?;
                runtime_dir = Some(PathBuf::from(raw));
            },
            other => {
                return Err(format!("unknown argument `{other}`"));
            },
        }
    }

    Ok(HttpMainArgs {
        addr,
        auto_shutdown,
        idle_grace,
        startup_grace,
        runtime_dir,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let _guard = astrcode_infra::log::init();
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::from(2);
        },
    };
    tracing::info!(
        addr = %args.addr,
        auto_shutdown = args.auto_shutdown,
        "astrcode-http-server starting"
    );

    let server_app = match astrcode_server::bootstrap::bootstrap_with(
        astrcode_server::bootstrap::BootstrapOptions {
            transport_profile: TransportProfile::new([TransportFeature::AuthenticatedHttp]),
            ..Default::default()
        },
    )
    .await
    {
        Ok(runtime) => astrcode_server::bootstrap::RuntimeApp::new(Arc::new(runtime)),
        Err(error) => {
            tracing::error!("Bootstrap failed: {error}");
            return ExitCode::FAILURE;
        },
    };

    spawn_shutdown_signal_listener(Arc::clone(&server_app));

    let options = DaemonServerOptions {
        addr: args.addr,
        runtime_dir: args.runtime_dir,
        lifecycle: DaemonLifecycleMode::from_flags(
            args.auto_shutdown,
            args.startup_grace,
            args.idle_grace,
        ),
        advertise_endpoint: true,
    };

    if let Err(error) = run_http_server(server_app, options).await {
        match error {
            HttpServerError::AlreadyRunning { runtime_dir } => {
                tracing::info!(
                    runtime_dir = %runtime_dir.display(),
                    "another AstrCode daemon already owns this runtime scope; exiting cleanly"
                );
                return ExitCode::SUCCESS;
            },
            other => {
                tracing::error!("HTTP server failed: {other}");
                return ExitCode::FAILURE;
            },
        }
    }

    ExitCode::SUCCESS
}
