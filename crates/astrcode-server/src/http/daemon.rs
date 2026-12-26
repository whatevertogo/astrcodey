//! Shared local daemon lifecycle coordinator, connection-bound client leases, and idle auto-drain.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use astrcode_infra::daemon::{
    BootstrapLockGuard, DAEMON_PROTOCOL_VERSION, DAEMON_SCHEMA_VERSION, DaemonEndpoint, DaemonMode,
    DaemonPaths,
};
use astrcode_protocol::http::{
    DaemonClientCountDto, DaemonClientKindDto, DaemonModeDto, DaemonStatusResponseDto,
};
use axum::{
    extract::Request,
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::Notify;
use uuid::Uuid;

use super::error_response;
use crate::bootstrap::RuntimeApp;

pub const DEFAULT_DAEMON_STARTUP_GRACE: Duration = Duration::from_secs(15);
pub const DEFAULT_DAEMON_IDLE_GRACE: Duration = Duration::from_secs(5);
const DRAIN_BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

/// Lifecycle policy for an HTTP/WS daemon instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonLifecycleMode {
    /// Stays running until explicitly stopped (`SIGINT`, `SIGTERM`, or `POST /api/shutdown`).
    Pinned,
    /// Shuts down cleanly after the last client lease closes and `idle_grace` elapses, or if no
    /// client ever attaches within `startup_grace`.
    ManagedByLeases {
        startup_grace: Duration,
        idle_grace: Duration,
    },
}

impl DaemonLifecycleMode {
    pub fn from_flags(auto_shutdown: bool, startup_grace: Duration, idle_grace: Duration) -> Self {
        if auto_shutdown {
            Self::ManagedByLeases {
                startup_grace,
                idle_grace,
            }
        } else {
            Self::Pinned
        }
    }

    pub fn infra_mode(self) -> DaemonMode {
        match self {
            Self::Pinned => DaemonMode::Pinned,
            Self::ManagedByLeases { .. } => DaemonMode::ManagedByLeases,
        }
    }

    pub fn dto_mode(self) -> DaemonModeDto {
        match self {
            Self::Pinned => DaemonModeDto::Pinned,
            Self::ManagedByLeases { .. } => DaemonModeDto::ManagedByLeases,
        }
    }
}

/// Configuration for running an HTTP/SSE/WS daemon listener.
#[derive(Debug, Clone)]
pub struct DaemonServerOptions {
    pub addr: SocketAddr,
    /// Explicit daemon runtime directory override. When `None`, uses
    /// [`astrcode_infra::daemon::DaemonPaths::for_current_process`].
    pub runtime_dir: Option<PathBuf>,
    pub lifecycle: DaemonLifecycleMode,
    /// Whether to acquire `daemon.lock` and publish `<runtime_dir>/endpoint.json`.
    pub advertise_endpoint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DaemonDrainingError;

struct LeaseRegistry {
    draining: bool,
    had_any_lease: bool,
    leases: HashMap<String, DaemonClientKindDto>,
    drain_bootstrap_lock: Option<BootstrapLockGuard>,
}

/// Coordinates active connection-bound client leases and atomic idle-drain transitions.
pub struct DaemonCoordinator {
    instance_id: String,
    started_at: String,
    app_version: String,
    mode: DaemonLifecycleMode,
    bound_addr: RwLock<Option<SocketAddr>>,
    state: Mutex<LeaseRegistry>,
    lease_change_notify: Notify,
}

impl DaemonCoordinator {
    pub fn new(mode: DaemonLifecycleMode) -> Self {
        Self {
            instance_id: Uuid::new_v4().to_string(),
            started_at: astrcode_core::time::format_rfc3339(jiff::Timestamp::now()),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            mode,
            bound_addr: RwLock::new(None),
            state: Mutex::new(LeaseRegistry {
                draining: false,
                had_any_lease: false,
                leases: HashMap::new(),
                drain_bootstrap_lock: None,
            }),
            lease_change_notify: Notify::new(),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn set_bound_addr(&self, addr: SocketAddr) {
        *self.bound_addr.write() = Some(client_connect_addr(addr));
    }

    pub(crate) fn bound_addr(&self) -> Option<SocketAddr> {
        *self.bound_addr.read()
    }

    pub fn endpoint(&self, local_addr: SocketAddr) -> DaemonEndpoint {
        let connect_addr = client_connect_addr(local_addr);
        DaemonEndpoint {
            schema_version: DAEMON_SCHEMA_VERSION,
            instance_id: self.instance_id.clone(),
            pid: std::process::id(),
            addr: connect_addr.to_string(),
            port: connect_addr.port(),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            app_version: self.app_version.clone(),
            mode: self.mode.infra_mode(),
            started_at: self.started_at.clone(),
        }
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.state.lock().draining
    }

    /// Acquires a connection-bound client lease unless the daemon has already entered draining.
    pub(crate) fn try_acquire_lease(
        self: &Arc<Self>,
        kind: DaemonClientKindDto,
    ) -> Result<DaemonLeaseGuard, DaemonDrainingError> {
        let lease_id = Uuid::new_v4().to_string();
        {
            let mut state = self.state.lock();
            if state.draining {
                return Err(DaemonDrainingError);
            }
            state.had_any_lease = true;
            state.leases.insert(lease_id.clone(), kind);
        }
        self.lease_change_notify.notify_waiters();
        Ok(DaemonLeaseGuard {
            coordinator: Arc::clone(self),
            lease_id,
        })
    }

    pub(crate) fn status_dto(&self) -> DaemonStatusResponseDto {
        let bound = *self.bound_addr.read();
        let (addr, port) = match bound {
            Some(socket) => (socket.to_string(), socket.port()),
            None => (String::new(), 0),
        };
        let state = self.state.lock();
        let mut counts = BTreeMap::<DaemonClientKindDto, usize>::new();
        for &kind in state.leases.values() {
            *counts.entry(kind).or_insert(0) += 1;
        }
        let client_counts = counts
            .into_iter()
            .map(|(kind, count)| DaemonClientCountDto { kind, count })
            .collect();
        DaemonStatusResponseDto {
            instance_id: self.instance_id.clone(),
            pid: std::process::id(),
            addr,
            port,
            protocol_version: DAEMON_PROTOCOL_VERSION,
            app_version: self.app_version.clone(),
            mode: self.mode.dto_mode(),
            active_leases: state.leases.len(),
            client_counts,
            draining: state.draining,
            started_at: self.started_at.clone(),
        }
    }

    /// Atomically transitions to `draining` only if zero client leases remain.
    ///
    /// Retains `bootstrap_lock` until after `server_app.shutdown().await` and `daemon.lock`
    /// release so any client racing to spawn a replacement waits until this instance is fully gone.
    pub(super) fn try_begin_idle_drain(&self, bootstrap_lock: Option<BootstrapLockGuard>) -> bool {
        let mut state = self.state.lock();
        if state.draining || !state.leases.is_empty() {
            return false;
        }
        state.draining = true;
        state.drain_bootstrap_lock = bootstrap_lock;
        drop(state);
        self.lease_change_notify.notify_waiters();
        true
    }

    /// Marks the daemon as draining for explicit shutdown (`POST /api/shutdown`,
    /// `SIGINT`/`SIGTERM`).
    pub(crate) fn force_begin_drain(&self) {
        let mut state = self.state.lock();
        state.draining = true;
        drop(state);
        self.lease_change_notify.notify_waiters();
    }

    pub(super) fn take_drain_bootstrap_lock(&self) -> Option<BootstrapLockGuard> {
        self.state.lock().drain_bootstrap_lock.take()
    }

    fn lease_snapshot(&self) -> (usize, bool, bool) {
        let state = self.state.lock();
        (state.leases.len(), state.had_any_lease, state.draining)
    }

    fn release_lease(&self, lease_id: &str) {
        let should_notify = {
            let mut state = self.state.lock();
            state.leases.remove(lease_id);
            state.leases.is_empty()
        };
        if should_notify {
            self.lease_change_notify.notify_waiters();
        }
    }
}

/// RAII guard representing one live client connection lease.
pub(crate) struct DaemonLeaseGuard {
    coordinator: Arc<DaemonCoordinator>,
    lease_id: String,
}

impl DaemonLeaseGuard {
    pub(crate) fn lease_id(&self) -> &str {
        &self.lease_id
    }
}

impl Drop for DaemonLeaseGuard {
    fn drop(&mut self) {
        self.coordinator.release_lease(&self.lease_id);
    }
}

/// Watches active client leases for `ManagedByLeases` daemons and initiates atomic drain after
/// the grace window expires with zero active clients.
pub(super) async fn run_idle_watcher(
    daemon: Arc<DaemonCoordinator>,
    server_app: Arc<RuntimeApp>,
    paths: Option<DaemonPaths>,
    startup_grace: Duration,
    idle_grace: Duration,
) {
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    loop {
        // Register notification BEFORE inspecting state so no wakeup between check and await is
        // lost.
        let notified = daemon.lease_change_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (active_count, had_any_lease, draining) = daemon.lease_snapshot();
        if draining || shutdown_token.is_cancelled() {
            return;
        }

        if active_count > 0 {
            tokio::select! {
                () = shutdown_token.cancelled() => return,
                () = &mut notified => continue,
            }
        }

        let grace = if had_any_lease {
            idle_grace
        } else {
            startup_grace
        };

        tokio::select! {
            () = shutdown_token.cancelled() => return,
            () = &mut notified => continue,
            () = tokio::time::sleep(grace) => {},
        }

        let bootstrap_lock = match paths.clone() {
            Some(paths) => {
                let acquired = tokio::task::spawn_blocking(move || {
                    paths.acquire_bootstrap_lock(DRAIN_BOOTSTRAP_LOCK_TIMEOUT)
                })
                .await;
                match acquired {
                    Ok(Ok(guard)) => Some(guard),
                    Ok(Err(error)) => {
                        tracing::warn!(
                            %error,
                            "timed out acquiring bootstrap.lock for idle daemon drain; re-checking leases"
                        );
                        continue;
                    },
                    Err(error) => {
                        tracing::warn!(%error, "bootstrap.lock acquisition task failed during idle drain");
                        continue;
                    },
                }
            },
            None => None,
        };

        if !daemon.try_begin_idle_drain(bootstrap_lock) {
            continue;
        }

        if let Some(paths) = paths.as_ref() {
            remove_advertised_endpoint(paths, daemon.instance_id(), "idle drain").await;
        }

        tracing::info!(
            instance_id = daemon.instance_id(),
            had_any_lease,
            "no active daemon client leases remaining after grace window; initiating graceful \
             shutdown"
        );
        server_app.request_shutdown();
        return;
    }
}

pub(in crate::http) async fn remove_advertised_endpoint(
    paths: &DaemonPaths,
    instance_id: &str,
    phase: &'static str,
) {
    let paths = paths.clone();
    let instance_id = instance_id.to_owned();
    let endpoint_path = paths.endpoint_path();
    match tokio::task::spawn_blocking(move || paths.remove_endpoint_if_matching(&instance_id)).await
    {
        Ok(Ok(_)) => {},
        Ok(Err(error)) => {
            tracing::warn!(
                %error,
                path = %endpoint_path.display(),
                "failed to remove daemon endpoint.json during {phase}"
            );
        },
        Err(error) => {
            tracing::warn!(
                %error,
                path = %endpoint_path.display(),
                "endpoint cleanup task failed during {phase}"
            );
        },
    }
}

/// Rejects HTTP requests missing a loopback `Host` / `:authority` or carrying a malformed /
/// non-loopback host when bound to loopback, blocking DNS rebinding attacks.
pub(super) async fn enforce_loopback_host(request: Request, next: Next) -> Response {
    let host_headers = request.headers().get_all(header::HOST);
    let mut host_iter = host_headers.iter();
    match (host_iter.next(), host_iter.next()) {
        (Some(_), Some(_)) => {
            return error_response(
                StatusCode::FORBIDDEN,
                "invalid_host",
                "Duplicate Host headers are not allowed",
            );
        },
        (Some(raw_host), None) => {
            let Ok(host_str) = raw_host.to_str() else {
                return error_response(
                    StatusCode::FORBIDDEN,
                    "invalid_host",
                    "Host header is not valid ASCII",
                );
            };
            if !is_loopback_host_header(host_str) {
                return error_response(
                    StatusCode::FORBIDDEN,
                    "host_not_allowed",
                    "Non-loopback Host header is not allowed on loopback daemon",
                );
            }
        },
        (None, _) => match request.uri().authority() {
            Some(authority) => {
                if !is_loopback_host_header(authority.as_str()) {
                    return error_response(
                        StatusCode::FORBIDDEN,
                        "host_not_allowed",
                        "Non-loopback Host authority is not allowed on loopback daemon",
                    );
                }
            },
            None => {
                return error_response(
                    StatusCode::FORBIDDEN,
                    "missing_host",
                    "Host header is required on loopback daemon",
                );
            },
        },
    }
    next.run(request).await
}

fn client_connect_addr(local_addr: SocketAddr) -> SocketAddr {
    if local_addr.ip().is_unspecified() {
        match local_addr {
            SocketAddr::V4(v4) => SocketAddr::from(([127, 0, 0, 1], v4.port())),
            SocketAddr::V6(v6) => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port())),
        }
    } else {
        local_addr
    }
}

pub(super) fn is_loopback_host_header(raw_host: &str) -> bool {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let after = &rest[end + 1..];
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return false;
            };
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return false;
            }
        }
        &rest[..end]
    } else if let Some((host, port)) = trimmed.rsplit_once(':') {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
        host
    } else {
        trimmed
    };

    host_only.eq_ignore_ascii_case("localhost") || host_only == "127.0.0.1" || host_only == "::1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_host_validation_accepts_local_and_rejects_rebinding_hosts() {
        for allowed in [
            "localhost",
            "localhost:3847",
            "LOCALHOST:5173",
            "127.0.0.1",
            "127.0.0.1:3847",
            "[::1]",
            "[::1]:3847",
        ] {
            assert!(
                is_loopback_host_header(allowed),
                "expected allow: {allowed}"
            );
        }
        for rejected in [
            "",
            "evil.example",
            "evil.example:3847",
            "localhost.evil.com:3847",
            "127.0.0.2:3847",
            "0.0.0.0:3847",
            "[::1]extra",
            "[::1]:",
            "[::1]:99999",
            "[::1]:notaport",
            "127.0.0.1:",
            "127.0.0.1:99999",
            "127.0.0.1:notaport",
        ] {
            assert!(
                !is_loopback_host_header(rejected),
                "expected reject: {rejected}"
            );
        }
    }

    #[test]
    fn coordinator_lease_refcount_blocks_drain_until_last_lease_drops() {
        let coord = Arc::new(DaemonCoordinator::new(DaemonLifecycleMode::from_flags(
            true,
            DEFAULT_DAEMON_STARTUP_GRACE,
            DEFAULT_DAEMON_IDLE_GRACE,
        )));
        let lease_a = coord
            .try_acquire_lease(DaemonClientKindDto::Desktop)
            .unwrap();
        let lease_b = coord.try_acquire_lease(DaemonClientKindDto::Web).unwrap();

        let status = coord.status_dto();
        assert_eq!(status.active_leases, 2);
        assert!(!status.draining);
        assert!(!coord.try_begin_idle_drain(None));

        drop(lease_a);
        assert_eq!(coord.status_dto().active_leases, 1);
        assert!(!coord.try_begin_idle_drain(None));

        drop(lease_b);
        assert_eq!(coord.status_dto().active_leases, 0);
        assert!(coord.try_begin_idle_drain(None));
        assert!(coord.is_draining());
        assert!(coord.try_acquire_lease(DaemonClientKindDto::Cli).is_err());
    }
}
