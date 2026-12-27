use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use astrcode_infra::daemon::{
    DaemonEndpoint, DaemonLeaseHandle, DaemonMode, DaemonPaths, LiveEndpointProbe,
    spawn_detached_command,
};
use serde::Deserialize;
use tauri::{AppHandle, Manager, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::tray::TrayController;

const SIDECAR_NAME: &str = "astrcode-http-server";
pub const DAEMON_RECONNECTED_EVENT: &str = "astrcode://daemon-reconnected";
const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const STARTUP_READY_TIMEOUT: Duration = Duration::from_secs(15);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const ATTACH_MAX_ATTEMPTS: usize = 3;
const STATUS_REQUEST_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_STATUS_RESPONSE_BYTES: usize = 64 * 1024;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(700);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonStatusSnapshot {
    addr: String,
    mode: DaemonMode,
    active_leases: usize,
}

struct ConnectionInner {
    port: i32,
    addr: Option<String>,
    instance_id: Option<String>,
    lease: Option<DaemonLeaseHandle>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartServerResponse {
    port: i32,
}

/// Manages this desktop client's attachment and connection-bound WebSocket lease to the shared
/// AstrCode background daemon.
pub struct DaemonConnectionState {
    attach_lock: tokio::sync::Mutex<()>,
    inner: Mutex<ConnectionInner>,
}

impl DaemonConnectionState {
    pub fn new() -> Self {
        Self {
            attach_lock: tokio::sync::Mutex::new(()),
            inner: Mutex::new(ConnectionInner {
                port: 0,
                addr: None,
                instance_id: None,
                lease: None,
            }),
        }
    }

    /// Attaches to an already-running shared daemon for this runtime scope, or spawns one in
    /// detached auto-shutdown mode if none is running. Holds a connection-bound WebSocket lease
    /// for the lifetime of this desktop process.
    pub async fn attach_or_spawn(&self, app: &AppHandle) -> Result<StartServerResponse, String> {
        let _guard = self.attach_lock.lock().await;

        if let Some((port, addr)) = self.current_live_target()
            && let Some(status) = fetch_daemon_status(&addr).await
        {
            if let Some(tray) = app.try_state::<Arc<TrayController>>() {
                tray.set_connected(
                    &status.addr,
                    mode_label(status.mode),
                    Some(status.active_leases),
                );
            }
            tracing::info!("Reusing attached shared daemon on {addr}");
            return Ok(StartServerResponse { port });
        }

        self.release_lease();

        let paths = DaemonPaths::for_current_process();
        let client_id = format!("desktop-{}", std::process::id());

        // Fast path: probe and attach directly without taking bootstrap.lock.
        if let Some((endpoint, lease)) = try_probe_and_lease(app, &paths, &client_id).await {
            return self.install_attached(app, endpoint, lease).await;
        }

        // Slow path: serialize attach-or-spawn across concurrent clients using bootstrap.lock.
        let mut last_error = String::from("Failed to attach or spawn AstrCode daemon");
        for attempt in 0..ATTACH_MAX_ATTEMPTS {
            let paths_for_lock = paths.clone();
            let bootstrap_guard = match tokio::task::spawn_blocking(move || {
                paths_for_lock.acquire_bootstrap_lock(BOOTSTRAP_LOCK_TIMEOUT)
            })
            .await
            {
                Ok(Ok(guard)) => guard,
                Ok(Err(e)) => {
                    mark_tray_disconnected(app, "后台服务: 启动失败");
                    return Err(format!("Failed to acquire daemon bootstrap lock: {e}"));
                },
                Err(e) => {
                    mark_tray_disconnected(app, "后台服务: 启动失败");
                    return Err(format!("Bootstrap lock task failed: {e}"));
                },
            };

            // Double-check after acquiring bootstrap.lock in case another client just started it.
            if let Some((endpoint, lease)) = try_probe_and_lease(app, &paths, &client_id).await {
                drop(bootstrap_guard);
                return self.install_attached(app, endpoint, lease).await;
            }

            if let Err(err) = spawn_detached_daemon(&paths) {
                mark_tray_disconnected(app, "后台服务: 启动失败");
                return Err(err);
            }

            let deadline = tokio::time::Instant::now() + STARTUP_READY_TIMEOUT;
            let mut acquired = None;
            while tokio::time::Instant::now() < deadline {
                if let Some(LiveEndpointProbe::Live(endpoint)) =
                    probe_live_endpoint_async(&paths).await
                {
                    match connect_desktop_lease(app, &endpoint, &client_id).await {
                        Ok(lease) => {
                            acquired = Some((endpoint, lease));
                            break;
                        },
                        Err(err) => last_error = err,
                    }
                }
                tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
            }

            drop(bootstrap_guard);

            if let Some((endpoint, lease)) = acquired {
                return self.install_attached(app, endpoint, lease).await;
            }

            tracing::warn!(
                attempt = attempt + 1,
                error = %last_error,
                "daemon attach attempt did not complete; retrying"
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        mark_tray_disconnected(app, "后台服务: 启动失败");
        Err(format!(
            "Shared daemon did not become ready within {}s ({last_error})",
            STARTUP_READY_TIMEOUT.as_secs()
        ))
    }

    /// Cleanly drops this desktop app's WebSocket lease without force-killing the shared daemon.
    pub fn release_lease(&self) {
        let lease = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.port = 0;
            inner.addr = None;
            inner.instance_id = None;
            inner.lease.take()
        };
        drop(lease);
    }

    /// Clears connection state only if `instance_id` still matches the currently attached daemon,
    /// returning `true` when the active connection transitioned to disconnected.
    pub(crate) fn on_lease_disconnected(&self, instance_id: &str) -> bool {
        let stale_lease = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.instance_id.as_deref() != Some(instance_id) {
                return false;
            }
            inner.port = 0;
            inner.addr = None;
            inner.instance_id = None;
            inner.lease.take()
        };
        drop(stale_lease);
        true
    }

    /// Explicitly requests the shared daemon to shut down and releases this client's lease.
    pub fn shutdown_daemon_blocking(&self) {
        let addr = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .addr
            .clone();
        self.release_lease();
        if let Some(addr) = addr {
            post_shutdown_blocking(&addr);
        }
    }

    /// Returns the currently attached daemon port when the lease is alive.
    pub(crate) fn current_port(&self) -> Option<u16> {
        let (port, _) = self.current_live_target()?;
        u16::try_from(port).ok()
    }

    fn current_live_target(&self) -> Option<(i32, String)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let alive = inner
            .lease
            .as_ref()
            .is_some_and(DaemonLeaseHandle::is_alive);
        if alive && inner.port > 0 {
            inner.addr.clone().map(|addr| (inner.port, addr))
        } else {
            None
        }
    }

    async fn install_attached(
        &self,
        app: &AppHandle,
        endpoint: DaemonEndpoint,
        lease: DaemonLeaseHandle,
    ) -> Result<StartServerResponse, String> {
        let port = i32::from(endpoint.port);
        let addr = endpoint.addr.clone();
        let lease_id = lease.lease_id().to_owned();
        let (lease_alive, old_lease) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.port = port;
            inner.addr = Some(addr.clone());
            inner.instance_id = Some(endpoint.instance_id.clone());
            let old = inner.lease.replace(lease);
            let alive = inner
                .lease
                .as_ref()
                .is_some_and(DaemonLeaseHandle::is_alive);
            (alive, old)
        };
        drop(old_lease);

        if !lease_alive {
            let _ = self.on_lease_disconnected(&endpoint.instance_id);
            mark_tray_disconnected(app, "后台服务: 已断开");
            return Err(format!(
                "daemon lease disconnected immediately after attaching to {}",
                endpoint.addr
            ));
        }
        if let Some(tray) = app.try_state::<Arc<TrayController>>() {
            if let Some(status) = fetch_daemon_status(&addr).await {
                tray.set_connected(
                    &status.addr,
                    mode_label(status.mode),
                    Some(status.active_leases),
                );
            } else {
                tray.set_connected(&addr, mode_label(endpoint.mode), None);
            }
        }

        tracing::info!(
            addr = %endpoint.addr,
            instance_id = %endpoint.instance_id,
            %lease_id,
            mode = ?endpoint.mode,
            "attached to shared AstrCode daemon"
        );
        Ok(StartServerResponse { port })
    }
}

fn mark_tray_disconnected(app: &AppHandle, label: &str) {
    if let Some(tray) = app.try_state::<Arc<TrayController>>() {
        tray.set_disconnected(label);
    }
}

async fn probe_live_endpoint_async(paths: &DaemonPaths) -> Option<LiveEndpointProbe> {
    let paths = paths.clone();
    match tokio::task::spawn_blocking(move || paths.probe_live_endpoint()).await {
        Ok(Ok(probe)) => Some(probe),
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to probe daemon live endpoint");
            None
        },
        Err(error) => {
            tracing::warn!(%error, "daemon endpoint probe task failed");
            None
        },
    }
}

async fn try_probe_and_lease(
    app: &AppHandle,
    paths: &DaemonPaths,
    client_id: &str,
) -> Option<(DaemonEndpoint, DaemonLeaseHandle)> {
    let Some(LiveEndpointProbe::Live(endpoint)) = probe_live_endpoint_async(paths).await else {
        return None;
    };
    let lease = connect_desktop_lease(app, &endpoint, client_id)
        .await
        .ok()?;
    Some((endpoint, lease))
}

async fn connect_desktop_lease(
    app: &AppHandle,
    endpoint: &DaemonEndpoint,
    client_id: &str,
) -> Result<DaemonLeaseHandle, String> {
    let app_handle = app.clone();
    let instance_id = endpoint.instance_id.clone();
    DaemonLeaseHandle::connect(
        endpoint,
        "desktop",
        Some(client_id),
        Some(Box::new(move || {
            tracing::info!(%instance_id, "shared daemon lease WebSocket closed");
            let is_current = app_handle
                .try_state::<Arc<DaemonConnectionState>>()
                .is_some_and(|state| state.on_lease_disconnected(&instance_id));
            if is_current {
                mark_tray_disconnected(&app_handle, "后台服务: 已断开");
            } else {
                tracing::debug!(
                    %instance_id,
                    "ignoring disconnect callback for superseded daemon lease"
                );
            }
        })),
    )
    .await
}

fn resolve_sidecar_path(program: &str) -> Result<PathBuf, String> {
    let exe_path =
        std::env::current_exe().map_err(|e| format!("Failed to locate current executable: {e}"))?;
    sidecar_path_from_exe(&exe_path, program)
}

fn sidecar_path_from_exe(exe_path: &Path, program: &str) -> Result<PathBuf, String> {
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| "Current executable has no parent directory".to_owned())?;
    // Tauri places sidecars beside the main executable (or one level above `deps` in tests).
    let base_dir = if exe_dir.ends_with("deps") {
        exe_dir.parent().unwrap_or(exe_dir)
    } else {
        exe_dir
    };
    let mut path = base_dir.join(program);
    #[cfg(windows)]
    {
        let already_exe = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        if !already_exe {
            path.as_mut_os_string().push(".exe");
        }
    }
    #[cfg(not(windows))]
    {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            path.set_extension("");
        }
    }
    Ok(path)
}

fn spawn_detached_daemon(paths: &DaemonPaths) -> Result<(), String> {
    let sidecar_path = resolve_sidecar_path(SIDECAR_NAME)
        .map_err(|e| format!("Failed to resolve sidecar `{SIDECAR_NAME}`: {e}"))?;
    let mut std_cmd = std::process::Command::new(sidecar_path);
    std_cmd.args([
        "--addr",
        "127.0.0.1:0",
        "--auto-shutdown",
        "--runtime-dir",
        &paths.root().to_string_lossy(),
    ]);

    let pid = spawn_detached_command(&mut std_cmd)
        .map_err(|e| format!("Failed to spawn detached `{SIDECAR_NAME}` daemon: {e}"))?;
    tracing::info!(
        pid,
        runtime_dir = %paths.root().display(),
        "spawned detached AstrCode background daemon"
    );
    Ok(())
}

async fn fetch_daemon_status(addr: &str) -> Option<DaemonStatusSnapshot> {
    let socket_addr: SocketAddr = addr.parse().ok()?;
    tokio::time::timeout(STATUS_REQUEST_TIMEOUT, async move {
        let mut stream = tokio::net::TcpStream::connect(socket_addr).await.ok()?;
        let request =
            format!("GET /api/daemon/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;

        let mut raw = Vec::new();
        let limit = (MAX_STATUS_RESPONSE_BYTES as u64).saturating_add(1);
        stream.take(limit).read_to_end(&mut raw).await.ok()?;
        if raw.len() > MAX_STATUS_RESPONSE_BYTES {
            return None;
        }
        parse_http_json_response(&raw)
    })
    .await
    .ok()
    .flatten()
}

fn parse_http_json_response<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Option<T> {
    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let headers = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = headers.split("\r\n");
    let status_line = lines.next()?;
    let status_code: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    if !(200..300).contains(&status_code) {
        return None;
    }

    let is_chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    });

    let body = &raw[header_end + 4..];
    if is_chunked {
        let decoded = decode_chunked_body(body)?;
        serde_json::from_slice(&decoded).ok()
    } else {
        serde_json::from_slice(body).ok()
    }
}

fn decode_chunked_body(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = rest.windows(2).position(|window| window == b"\r\n")?;
        let size_line = std::str::from_utf8(&rest[..crlf]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        rest = &rest[crlf + 2..];
        if size == 0 {
            return Some(out);
        }
        let chunk_end = size.checked_add(2)?;
        if rest.len() < chunk_end || &rest[size..chunk_end] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[chunk_end..];
    }
}

fn mode_label(mode: DaemonMode) -> &'static str {
    match mode {
        DaemonMode::Pinned => "常驻",
        DaemonMode::ManagedByLeases => "按需托管",
    }
}

fn post_shutdown_blocking(addr: &str) {
    let Ok(socket_addr) = addr.parse::<SocketAddr>() else {
        return;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&socket_addr, SHUTDOWN_TIMEOUT) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(SHUTDOWN_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SHUTDOWN_TIMEOUT));
    let request = format!(
        "POST /api/shutdown HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: \
         close\r\n\r\n"
    );
    let _ = stream.write_all(request.as_bytes());
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
}

#[tauri::command]
pub async fn start_server(
    app: AppHandle,
    state: State<'_, Arc<DaemonConnectionState>>,
) -> Result<StartServerResponse, String> {
    state.attach_or_spawn(&app).await
}

#[tauri::command]
pub async fn select_directory(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |path| {
        let _ = tx.send(path.map(|p| p.to_string()));
    });
    rx.await.map_err(|_| "dialog cancelled".to_string())
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let validated = crate::external_url::ValidatedExternalUrl::parse(&url)
        .map_err(|error| error.to_string())?;
    crate::external_url::open_url_async(validated).await
}

#[tauri::command]
pub fn minimize_window(window: tauri::WebviewWindow) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn maximize_window(window: tauri::WebviewWindow) -> Result<(), String> {
    let is_max = window.is_maximized().map_err(|e| e.to_string())?;
    if is_max {
        window.unmaximize().map_err(|e| e.to_string())
    } else {
        window.maximize().map_err(|e| e.to_string())
    }
}

#[tauri::command]
pub fn close_window(
    window: tauri::WebviewWindow,
    tray: State<'_, Arc<TrayController>>,
    daemon: State<'_, Arc<DaemonConnectionState>>,
) -> Result<(), String> {
    if tray.is_available() {
        window.hide().map_err(|e| e.to_string())?;
    } else {
        tray.mark_quitting();
        daemon.release_lease();
        window.app_handle().exit(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_lease_disconnected_ignores_stale_instance_and_clears_matching_instance() {
        let state = DaemonConnectionState::new();
        assert!(!state.on_lease_disconnected("inst-none"));

        {
            let mut inner = state.inner.lock().unwrap();
            inner.port = 3847;
            inner.addr = Some("127.0.0.1:3847".to_owned());
            inner.instance_id = Some("inst-2".to_owned());
        }

        // A disconnect notification for an older daemon instance must not clobber the active one.
        assert!(!state.on_lease_disconnected("inst-1"));
        {
            let inner = state.inner.lock().unwrap();
            assert_eq!(inner.port, 3847);
            assert_eq!(inner.addr.as_deref(), Some("127.0.0.1:3847"));
            assert_eq!(inner.instance_id.as_deref(), Some("inst-2"));
        }

        // A disconnect notification for the active instance clears state cleanly.
        assert!(state.on_lease_disconnected("inst-2"));
        {
            let inner = state.inner.lock().unwrap();
            assert_eq!(inner.port, 0);
            assert!(inner.addr.is_none());
            assert!(inner.instance_id.is_none());
        }

        // Repeated disconnect for the already-cleared instance is a no-op.
        assert!(!state.on_lease_disconnected("inst-2"));
    }

    #[test]
    fn release_lease_clears_instance_id_and_connection_fields() {
        let state = DaemonConnectionState::new();
        {
            let mut inner = state.inner.lock().unwrap();
            inner.port = 4000;
            inner.addr = Some("127.0.0.1:4000".to_owned());
            inner.instance_id = Some("inst-active".to_owned());
        }

        state.release_lease();
        let inner = state.inner.lock().unwrap();
        assert_eq!(inner.port, 0);
        assert!(inner.addr.is_none());
        assert!(inner.instance_id.is_none());
        assert!(inner.lease.is_none());
    }

    #[test]
    fn daemon_status_snapshot_deserializes_camel_case_and_formats_mode_labels() {
        let snapshot: DaemonStatusSnapshot = serde_json::from_str(
            r#"{"addr":"127.0.0.1:3847","mode":"managedByLeases","activeLeases":2}"#,
        )
        .unwrap();
        assert_eq!(snapshot.addr, "127.0.0.1:3847");
        assert_eq!(snapshot.mode, DaemonMode::ManagedByLeases);
        assert_eq!(snapshot.active_leases, 2);
        assert_eq!(mode_label(DaemonMode::Pinned), "常驻");
        assert_eq!(mode_label(DaemonMode::ManagedByLeases), "按需托管");
    }

    #[test]
    fn probe_live_endpoint_async_handles_missing_runtime_dir_on_blocking_pool() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::from_runtime_dir(dir.path().to_path_buf());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let probe = rt.block_on(probe_live_endpoint_async(&paths));
        assert_eq!(probe, Some(LiveEndpointProbe::NotRunning));
    }

    #[test]
    fn sidecar_path_resolves_beside_executable_and_steps_out_of_deps() {
        let normal =
            sidecar_path_from_exe(Path::new("/app/bin/astrcode-desktop"), SIDECAR_NAME).unwrap();
        let from_deps = sidecar_path_from_exe(
            Path::new("/target/debug/deps/astrcode-desktop-abc"),
            SIDECAR_NAME,
        )
        .unwrap();

        #[cfg(windows)]
        {
            assert_eq!(normal, Path::new("/app/bin/astrcode-http-server.exe"));
            assert_eq!(
                from_deps,
                Path::new("/target/debug/astrcode-http-server.exe")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(normal, Path::new("/app/bin/astrcode-http-server"));
            assert_eq!(from_deps, Path::new("/target/debug/astrcode-http-server"));
        }
    }

    #[test]
    fn fetch_daemon_status_parses_plain_and_chunked_responses_and_rejects_errors() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let body = r#"{"addr":"127.0.0.1:3847","mode":"pinned","activeLeases":3}"#;
        let plain = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: \
             close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            body.len(),
            body
        );
        let server_err =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

        rt.block_on(async {
            for (raw_resp, expect_ok) in [
                (plain, true),
                (chunked, true),
                (server_err.to_owned(), false),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap().to_string();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 512];
                    let _ = socket.read(&mut req_buf).await;
                    socket.write_all(raw_resp.as_bytes()).await.unwrap();
                    let _ = socket.shutdown().await;
                });

                let parsed = fetch_daemon_status(&addr).await;
                server.await.unwrap();
                if expect_ok {
                    let snap = parsed.expect("expected valid status snapshot");
                    assert_eq!(snap.addr, "127.0.0.1:3847");
                    assert_eq!(snap.mode, DaemonMode::Pinned);
                    assert_eq!(snap.active_leases, 3);
                } else {
                    assert!(parsed.is_none());
                }
            }
        });
    }

    #[test]
    fn decode_chunked_body_rejects_overflowing_chunk_size_without_panicking() {
        let payload = format!("{:x}\r\nhello\r\n0\r\n\r\n", usize::MAX);
        assert!(decode_chunked_body(payload.as_bytes()).is_none());
    }
}
