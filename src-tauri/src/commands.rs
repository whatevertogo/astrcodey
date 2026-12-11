use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

use astrcode_infra::daemon::{
    DaemonEndpoint, DaemonLeaseHandle, DaemonMode, DaemonPaths, LiveEndpointProbe,
    spawn_detached_command,
};
use serde::Deserialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_shell::ShellExt;

use crate::tray::TrayController;

const SIDECAR_NAME: &str = "astrcode-http-server";
pub const DAEMON_RECONNECTED_EVENT: &str = "astrcode://daemon-reconnected";
const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const STARTUP_READY_TIMEOUT: Duration = Duration::from_secs(15);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const ATTACH_MAX_ATTEMPTS: usize = 3;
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
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(800))
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {e}"))?;

        if let Some((port, addr)) = self.current_live_target()
            && let Some(status) = fetch_daemon_status(&client, &addr).await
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
            return Ok(self.install_attached(app, &client, endpoint, lease).await);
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
                return Ok(self.install_attached(app, &client, endpoint, lease).await);
            }

            if let Err(err) = spawn_detached_daemon(app, &paths) {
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
                return Ok(self.install_attached(app, &client, endpoint, lease).await);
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
        client: &reqwest::Client,
        endpoint: DaemonEndpoint,
        lease: DaemonLeaseHandle,
    ) -> StartServerResponse {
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
        } else if let Some(tray) = app.try_state::<Arc<TrayController>>() {
            if let Some(status) = fetch_daemon_status(client, &addr).await {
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
        StartServerResponse { port }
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

fn spawn_detached_daemon(app: &AppHandle, paths: &DaemonPaths) -> Result<(), String> {
    let sidecar_cmd = app
        .shell()
        .sidecar(SIDECAR_NAME)
        .map_err(|e| format!("Failed to resolve sidecar `{SIDECAR_NAME}`: {e}"))?
        .args([
            "--addr",
            "127.0.0.1:0",
            "--auto-shutdown",
            "--runtime-dir",
            &paths.root().to_string_lossy(),
        ]);

    let mut std_cmd: std::process::Command = sidecar_cmd.into();
    let pid = spawn_detached_command(&mut std_cmd)
        .map_err(|e| format!("Failed to spawn detached `{SIDECAR_NAME}` daemon: {e}"))?;
    tracing::info!(
        pid,
        runtime_dir = %paths.root().display(),
        "spawned detached AstrCode background daemon"
    );
    Ok(())
}

async fn fetch_daemon_status(client: &reqwest::Client, addr: &str) -> Option<DaemonStatusSnapshot> {
    let response = client
        .get(format!("http://{addr}/api/daemon/status"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<DaemonStatusSnapshot>().await.ok()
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
}
