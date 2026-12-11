//! Process-level daemon runtime discovery, dual-lock coordination, and detached launch primitives.
//!
//! All volatile runtime state lives under the scoped OS runtime directory resolved by
//! [`crate::paths::daemon_runtime_dir`], never inside `~/.astrcode`:
//! - `daemon.lock`: exclusively held by the live daemon from startup until exit (liveness truth).
//! - `bootstrap.lock`: briefly held during client attach-or-spawn slow paths and daemon drain
//!   transitions to prevent startup thundering herds and shutdown-vs-reconnect ABA races.
//! - `endpoint.json`: atomically written endpoint metadata validated against `daemon.lock`.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

/// Schema version of `endpoint.json`.
pub const DAEMON_SCHEMA_VERSION: u32 = 1;
/// Wire protocol version negotiated between clients and the shared daemon.
pub const DAEMON_PROTOCOL_VERSION: u32 = 1;

const BOOTSTRAP_LOCK_FILE: &str = "bootstrap.lock";
const DAEMON_LOCK_FILE: &str = "daemon.lock";
const ENDPOINT_FILE: &str = "endpoint.json";
const DESKTOP_LOCK_FILE: &str = "desktop.lock";
const DESKTOP_INSTANCE_FILE: &str = "desktop-instance.json";
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Lifecycle policy of a running daemon instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DaemonMode {
    /// Stays alive until explicitly stopped (`SIGINT`, `SIGTERM`, or `POST /api/shutdown`).
    Pinned,
    /// Automatically drains and exits after the last client lease disconnects and the idle grace
    /// window expires.
    ManagedByLeases,
}

/// Atomic discovery metadata written to `<runtime_dir>/endpoint.json` while `daemon.lock` is held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpoint {
    pub schema_version: u32,
    pub instance_id: String,
    pub pid: u32,
    pub addr: String,
    pub port: u16,
    pub protocol_version: u32,
    pub app_version: String,
    pub mode: DaemonMode,
    pub started_at: String,
}

impl DaemonEndpoint {
    /// Returns the HTTP base URL (`http://127.0.0.1:<port>` or `http://<addr>`).
    pub fn http_base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns the WebSocket lease URL for the given client kind and optional client identifier.
    pub fn lease_ws_url(&self, client_kind: &str, client_id: Option<&str>) -> String {
        let kind = percent_encode_query_component(client_kind);
        match client_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                let id = percent_encode_query_component(id);
                format!(
                    "ws://{}/api/daemon/lease?clientKind={kind}&clientId={id}",
                    self.addr
                )
            },
            None => format!("ws://{}/api/daemon/lease?clientKind={kind}", self.addr),
        }
    }
}

fn percent_encode_query_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

/// Result of probing the daemon runtime directory for a live instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveEndpointProbe {
    /// `daemon.lock` is currently held and `endpoint.json` decoded cleanly.
    Live(DaemonEndpoint),
    /// `daemon.lock` is held, meaning a daemon is starting or shutting down, but `endpoint.json`
    /// is not currently published.
    StartingOrStopping,
    /// No daemon holds `daemon.lock` and no stale endpoint file existed.
    NotRunning,
    /// No daemon holds `daemon.lock`; a stale `endpoint.json` from a crashed daemon was removed.
    StaleCleaned,
    /// `daemon.lock` is held, but `endpoint.json` could not be parsed or has an incompatible
    /// schema version.
    InvalidEndpoint(String),
}

/// Scoped paths for a single AstrCode daemon runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonPaths {
    root: PathBuf,
}

impl DaemonPaths {
    /// Resolves paths for the current process's default runtime scope.
    pub fn for_current_process() -> Self {
        Self {
            root: crate::paths::daemon_runtime_dir(),
        }
    }

    /// Resolves paths scoped to an explicit AstrCode data directory (e.g. `~/.astrcode`).
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self {
            root: crate::paths::daemon_runtime_dir_for(data_dir),
        }
    }

    /// Uses an explicit runtime directory directly without hashing.
    pub fn from_runtime_dir(root: PathBuf) -> Self {
        Self { root }
    }

    /// Uses `override_dir` when supplied; otherwise resolves [`Self::for_current_process`].
    pub fn resolve(override_dir: Option<PathBuf>) -> Self {
        match override_dir {
            Some(dir) => Self::from_runtime_dir(dir),
            None => Self::for_current_process(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn bootstrap_lock_path(&self) -> PathBuf {
        self.root.join(BOOTSTRAP_LOCK_FILE)
    }

    pub fn daemon_lock_path(&self) -> PathBuf {
        self.root.join(DAEMON_LOCK_FILE)
    }

    pub fn endpoint_path(&self) -> PathBuf {
        self.root.join(ENDPOINT_FILE)
    }

    pub fn desktop_lock_path(&self) -> PathBuf {
        self.root.join(DESKTOP_LOCK_FILE)
    }

    pub fn desktop_instance_path(&self) -> PathBuf {
        self.root.join(DESKTOP_INSTANCE_FILE)
    }

    /// Ensures the runtime directory exists with owner-only (`0700`) permissions on Unix.
    pub fn ensure_dir(&self) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Err(error) = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700)) {
                tracing::warn!(
                    path = %self.root.display(),
                    "failed to restrict daemon runtime directory permissions to 0700: {error}"
                );
            }
        }
        Ok(())
    }

    /// Attempts to acquire the long-lived exclusive `daemon.lock` without blocking.
    ///
    /// Returns `Ok(None)` when another live daemon already holds the lock.
    pub fn try_acquire_daemon_lock(&self) -> io::Result<Option<DaemonLockGuard>> {
        self.ensure_dir()?;
        try_acquire_lock_file(&self.daemon_lock_path()).map(|opt| opt.map(DaemonLockGuard))
    }

    /// Attempts to acquire `bootstrap.lock` without blocking.
    pub fn try_acquire_bootstrap_lock(&self) -> io::Result<Option<BootstrapLockGuard>> {
        self.ensure_dir()?;
        try_acquire_lock_file(&self.bootstrap_lock_path()).map(|opt| opt.map(BootstrapLockGuard))
    }

    /// Acquires `bootstrap.lock`, polling non-blocking locks until `timeout` expires so callers
    /// can never hang uninterruptibly on a wedged peer.
    pub fn acquire_bootstrap_lock(&self, timeout: Duration) -> io::Result<BootstrapLockGuard> {
        self.ensure_dir()?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(guard) = self.try_acquire_bootstrap_lock()? {
                return Ok(guard);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for daemon bootstrap lock at {}",
                        self.bootstrap_lock_path().display()
                    ),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
        }
    }

    /// Returns `true` if another process currently holds `daemon.lock`.
    pub fn is_daemon_lock_held(&self) -> io::Result<bool> {
        let path = self.daemon_lock_path();
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(false)
            },
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Probes for a live daemon endpoint using `daemon.lock` as the authoritative liveness check.
    ///
    /// If `daemon.lock` is not held and a stale `endpoint.json` remains from a crashed process,
    /// the stale file is removed without ever attempting a network connection to its port.
    pub fn probe_live_endpoint(&self) -> io::Result<LiveEndpointProbe> {
        let endpoint_path = self.endpoint_path();
        if !self.is_daemon_lock_held()? {
            if !endpoint_path.exists() {
                return Ok(LiveEndpointProbe::NotRunning);
            }
            // Acquire `daemon.lock` before deleting a stale `endpoint.json` so a concurrently
            // starting daemon's freshly written endpoint can never be removed.
            if let Some(_daemon_lock) = self.try_acquire_daemon_lock()? {
                if !endpoint_path.exists() {
                    return Ok(LiveEndpointProbe::NotRunning);
                }
                return match fs::remove_file(&endpoint_path) {
                    Ok(()) => Ok(LiveEndpointProbe::StaleCleaned),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        Ok(LiveEndpointProbe::NotRunning)
                    },
                    Err(error) => Err(error),
                };
            }
        }

        let content = match fs::read_to_string(&endpoint_path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LiveEndpointProbe::StartingOrStopping);
            },
            Err(error) => return Err(error),
        };

        let endpoint: DaemonEndpoint = match serde_json::from_str(&content) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                return Ok(LiveEndpointProbe::InvalidEndpoint(format!(
                    "failed to parse {}: {error}",
                    endpoint_path.display()
                )));
            },
        };

        if endpoint.schema_version != DAEMON_SCHEMA_VERSION {
            return Ok(LiveEndpointProbe::InvalidEndpoint(format!(
                "unsupported daemon endpoint schemaVersion {} (expected {DAEMON_SCHEMA_VERSION})",
                endpoint.schema_version
            )));
        }
        if endpoint.port == 0 || endpoint.addr.trim().is_empty() || endpoint.instance_id.is_empty()
        {
            return Ok(LiveEndpointProbe::InvalidEndpoint(format!(
                "incomplete daemon endpoint in {}",
                endpoint_path.display()
            )));
        }

        Ok(LiveEndpointProbe::Live(endpoint))
    }

    /// Atomically writes `endpoint.json` with owner-only (`0600`) permissions on Unix.
    pub fn write_endpoint(&self, endpoint: &DaemonEndpoint) -> io::Result<()> {
        self.ensure_dir()?;
        let content = serde_json::to_vec(endpoint)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        crate::fs::write_file_atomic_bytes_with_mode(&self.endpoint_path(), &content, Some(0o600))
    }

    /// Removes `endpoint.json` only if it currently belongs to `instance_id`.
    pub fn remove_endpoint_if_matching(&self, instance_id: &str) -> io::Result<bool> {
        let path = self.endpoint_path();
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let Ok(endpoint) = serde_json::from_str::<DaemonEndpoint>(&content) else {
            return Ok(false);
        };
        if endpoint.instance_id != instance_id {
            return Ok(false);
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Exclusive OS file lock held by the active daemon until process shutdown.
pub struct DaemonLockGuard(File);

impl Drop for DaemonLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Exclusive OS file lock serializing daemon attach-or-spawn and drain transitions.
pub struct BootstrapLockGuard(File);

impl Drop for BootstrapLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Spawns a command detached in its own session/process group so it survives the caller's exit
/// and never inherits the caller's stdin/stdout/stderr pipe handles.
///
/// Returns the spawned OS process ID (`pid`).
pub fn spawn_detached_command(command: &mut std::process::Command) -> io::Result<u32> {
    #[cfg(unix)]
    {
        use std::{os::unix::process::CommandExt as _, process::Stdio};
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `libc::setsid` is POSIX async-signal-safe and only detaches the child into a
        // new session before `exec`.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(command.spawn()?.id())
    }
    #[cfg(windows)]
    {
        spawn_detached_windows(command)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::process::Stdio;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(command.spawn()?.id())
    }
}

#[cfg(windows)]
fn encode_wide_no_nul(value: &std::ffi::OsStr, label: &str) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;
    let units: Vec<u16> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} contains interior NUL"),
        ));
    }
    Ok(units)
}

#[cfg(windows)]
fn build_windows_command_line(command: &std::process::Command) -> io::Result<Vec<u16>> {
    fn append_arg(cmdline: &mut Vec<u16>, arg: &std::ffi::OsStr) -> io::Result<()> {
        let units = encode_wide_no_nul(arg, "command argument")?;
        let needs_quotes = units.is_empty()
            || units
                .iter()
                .any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
        if !needs_quotes {
            cmdline.extend_from_slice(&units);
            return Ok(());
        }

        cmdline.push(b'"' as u16);
        let mut backslashes = 0usize;
        for &c in &units {
            if c == b'\\' as u16 {
                backslashes += 1;
            } else if c == b'"' as u16 {
                for _ in 0..(backslashes * 2 + 1) {
                    cmdline.push(b'\\' as u16);
                }
                cmdline.push(b'"' as u16);
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    cmdline.push(b'\\' as u16);
                }
                cmdline.push(c);
                backslashes = 0;
            }
        }
        for _ in 0..(backslashes * 2) {
            cmdline.push(b'\\' as u16);
        }
        cmdline.push(b'"' as u16);
        Ok(())
    }

    let program_units = encode_wide_no_nul(command.get_program(), "command program")?;
    if program_units.contains(&(b'"' as u16)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command program contains quote character",
        ));
    }
    let mut cmdline = Vec::with_capacity(program_units.len() + 64);
    cmdline.push(b'"' as u16);
    cmdline.extend_from_slice(&program_units);
    cmdline.push(b'"' as u16);
    for arg in command.get_args() {
        cmdline.push(b' ' as u16);
        append_arg(&mut cmdline, arg)?;
    }
    cmdline.push(0);
    Ok(cmdline)
}

#[cfg(windows)]
fn spawn_detached_windows(command: &std::process::Command) -> io::Result<u32> {
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        os::windows::ffi::OsStrExt as _,
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
        },
    };

    let mut cmdline = build_windows_command_line(command)?;

    let env_block: Option<Vec<u16>> = if command.get_envs().next().is_none() {
        None
    } else {
        let mut merged: BTreeMap<Vec<u16>, (OsString, OsString)> = BTreeMap::new();
        let fold_key = |key: &OsStr| -> Vec<u16> {
            key.encode_wide()
                .map(|c| {
                    if (b'a' as u16..=b'z' as u16).contains(&c) {
                        c - 32
                    } else {
                        c
                    }
                })
                .collect()
        };
        for (k, v) in std::env::vars_os() {
            merged.insert(fold_key(&k), (k, v));
        }
        for (k, opt_v) in command.get_envs() {
            let folded = fold_key(k);
            match opt_v {
                Some(v) => {
                    merged.insert(folded, (k.to_os_string(), v.to_os_string()));
                },
                None => {
                    merged.remove(&folded);
                },
            }
        }
        let mut block = Vec::new();
        for (_, (k, v)) in merged {
            block.extend_from_slice(&encode_wide_no_nul(&k, "environment key")?);
            block.push(b'=' as u16);
            block.extend_from_slice(&encode_wide_no_nul(&v, "environment value")?);
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Some(block)
    };

    let cwd_wide = match command.get_current_dir() {
        Some(dir) => {
            let mut units = encode_wide_no_nul(dir.as_os_str(), "current directory")?;
            units.push(0);
            Some(units)
        },
        None => None,
    };

    // `std::process::Command::spawn` passes `bInheritHandles = TRUE` when `Stdio::null()` is set,
    // which leaks the caller's own stdout/stderr pipe handles into the detached daemon and blocks
    // capturing parents (`spawnSync`, shell pipelines) until the daemon exits. Calling
    // `CreateProcessW` directly with `bInheritHandles = 0` isolates the daemon from all parent
    // handles without mutating process-global handle flags.
    let mut creation_flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW;
    if env_block.is_some() {
        creation_flags |= CREATE_UNICODE_ENVIRONMENT;
    }

    let mut startup_info: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // SAFETY: `cmdline`, `env_block`, and `cwd_wide` remain valid NUL-terminated UTF-16 buffers
    // for the duration of the call; `bInheritHandles = 0` prevents inheriting parent handles.
    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            creation_flags,
            env_block
                .as_ref()
                .map_or(ptr::null(), |b| b.as_ptr().cast()),
            cwd_wide.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
            &startup_info,
            &mut proc_info,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `CreateProcessW` succeeded and returned owned thread/process handles.
    unsafe {
        CloseHandle(proc_info.hThread);
        CloseHandle(proc_info.hProcess);
    }
    Ok(proc_info.dwProcessId)
}

fn try_acquire_lock_file(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(feature = "daemon-client")]
mod lease_client {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use futures_util::{SinkExt, StreamExt};
    use serde::Deserialize;
    use tokio::sync::oneshot;
    use tokio_tungstenite::tungstenite::Message;

    use super::DaemonEndpoint;

    const LEASE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
    const LEASE_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LeaseGrantedFrame {
        kind: String,
        instance_id: String,
        lease_id: String,
    }

    /// Connection-bound WebSocket client lease held against a shared AstrCode daemon.
    ///
    /// Dropping the handle closes the underlying WebSocket cleanly so the daemon decrements its
    /// active lease count immediately.
    pub struct DaemonLeaseHandle {
        lease_id: String,
        alive: Arc<AtomicBool>,
        cancel_tx: Option<oneshot::Sender<()>>,
    }

    impl DaemonLeaseHandle {
        /// Opens `GET /api/daemon/lease`, verifies the `leaseGranted` handshake matches
        /// `endpoint.instance_id`, and spawns a background ping/pong keeper task.
        pub async fn connect(
            endpoint: &DaemonEndpoint,
            client_kind: &str,
            client_id: Option<&str>,
            on_disconnected: Option<Box<dyn FnOnce() + Send>>,
        ) -> Result<Self, String> {
            let url = endpoint.lease_ws_url(client_kind, client_id);
            let (mut ws, _) = tokio::time::timeout(
                LEASE_HANDSHAKE_TIMEOUT,
                tokio_tungstenite::connect_async(&url),
            )
            .await
            .map_err(|_| format!("timed out acquiring daemon lease at {url}"))?
            .map_err(|error| format!("failed to connect daemon lease at {url}: {error}"))?;

            let first = tokio::time::timeout(LEASE_HANDSHAKE_TIMEOUT, ws.next())
                .await
                .map_err(|_| "timed out waiting for daemon leaseGranted frame".to_owned())?
                .ok_or_else(|| "daemon lease WebSocket closed before leaseGranted".to_owned())?
                .map_err(|error| format!("daemon lease read error: {error}"))?;
            let text = first
                .into_text()
                .map_err(|error| format!("unexpected non-text daemon lease frame: {error}"))?;
            let granted: LeaseGrantedFrame = serde_json::from_str(&text)
                .map_err(|error| format!("invalid daemon leaseGranted payload: {error}"))?;
            if granted.kind != "leaseGranted" || granted.instance_id != endpoint.instance_id {
                return Err(format!(
                    "daemon lease mismatch: kind={} instance={} (expected {})",
                    granted.kind, granted.instance_id, endpoint.instance_id
                ));
            }

            let alive = Arc::new(AtomicBool::new(true));
            let task_alive = Arc::clone(&alive);
            let (cancel_tx, mut cancel_rx) = oneshot::channel();
            tokio::spawn(async move {
                let mut closed_by_peer = false;
                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            let _ = tokio::time::timeout(LEASE_CLOSE_TIMEOUT, ws.close(None)).await;
                            break;
                        },
                        incoming = ws.next() => match incoming {
                            Some(Ok(Message::Ping(data))) => {
                                if ws.send(Message::Pong(data)).await.is_err() {
                                    closed_by_peer = true;
                                    break;
                                }
                            },
                            Some(Ok(Message::Pong(_) | Message::Text(_) | Message::Binary(_))) => {},
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                closed_by_peer = true;
                                break;
                            },
                            _ => {},
                        }
                    }
                }
                task_alive.store(false, Ordering::SeqCst);
                if closed_by_peer && let Some(callback) = on_disconnected {
                    callback();
                }
            });

            Ok(Self {
                lease_id: granted.lease_id,
                alive,
                cancel_tx: Some(cancel_tx),
            })
        }

        pub fn lease_id(&self) -> &str {
            &self.lease_id
        }

        pub fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
    }

    impl Drop for DaemonLeaseHandle {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
            // Signal cancellation without aborting the keeper task so it runs the bounded
            // `ws.close(None)` handshake (LEASE_CLOSE_TIMEOUT) and exits cleanly on its own.
            if let Some(tx) = self.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
    }
}

#[cfg(feature = "daemon-client")]
pub use lease_client::DaemonLeaseHandle;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_endpoint(instance_id: &str, port: u16) -> DaemonEndpoint {
        DaemonEndpoint {
            schema_version: DAEMON_SCHEMA_VERSION,
            instance_id: instance_id.to_owned(),
            pid: std::process::id(),
            addr: format!("127.0.0.1:{port}"),
            port,
            protocol_version: DAEMON_PROTOCOL_VERSION,
            app_version: "0.4.1".to_owned(),
            mode: DaemonMode::ManagedByLeases,
            started_at: "2026-12-10T10:00:00Z".to_owned(),
        }
    }

    #[test]
    fn daemon_lock_governs_liveness_and_cleans_stale_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::from_runtime_dir(dir.path().to_path_buf());

        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::NotRunning
        );

        // Simulate a crashed daemon leaving endpoint.json without holding daemon.lock.
        let stale = sample_endpoint("inst-stale", 4111);
        paths.write_endpoint(&stale).unwrap();
        assert!(paths.endpoint_path().exists());
        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::StaleCleaned
        );
        assert!(!paths.endpoint_path().exists());

        // Acquire daemon.lock: before endpoint.json exists, probe reports StartingOrStopping.
        let lock = paths.try_acquire_daemon_lock().unwrap().unwrap();
        assert!(paths.try_acquire_daemon_lock().unwrap().is_none());
        assert!(paths.is_daemon_lock_held().unwrap());
        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::StartingOrStopping
        );

        let live = sample_endpoint("inst-live", 4222);
        paths.write_endpoint(&live).unwrap();
        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::Live(live.clone())
        );

        // Removing with mismatched instance_id leaves endpoint intact.
        assert!(!paths.remove_endpoint_if_matching("inst-other").unwrap());
        assert!(paths.endpoint_path().exists());

        // Removing with matching instance_id cleans it up.
        assert!(paths.remove_endpoint_if_matching("inst-live").unwrap());
        assert!(!paths.endpoint_path().exists());

        drop(lock);
        assert!(!paths.is_daemon_lock_held().unwrap());
    }

    #[test]
    fn bootstrap_lock_is_mutually_exclusive_and_times_out_when_held() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::from_runtime_dir(dir.path().to_path_buf());

        let guard = paths
            .acquire_bootstrap_lock(Duration::from_millis(200))
            .unwrap();
        let err = paths
            .acquire_bootstrap_lock(Duration::from_millis(60))
            .err()
            .expect("second bootstrap lock should time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        drop(guard);
        assert!(
            paths
                .acquire_bootstrap_lock(Duration::from_millis(200))
                .is_ok()
        );
    }

    #[test]
    fn probe_reports_invalid_schema_version_when_daemon_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::from_runtime_dir(dir.path().to_path_buf());
        let _lock = paths.try_acquire_daemon_lock().unwrap().unwrap();

        let mut bad = sample_endpoint("inst-bad", 4333);
        bad.schema_version = 999;
        paths.write_endpoint(&bad).unwrap();

        assert!(matches!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::InvalidEndpoint(_)
        ));
    }

    #[test]
    fn lease_ws_url_percent_encodes_query_values() {
        let endpoint = sample_endpoint("inst-1", 4222);

        assert_eq!(
            endpoint.lease_ws_url("cli-1_a.b~2", None),
            "ws://127.0.0.1:4222/api/daemon/lease?clientKind=cli-1_a.b~2"
        );
        assert_eq!(
            endpoint.lease_ws_url("cli", Some("")),
            "ws://127.0.0.1:4222/api/daemon/lease?clientKind=cli"
        );
        assert_eq!(
            endpoint.lease_ws_url("a&b=c", Some("id with space#frag%20/中文")),
            "ws://127.0.0.1:4222/api/daemon/lease?clientKind=a%26b%3Dc&clientId=id%20with%20space%\
             23frag%2520%2F%E4%B8%AD%E6%96%87"
        );
    }

    #[test]
    fn probe_stale_cleanup_releases_daemon_lock_and_preserves_live_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::from_runtime_dir(dir.path().to_path_buf());

        let stale = sample_endpoint("inst-stale", 4111);
        paths.write_endpoint(&stale).unwrap();
        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::StaleCleaned
        );
        assert!(!paths.endpoint_path().exists());
        assert!(!paths.is_daemon_lock_held().unwrap());

        // While a daemon holds the lock, probing never deletes its endpoint file.
        let _lock = paths.try_acquire_daemon_lock().unwrap().unwrap();
        let live = sample_endpoint("inst-live", 4222);
        paths.write_endpoint(&live).unwrap();
        assert_eq!(
            paths.probe_live_endpoint().unwrap(),
            LiveEndpointProbe::Live(live)
        );
        assert!(paths.endpoint_path().exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_command_line_quotes_spaces_quotes_and_trailing_backslashes() {
        let mut cmd = std::process::Command::new(r"C:\Program Files\AstrCode\astrcode.exe");
        cmd.args([
            "server",
            "--runtime-dir",
            r"C:\Users\Alice Smith\AppData\Local\astrcode\run\",
            r#"a"b"#,
            "",
        ]);
        let wide = build_windows_command_line(&cmd).unwrap();
        assert_eq!(*wide.last().unwrap(), 0);
        let decoded = String::from_utf16(&wide[..wide.len() - 1]).unwrap();
        assert_eq!(
            decoded,
            r#""C:\Program Files\AstrCode\astrcode.exe" server --runtime-dir "C:\Users\Alice Smith\AppData\Local\astrcode\run\\" "a\"b" """#
        );
    }
}
