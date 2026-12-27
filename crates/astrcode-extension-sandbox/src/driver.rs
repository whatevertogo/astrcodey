//! Fixed-backend container sandbox drivers (`docker` CLI + `shipyard` HTTP API) and per-session
//! [`ContainerPool`] lifecycle management.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::watch,
};
use url::Url;

use crate::config::{DockerConfig, SandboxBackendKind, SandboxExtensionConfig, ShipyardConfig};

const MAX_EXEC_STREAM_BYTES: usize = 256 * 1024;
const MAX_CONTAINER_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on raw HTTP bytes buffered for JSON-wrapped Shipyard file responses
/// (permits worst-case JSON string escaping + envelope overhead while bounding host memory).
const MAX_SHIPYARD_JSON_FILE_RESPONSE_BYTES: usize = MAX_CONTAINER_FILE_BYTES * 6 + 4096;
const MAX_SHIPYARD_ERROR_BODY_BYTES: usize = 64 * 1024;
const HEALTH_TIMEOUT_SECS: u64 = 5;

enum BoundedResponseBody {
    Text(String),
    Exceeded,
}

async fn read_bounded_response_text(
    resp: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<BoundedResponseBody, ContainerError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Ok(BoundedResponseBody::Exceeded);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| ContainerError::Http(error.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Ok(BoundedResponseBody::Exceeded);
        }
        buf.extend_from_slice(&chunk);
    }
    let text = match String::from_utf8(buf) {
        Ok(valid) => valid,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    };
    Ok(BoundedResponseBody::Text(text))
}

/// Errors surfaced by container drivers and [`ContainerPool`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum ContainerError {
    #[error(
        "container sandbox backend is set to `none`; configure `[extensions.astrcode-sandbox]` \
         with `backend = \"docker\"` or `backend = \"shipyard\"` to use container tools"
    )]
    BackendNotConfigured,
    #[error("invalid container sandbox input: {0}")]
    InvalidInput(String),
    #[error("container operation timed out after {0}s")]
    Timeout(u64),
    #[error("container command failed: {0}")]
    CommandFailed(String),
    #[error("shipyard HTTP request failed: {0}")]
    Http(String),
}

/// Active container metadata bound to a session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerHandle {
    pub id: String,
    pub backend: SandboxBackendKind,
    pub workdir: String,
    pub created_at_ms: u64,
}

/// Command execution request inside a session container.
#[derive(Debug, Clone)]
pub(crate) struct ContainerExecRequest {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_secs: Option<u64>,
    pub stdin: Option<String>,
}

/// Command execution output from a session container.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Directory listing entry inside a session container.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Health report for the configured container backend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriverHealth {
    pub backend: SandboxBackendKind,
    pub available: bool,
    pub detail: String,
}

/// Read-only summary of one active pooled container.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveContainerSummary {
    pub session_id: String,
    pub container_id: String,
    pub backend: SandboxBackendKind,
    pub workdir: String,
    pub idle_secs: u64,
    pub ttl_secs: u64,
}

/// Snapshot of the pool state for `/sandbox` and Workbench `/status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerPoolSnapshot {
    pub backend: SandboxBackendKind,
    pub active_count: usize,
    pub containers: Vec<ActiveContainerSummary>,
}

/// Fixed internal driver dispatch (no external pluggable backend trait).
enum ContainerDriver {
    Docker(DockerDriver),
    Shipyard(ShipyardDriver),
}

impl ContainerDriver {
    fn from_config(config: &SandboxExtensionConfig) -> Result<Self, ContainerError> {
        match config.backend {
            SandboxBackendKind::None => Err(ContainerError::BackendNotConfigured),
            SandboxBackendKind::Docker => {
                Ok(Self::Docker(DockerDriver::new(config.docker.clone())))
            },
            SandboxBackendKind::Shipyard => Ok(Self::Shipyard(ShipyardDriver::new(
                config.shipyard.clone(),
            )?)),
        }
    }

    async fn create_container(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
    ) -> Result<ContainerHandle, ContainerError> {
        match self {
            Self::Docker(driver) => driver.create_container(session_id, host_workspace).await,
            Self::Shipyard(driver) => driver.create_container(session_id).await,
        }
    }

    async fn exec(
        &self,
        handle: &ContainerHandle,
        request: &ContainerExecRequest,
    ) -> Result<ContainerExecOutput, ContainerError> {
        match self {
            Self::Docker(driver) => driver.exec(handle, request).await,
            Self::Shipyard(driver) => driver.exec(handle, request).await,
        }
    }

    async fn read_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<String, ContainerError> {
        match self {
            Self::Docker(driver) => driver.read_file(handle, path).await,
            Self::Shipyard(driver) => driver.read_file(handle, path).await,
        }
    }

    async fn write_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
        content: &str,
    ) -> Result<usize, ContainerError> {
        match self {
            Self::Docker(driver) => driver.write_file(handle, path, content).await,
            Self::Shipyard(driver) => driver.write_file(handle, path, content).await,
        }
    }

    async fn list_files(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<Vec<ContainerFileEntry>, ContainerError> {
        match self {
            Self::Docker(driver) => driver.list_files(handle, path).await,
            Self::Shipyard(driver) => driver.list_files(handle, path).await,
        }
    }

    async fn health(&self) -> DriverHealth {
        match self {
            Self::Docker(driver) => driver.health().await,
            Self::Shipyard(driver) => driver.health().await,
        }
    }
}

struct PoolEntry {
    handle: ContainerHandle,
    last_used: Instant,
    ttl: Duration,
}

enum PoolSlot {
    Ready(PoolEntry),
    /// Single-flight reservation while backend I/O runs without holding any mutex across `.await`.
    Creating {
        done_tx: Arc<watch::Sender<bool>>,
        generation: u64,
    },
}

struct CreatingGuard<'a> {
    entries: &'a Mutex<HashMap<String, PoolSlot>>,
    session_id: String,
    generation: u64,
    done_tx: Arc<watch::Sender<bool>>,
    armed: bool,
}

impl CreatingGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut entries = self.entries.lock();
        if matches!(
            entries.get(&self.session_id),
            Some(PoolSlot::Creating { generation, .. }) if *generation == self.generation
        ) {
            entries.remove(&self.session_id);
        }
        drop(entries);
        let _ = self.done_tx.send(true);
    }
}

/// Session-keyed container pool with lazy creation, single-flight coalescing, TTL eviction, and
/// explicit destruction.
pub(crate) struct ContainerPool {
    config: Arc<RwLock<SandboxExtensionConfig>>,
    entries: Mutex<HashMap<String, PoolSlot>>,
    next_generation: AtomicU64,
}

impl ContainerPool {
    pub(crate) fn new(config: Arc<RwLock<SandboxExtensionConfig>>) -> Self {
        Self {
            config,
            entries: Mutex::new(HashMap::new()),
            next_generation: AtomicU64::new(1),
        }
    }

    fn current_config(&self) -> SandboxExtensionConfig {
        self.config.read().clone()
    }

    pub(crate) async fn ensure_session(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
    ) -> Result<ContainerHandle, ContainerError> {
        let session_id = normalize_session_id(session_id)?;
        loop {
            let cfg = self.current_config();
            let driver = ContainerDriver::from_config(&cfg)?;

            enum SlotAction {
                Reuse(ContainerHandle),
                Wait(watch::Receiver<bool>),
                Create {
                    stale: Option<ContainerHandle>,
                    generation: u64,
                    done_tx: Arc<watch::Sender<bool>>,
                },
            }

            let action = {
                let mut entries = self.entries.lock();
                match entries.get_mut(&session_id) {
                    Some(PoolSlot::Ready(entry))
                        if entry.handle.backend == cfg.backend
                            && entry.last_used.elapsed() < entry.ttl =>
                    {
                        entry.last_used = Instant::now();
                        SlotAction::Reuse(entry.handle.clone())
                    },
                    Some(PoolSlot::Creating { done_tx, .. }) => {
                        SlotAction::Wait(done_tx.subscribe())
                    },
                    _ => {
                        let stale = match entries.remove(&session_id) {
                            Some(PoolSlot::Ready(old)) => Some(old.handle),
                            _ => None,
                        };
                        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                        let (done_tx, _rx) = watch::channel(false);
                        let done_tx = Arc::new(done_tx);
                        entries.insert(
                            session_id.clone(),
                            PoolSlot::Creating {
                                done_tx: Arc::clone(&done_tx),
                                generation,
                            },
                        );
                        SlotAction::Create {
                            stale,
                            generation,
                            done_tx,
                        }
                    },
                }
            };

            match action {
                SlotAction::Reuse(handle) => return Ok(handle),
                SlotAction::Wait(mut rx) => {
                    let _ = rx.wait_for(|done| *done).await;
                    continue;
                },
                SlotAction::Create {
                    stale,
                    generation,
                    done_tx,
                } => {
                    let mut guard = CreatingGuard {
                        entries: &self.entries,
                        session_id: session_id.clone(),
                        generation,
                        done_tx: Arc::clone(&done_tx),
                        armed: true,
                    };

                    if let Some(stale_handle) = stale {
                        self.destroy_handle_best_effort(&cfg, &stale_handle).await;
                    }

                    let handle = driver.create_container(&session_id, host_workspace).await?;
                    let ttl = Duration::from_secs(cfg.ttl_secs());
                    let committed = {
                        let mut entries = self.entries.lock();
                        if matches!(
                            entries.get(&session_id),
                            Some(PoolSlot::Creating { generation: g, .. }) if *g == generation
                        ) {
                            entries.insert(
                                session_id.clone(),
                                PoolSlot::Ready(PoolEntry {
                                    handle: handle.clone(),
                                    last_used: Instant::now(),
                                    ttl,
                                }),
                            );
                            true
                        } else {
                            false
                        }
                    };
                    guard.disarm();
                    let _ = done_tx.send(true);
                    if committed {
                        return Ok(handle);
                    }
                    // Session was destroyed while creation was in flight; clean up the orphaned
                    // container outside any lock.
                    self.destroy_handle_best_effort(&cfg, &handle).await;
                    return Err(ContainerError::CommandFailed(
                        "sandbox session was destroyed while container was starting".into(),
                    ));
                },
            }
        }
    }

    pub(crate) async fn exec(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
        request: ContainerExecRequest,
    ) -> Result<(ContainerHandle, ContainerExecOutput), ContainerError> {
        if request.command.trim().is_empty() {
            return Err(ContainerError::InvalidInput(
                "command must not be empty".into(),
            ));
        }
        let handle = self.ensure_session(session_id, host_workspace).await?;
        let cfg = self.current_config();
        let driver = ContainerDriver::from_config(&cfg)?;
        let resolved_cwd = match request.cwd.as_deref() {
            Some(cwd) => Some(validate_container_path(cwd, &handle.workdir)?),
            None => None,
        };
        let timeout_secs = request
            .timeout_secs
            .unwrap_or_else(|| cfg.default_timeout_secs())
            .clamp(1, 600);
        let normalized_req = ContainerExecRequest {
            command: request.command,
            cwd: resolved_cwd,
            timeout_secs: Some(timeout_secs),
            stdin: request.stdin,
        };
        let output = driver.exec(&handle, &normalized_req).await?;
        self.touch_session(session_id);
        Ok((handle, output))
    }

    pub(crate) async fn read_file(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
        path: &str,
    ) -> Result<(ContainerHandle, String, String), ContainerError> {
        let handle = self.ensure_session(session_id, host_workspace).await?;
        let resolved_path = validate_container_path(path, &handle.workdir)?;
        let cfg = self.current_config();
        let driver = ContainerDriver::from_config(&cfg)?;
        let content = driver.read_file(&handle, &resolved_path).await?;
        self.touch_session(session_id);
        Ok((handle, resolved_path, content))
    }

    pub(crate) async fn write_file(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
        path: &str,
        content: &str,
    ) -> Result<(ContainerHandle, String, usize), ContainerError> {
        if content.len() > MAX_CONTAINER_FILE_BYTES {
            return Err(ContainerError::InvalidInput(format!(
                "file content exceeds maximum allowed size of {MAX_CONTAINER_FILE_BYTES} bytes"
            )));
        }
        let handle = self.ensure_session(session_id, host_workspace).await?;
        let resolved_path = validate_container_path(path, &handle.workdir)?;
        let cfg = self.current_config();
        let driver = ContainerDriver::from_config(&cfg)?;
        let bytes_written = driver.write_file(&handle, &resolved_path, content).await?;
        self.touch_session(session_id);
        Ok((handle, resolved_path, bytes_written))
    }

    pub(crate) async fn list_files(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
        path: &str,
    ) -> Result<(ContainerHandle, String, Vec<ContainerFileEntry>), ContainerError> {
        let handle = self.ensure_session(session_id, host_workspace).await?;
        let resolved_path = validate_container_path(path, &handle.workdir)?;
        let cfg = self.current_config();
        let driver = ContainerDriver::from_config(&cfg)?;
        let entries = driver.list_files(&handle, &resolved_path).await?;
        self.touch_session(session_id);
        Ok((handle, resolved_path, entries))
    }

    pub(crate) async fn destroy_session(&self, session_id: &str) -> Result<bool, ContainerError> {
        let session_id = normalize_session_id(session_id)?;
        let removed = self.entries.lock().remove(&session_id);
        match removed {
            Some(PoolSlot::Ready(entry)) => {
                let cfg = self.current_config();
                self.destroy_handle(&cfg, &entry.handle).await?;
                Ok(true)
            },
            Some(PoolSlot::Creating { done_tx, .. }) => {
                // Wake any concurrent waiters; the in-flight creator will observe its removed
                // slot and destroy the orphaned container as soon as creation completes.
                let _ = done_tx.send(true);
                Ok(true)
            },
            None => Ok(false),
        }
    }

    pub(crate) async fn evict_expired(&self) -> usize {
        let expired: Vec<ContainerHandle> = {
            let mut entries = self.entries.lock();
            let expired_keys: Vec<String> = entries
                .iter()
                .filter_map(|(key, slot)| match slot {
                    PoolSlot::Ready(entry) if entry.last_used.elapsed() >= entry.ttl => {
                        Some(key.clone())
                    },
                    _ => None,
                })
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| match entries.remove(&key) {
                    Some(PoolSlot::Ready(entry)) => Some(entry.handle),
                    _ => None,
                })
                .collect()
        };
        let count = expired.len();
        if count == 0 {
            return 0;
        }
        let cfg = self.current_config();
        for handle in expired {
            self.destroy_handle_best_effort(&cfg, &handle).await;
        }
        tracing::info!(evicted = count, "evicted expired idle sandbox containers");
        count
    }

    /// Background TTL sweep loop supervised by `ExtensionTasks` and stopped via `stop_rx` or host
    /// shutdown cancellation.
    pub(crate) async fn run_ttl_sweeper(
        self: Arc<Self>,
        interval: Duration,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick; `start()` already runs an initial sweep.
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        tracing::debug!("sandbox TTL sweeper stopped");
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let evicted = self.evict_expired().await;
                    if evicted > 0 {
                        tracing::debug!(evicted, "periodic sandbox TTL sweep completed");
                    }
                }
            }
        }
    }

    pub(crate) async fn destroy_all(&self) {
        let mut handles = Vec::new();
        let mut pending_notifies = Vec::new();
        {
            let mut entries = self.entries.lock();
            for (_, slot) in entries.drain() {
                match slot {
                    PoolSlot::Ready(entry) => handles.push(entry.handle),
                    PoolSlot::Creating { done_tx, .. } => pending_notifies.push(done_tx),
                }
            }
        }
        for tx in pending_notifies {
            let _ = tx.send(true);
        }
        if handles.is_empty() {
            return;
        }
        let cfg = self.current_config();
        for handle in handles {
            self.destroy_handle_best_effort(&cfg, &handle).await;
        }
    }

    pub(crate) async fn health(&self) -> DriverHealth {
        let cfg = self.current_config();
        match ContainerDriver::from_config(&cfg) {
            Ok(driver) => driver.health().await,
            Err(ContainerError::BackendNotConfigured) => DriverHealth {
                backend: SandboxBackendKind::None,
                available: false,
                detail: "container backend disabled (`backend = \"none\"`)".to_owned(),
            },
            Err(error) => DriverHealth {
                backend: cfg.backend,
                available: false,
                detail: error.to_string(),
            },
        }
    }

    pub(crate) fn snapshot(&self) -> ContainerPoolSnapshot {
        let cfg = self.current_config();
        let entries = self.entries.lock();
        let mut containers: Vec<ActiveContainerSummary> = entries
            .iter()
            .filter_map(|(session_id, slot)| match slot {
                PoolSlot::Ready(entry) => Some(ActiveContainerSummary {
                    session_id: session_id.clone(),
                    container_id: entry.handle.id.clone(),
                    backend: entry.handle.backend,
                    workdir: entry.handle.workdir.clone(),
                    idle_secs: entry.last_used.elapsed().as_secs(),
                    ttl_secs: entry.ttl.as_secs(),
                }),
                PoolSlot::Creating { .. } => None,
            })
            .collect();
        containers.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        ContainerPoolSnapshot {
            backend: cfg.backend,
            active_count: containers.len(),
            containers,
        }
    }

    fn touch_session(&self, session_id: &str) {
        if let Some(PoolSlot::Ready(entry)) = self.entries.lock().get_mut(session_id) {
            entry.last_used = Instant::now();
        }
    }

    async fn destroy_handle(
        &self,
        cfg: &SandboxExtensionConfig,
        handle: &ContainerHandle,
    ) -> Result<(), ContainerError> {
        match handle.backend {
            SandboxBackendKind::None => Ok(()),
            SandboxBackendKind::Docker => {
                DockerDriver::new(cfg.docker.clone()).destroy(handle).await
            },
            SandboxBackendKind::Shipyard => {
                ShipyardDriver::new(cfg.shipyard.clone())?
                    .destroy(handle)
                    .await
            },
        }
    }

    async fn destroy_handle_best_effort(
        &self,
        cfg: &SandboxExtensionConfig,
        handle: &ContainerHandle,
    ) {
        if let Err(error) = self.destroy_handle(cfg, handle).await {
            tracing::warn!(
                container_id = %handle.id,
                backend = handle.backend.as_str(),
                %error,
                "failed to destroy container during cleanup"
            );
        }
    }
}

// ─── Docker CLI Driver ───────────────────────────────────────────────────

pub(crate) struct DockerDriver {
    config: DockerConfig,
}

impl DockerDriver {
    pub(crate) fn new(config: DockerConfig) -> Self {
        Self { config }
    }

    pub(crate) fn build_create_args(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
    ) -> Vec<String> {
        let mut args = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--init".to_owned(),
            "--cap-drop=ALL".to_owned(),
            "--security-opt=no-new-privileges".to_owned(),
            "--pids-limit".to_owned(),
            self.config.pids_limit.to_string(),
            "--memory".to_owned(),
            format!("{}m", self.config.memory_mb),
            "--cpus".to_owned(),
            format!("{:.2}", self.config.cpu_count),
            "-w".to_owned(),
            self.config.container_workdir.clone(),
            "--label".to_owned(),
            "astrcode.managed=true".to_owned(),
            "--label".to_owned(),
            format!("astrcode.session={}", sanitize_label(session_id)),
        ];
        if self.config.network_disabled {
            args.push("--network=none".to_owned());
        }
        if self.config.mount_workspace
            && let Some(ws) = host_workspace
        {
            args.push("-v".to_owned());
            args.push(format!(
                "{}:{}",
                ws.display(),
                self.config.container_workdir
            ));
        }
        args.push(self.config.image.clone());
        args.push("sh".to_owned());
        args.push("-c".to_owned());
        args.push("trap 'exit 0' TERM INT; while :; do sleep 3600; done".to_owned());
        args
    }

    async fn create_container(
        &self,
        session_id: &str,
        host_workspace: Option<&Path>,
    ) -> Result<ContainerHandle, ContainerError> {
        let args = self.build_create_args(session_id, host_workspace);
        let out = run_cli_command(
            &self.config.binary,
            &args,
            None,
            Duration::from_secs(self.config.timeout_secs.max(30)),
        )
        .await?;
        if out.timed_out {
            return Err(ContainerError::Timeout(self.config.timeout_secs.max(30)));
        }
        if out.exit_code != 0 {
            return Err(ContainerError::CommandFailed(format!(
                "docker run failed (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        let id = out
            .stdout
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .ok_or_else(|| {
                ContainerError::CommandFailed("docker run returned an empty container id".into())
            })?
            .to_owned();
        Ok(ContainerHandle {
            id,
            backend: SandboxBackendKind::Docker,
            workdir: self.config.container_workdir.clone(),
            created_at_ms: unix_now_ms(),
        })
    }

    async fn exec(
        &self,
        handle: &ContainerHandle,
        request: &ContainerExecRequest,
    ) -> Result<ContainerExecOutput, ContainerError> {
        let workdir = request.cwd.as_deref().unwrap_or(&handle.workdir);
        let args = vec![
            "exec".to_owned(),
            "-i".to_owned(),
            "-w".to_owned(),
            workdir.to_owned(),
            handle.id.clone(),
            "sh".to_owned(),
            "-c".to_owned(),
            request.command.clone(),
        ];
        let timeout_secs = request.timeout_secs.unwrap_or(self.config.timeout_secs);
        run_cli_command(
            &self.config.binary,
            &args,
            request.stdin.as_deref().map(str::as_bytes),
            Duration::from_secs(timeout_secs),
        )
        .await
    }

    async fn read_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<String, ContainerError> {
        let args = vec![
            "exec".to_owned(),
            "-i".to_owned(),
            handle.id.clone(),
            "sh".to_owned(),
            "-c".to_owned(),
            "cat -- \"$1\"".to_owned(),
            "--".to_owned(),
            path.to_owned(),
        ];
        let out = run_cli_command_raw(
            &self.config.binary,
            &args,
            None,
            Duration::from_secs(self.config.timeout_secs),
            MAX_CONTAINER_FILE_BYTES,
        )
        .await?;
        if out.timed_out {
            return Err(ContainerError::Timeout(self.config.timeout_secs));
        }
        if out.exit_code != 0 {
            return Err(ContainerError::CommandFailed(format!(
                "failed to read `{path}` inside container (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        if out.truncated {
            return Err(ContainerError::InvalidInput(format!(
                "file `{path}` inside container exceeds maximum readable size of \
                 {MAX_CONTAINER_FILE_BYTES} bytes"
            )));
        }
        Ok(out.stdout)
    }

    async fn write_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
        content: &str,
    ) -> Result<usize, ContainerError> {
        let args = vec![
            "exec".to_owned(),
            "-i".to_owned(),
            handle.id.clone(),
            "sh".to_owned(),
            "-c".to_owned(),
            "mkdir -p -- \"$(dirname -- \"$1\")\" && cat > \"$1\"".to_owned(),
            "--".to_owned(),
            path.to_owned(),
        ];
        let out = run_cli_command(
            &self.config.binary,
            &args,
            Some(content.as_bytes()),
            Duration::from_secs(self.config.timeout_secs),
        )
        .await?;
        if out.timed_out {
            return Err(ContainerError::Timeout(self.config.timeout_secs));
        }
        if out.exit_code != 0 {
            return Err(ContainerError::CommandFailed(format!(
                "failed to write `{path}` inside container (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        Ok(content.len())
    }

    async fn list_files(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<Vec<ContainerFileEntry>, ContainerError> {
        let args = vec![
            "exec".to_owned(),
            "-i".to_owned(),
            handle.id.clone(),
            "sh".to_owned(),
            "-c".to_owned(),
            "ls -1Ap -- \"$1\"".to_owned(),
            "--".to_owned(),
            path.to_owned(),
        ];
        let out = run_cli_command(
            &self.config.binary,
            &args,
            None,
            Duration::from_secs(self.config.timeout_secs),
        )
        .await?;
        if out.timed_out {
            return Err(ContainerError::Timeout(self.config.timeout_secs));
        }
        if out.exit_code != 0 {
            return Err(ContainerError::CommandFailed(format!(
                "failed to list `{path}` inside container (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        Ok(parse_ls_output(path, &out.stdout))
    }

    async fn destroy(&self, handle: &ContainerHandle) -> Result<(), ContainerError> {
        let args = vec!["rm".to_owned(), "-f".to_owned(), handle.id.clone()];
        let out =
            run_cli_command(&self.config.binary, &args, None, Duration::from_secs(15)).await?;
        if out.timed_out {
            return Err(ContainerError::Timeout(15));
        }
        if out.exit_code != 0
            && !out
                .stderr
                .to_ascii_lowercase()
                .contains("no such container")
        {
            return Err(ContainerError::CommandFailed(format!(
                "docker rm -f failed (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    async fn health(&self) -> DriverHealth {
        let args = vec![
            "info".to_owned(),
            "--format".to_owned(),
            "{{.ServerVersion}}".to_owned(),
        ];
        match run_cli_command(
            &self.config.binary,
            &args,
            None,
            Duration::from_secs(HEALTH_TIMEOUT_SECS),
        )
        .await
        {
            Ok(out) if !out.timed_out && out.exit_code == 0 => DriverHealth {
                backend: SandboxBackendKind::Docker,
                available: true,
                detail: format!(
                    "{} daemon reachable (version {})",
                    self.config.binary,
                    out.stdout.trim()
                ),
            },
            Ok(out) => DriverHealth {
                backend: SandboxBackendKind::Docker,
                available: false,
                detail: format!(
                    "{} daemon unavailable (exit {}): {}",
                    self.config.binary,
                    out.exit_code,
                    out.stderr.trim()
                ),
            },
            Err(error) => DriverHealth {
                backend: SandboxBackendKind::Docker,
                available: false,
                detail: error.to_string(),
            },
        }
    }
}

// ─── Shipyard HTTP API Driver ────────────────────────────────────────────

const MAX_SHIPYARD_JSON_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn shared_shipyard_http_client() -> Result<reqwest::Client, ContainerError> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .build()
                .map_err(|e| e.to_string())
        })
        .clone()
        .map_err(ContainerError::Http)
}

fn validate_bay_id(id: &str) -> Result<&str, ContainerError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('?')
        || trimmed.contains('#')
    {
        return Err(ContainerError::InvalidInput(format!(
            "invalid Shipyard bay id `{id}`"
        )));
    }
    Ok(trimmed)
}

async fn read_bounded_json(
    resp: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<Value, ContainerError> {
    match read_bounded_response_text(resp, max_bytes).await? {
        BoundedResponseBody::Text(text) => {
            serde_json::from_str(&text).map_err(|error| ContainerError::Http(error.to_string()))
        },
        BoundedResponseBody::Exceeded => Err(ContainerError::Http(format!(
            "Shipyard response exceeded maximum size of {max_bytes} bytes"
        ))),
    }
}

pub(crate) struct ShipyardDriver {
    client: reqwest::Client,
    base_url: String,
    token: Option<String>,
    bay_profile: String,
    ttl_secs: u64,
    timeout_secs: u64,
}

impl ShipyardDriver {
    pub(crate) fn new(config: ShipyardConfig) -> Result<Self, ContainerError> {
        let base_url = config
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ContainerError::InvalidInput("shipyard.baseUrl is not configured".into())
            })?
            .trim_end_matches('/')
            .to_owned();
        let client = shared_shipyard_http_client()?;
        Ok(Self {
            client,
            base_url,
            token: config.resolved_token(),
            bay_profile: config.bay_profile,
            ttl_secs: config.ttl_secs,
            timeout_secs: config.timeout_secs,
        })
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let builder = builder.timeout(Duration::from_secs(self.timeout_secs.max(15)));
        match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    async fn create_container(&self, session_id: &str) -> Result<ContainerHandle, ContainerError> {
        let url = format!("{}/v1/bays", self.base_url);
        let mut resp = self
            .apply_auth(self.client.post(&url))
            .json(&json!({
                "session_id": session_id,
                "profile": self.bay_profile,
                "ttl_secs": self.ttl_secs,
            }))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        let body = read_bounded_json(&mut resp, MAX_SHIPYARD_JSON_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(ContainerError::Http(format!(
                "POST /v1/bays failed ({status}): {body}"
            )));
        }
        let id = body
            .get("id")
            .or_else(|| body.get("bay_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ContainerError::Http("Shipyard /v1/bays response missing `id` field".into())
            })
            .and_then(validate_bay_id)?
            .to_owned();
        let workdir = body
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with('/'))
            .unwrap_or("/workspace")
            .to_owned();
        Ok(ContainerHandle {
            id,
            backend: SandboxBackendKind::Shipyard,
            workdir,
            created_at_ms: unix_now_ms(),
        })
    }

    async fn exec(
        &self,
        handle: &ContainerHandle,
        request: &ContainerExecRequest,
    ) -> Result<ContainerExecOutput, ContainerError> {
        // `handle.id` is validated by `validate_bay_id` at the HTTP response boundary in
        // `create_container`.
        let url = format!("{}/v1/bays/{}/exec", self.base_url, handle.id);
        let timeout_secs = request.timeout_secs.unwrap_or(self.timeout_secs);
        let mut resp = self
            .apply_auth(self.client.post(&url))
            .timeout(Duration::from_secs(timeout_secs.saturating_add(5)))
            .json(&json!({
                "command": request.command,
                "cwd": request.cwd.as_deref().unwrap_or(&handle.workdir),
                "timeout_secs": timeout_secs,
                "stdin": request.stdin,
            }))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        let body = read_bounded_json(&mut resp, MAX_SHIPYARD_JSON_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(ContainerError::Http(format!(
                "POST /v1/bays/{}/exec failed ({status}): {body}",
                handle.id
            )));
        }
        let exit_code = body
            .get("exit_code")
            .or_else(|| body.get("exitCode"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(-1);
        let (stdout, out_trunc) = truncate_utf8(
            body.get("stdout")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            MAX_EXEC_STREAM_BYTES,
        );
        let (stderr, err_trunc) = truncate_utf8(
            body.get("stderr")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            MAX_EXEC_STREAM_BYTES,
        );
        let timed_out = body
            .get("timed_out")
            .or_else(|| body.get("timedOut"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(ContainerExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out,
            truncated: out_trunc || err_trunc,
        })
    }

    async fn read_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<String, ContainerError> {
        let mut url = Url::parse(&format!("{}/v1/bays/{}/files", self.base_url, handle.id))
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        url.query_pairs_mut().append_pair("path", path);
        let mut resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let raw_text =
                match read_bounded_response_text(&mut resp, MAX_SHIPYARD_ERROR_BODY_BYTES).await? {
                    BoundedResponseBody::Text(text) => text,
                    BoundedResponseBody::Exceeded => {
                        format!("<error body exceeded {MAX_SHIPYARD_ERROR_BODY_BYTES} bytes>")
                    },
                };
            return Err(ContainerError::Http(format!(
                "GET /v1/bays/{}/files failed ({status}): {raw_text}",
                handle.id
            )));
        }
        let may_be_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_none_or(|ct| ct.to_ascii_lowercase().contains("json"));
        let max_wire_bytes = if may_be_json {
            MAX_SHIPYARD_JSON_FILE_RESPONSE_BYTES
        } else {
            MAX_CONTAINER_FILE_BYTES
        };
        let raw_text = match read_bounded_response_text(&mut resp, max_wire_bytes).await? {
            BoundedResponseBody::Text(text) => text,
            BoundedResponseBody::Exceeded => {
                return Err(ContainerError::InvalidInput(format!(
                    "file `{path}` inside container exceeds maximum readable size of \
                     {MAX_CONTAINER_FILE_BYTES} bytes"
                )));
            },
        };
        let content = if let Ok(json_body) = serde_json::from_str::<Value>(&raw_text)
            && let Some(content) = json_body.get("content").and_then(Value::as_str)
        {
            content.to_owned()
        } else {
            raw_text
        };
        if content.len() > MAX_CONTAINER_FILE_BYTES {
            return Err(ContainerError::InvalidInput(format!(
                "file `{path}` inside container exceeds maximum readable size of \
                 {MAX_CONTAINER_FILE_BYTES} bytes"
            )));
        }
        Ok(content)
    }

    async fn write_file(
        &self,
        handle: &ContainerHandle,
        path: &str,
        content: &str,
    ) -> Result<usize, ContainerError> {
        let url = format!("{}/v1/bays/{}/files", self.base_url, handle.id);
        let resp = self
            .apply_auth(self.client.put(&url))
            .json(&json!({
                "path": path,
                "content": content,
            }))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(ContainerError::Http(format!(
                "PUT /v1/bays/{}/files failed ({status}): {text}",
                handle.id
            )));
        }
        Ok(content.len())
    }

    async fn list_files(
        &self,
        handle: &ContainerHandle,
        path: &str,
    ) -> Result<Vec<ContainerFileEntry>, ContainerError> {
        let mut url = Url::parse(&format!(
            "{}/v1/bays/{}/files/list",
            self.base_url, handle.id
        ))
        .map_err(|error| ContainerError::Http(error.to_string()))?;
        url.query_pairs_mut().append_pair("path", path);
        let mut resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        let body = read_bounded_json(&mut resp, MAX_SHIPYARD_JSON_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(ContainerError::Http(format!(
                "GET /v1/bays/{}/files/list failed ({status}): {body}",
                handle.id
            )));
        }
        let array = body
            .get("entries")
            .and_then(Value::as_array)
            .or_else(|| body.as_array())
            .ok_or_else(|| {
                ContainerError::Http("Shipyard files/list response missing `entries` array".into())
            })?;
        let mut out = Vec::with_capacity(array.len());
        for item in array {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let entry_path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| join_posix_path(path, &name));
            let is_dir = item
                .get("is_dir")
                .or_else(|| item.get("isDir"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let size = item.get("size").and_then(Value::as_u64);
            out.push(ContainerFileEntry {
                name,
                path: entry_path,
                is_dir,
                size,
            });
        }
        Ok(out)
    }

    async fn destroy(&self, handle: &ContainerHandle) -> Result<(), ContainerError> {
        let url = format!("{}/v1/bays/{}", self.base_url, handle.id);
        let resp = self
            .apply_auth(self.client.delete(&url))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
            let text = resp.text().await.unwrap_or_default();
            return Err(ContainerError::Http(format!(
                "DELETE /v1/bays/{} failed ({status}): {text}",
                handle.id
            )));
        }
        Ok(())
    }

    async fn health(&self) -> DriverHealth {
        let url = format!("{}/health", self.base_url);
        match self
            .apply_auth(self.client.get(&url))
            .timeout(Duration::from_secs(HEALTH_TIMEOUT_SECS))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => DriverHealth {
                backend: SandboxBackendKind::Shipyard,
                available: true,
                detail: format!("Shipyard endpoint `{}` healthy", self.base_url),
            },
            Ok(resp) => DriverHealth {
                backend: SandboxBackendKind::Shipyard,
                available: false,
                detail: format!(
                    "Shipyard endpoint `{}` returned HTTP {}",
                    self.base_url,
                    resp.status()
                ),
            },
            Err(error) => DriverHealth {
                backend: SandboxBackendKind::Shipyard,
                available: false,
                detail: format!("Shipyard endpoint `{}` unreachable: {error}", self.base_url),
            },
        }
    }
}

// ─── Shared Helpers ──────────────────────────────────────────────────────

pub(crate) fn validate_container_path(
    raw: &str,
    default_workdir: &str,
) -> Result<String, ContainerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(ContainerError::InvalidInput(
            "container path must be non-empty and contain no NUL bytes".into(),
        ));
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        return Err(ContainerError::InvalidInput(
            "container path must not contain control characters".into(),
        ));
    }
    let normalized_slashes = trimmed.replace('\\', "/");
    if normalized_slashes.split('/').any(|seg| seg == "..") {
        return Err(ContainerError::InvalidInput(format!(
            "container path `{raw}` must not contain `..` traversal components"
        )));
    }
    if normalized_slashes.starts_with('/') {
        Ok(collapse_posix_path(&normalized_slashes))
    } else {
        Ok(collapse_posix_path(&join_posix_path(
            default_workdir,
            &normalized_slashes,
        )))
    }
}

fn collapse_posix_path(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn join_posix_path(base: &str, name: &str) -> String {
    let base = base.trim_end_matches('/');
    let name = name.trim_start_matches('/');
    if base.is_empty() {
        format!("/{name}")
    } else if name.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

fn normalize_session_id(raw: &str) -> Result<String, ContainerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ContainerError::InvalidInput(
            "sessionId must not be empty".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_label(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .take(63)
        .collect()
}

fn parse_ls_output(dir_path: &str, stdout: &str) -> Vec<ContainerFileEntry> {
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, is_dir) = match line.strip_suffix('/') {
                Some(stripped) => (stripped, true),
                None => (line, false),
            };
            ContainerFileEntry {
                name: name.to_owned(),
                path: join_posix_path(dir_path, name),
                is_dir,
                size: None,
            }
        })
        .collect()
}

async fn run_cli_command(
    program: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<ContainerExecOutput, ContainerError> {
    run_cli_command_raw(program, args, stdin_bytes, timeout, MAX_EXEC_STREAM_BYTES).await
}

async fn read_stream_bounded<R>(mut reader: R, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut scratch = [0_u8; 8192];
    loop {
        let n = reader.read(&mut scratch).await?;
        if n == 0 {
            break;
        }
        if buf.len() < max_bytes {
            let remaining = max_bytes - buf.len();
            if n <= remaining {
                buf.extend_from_slice(&scratch[..n]);
            } else {
                buf.extend_from_slice(&scratch[..remaining]);
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((buf, truncated))
}

async fn run_cli_command_raw(
    program: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Result<ContainerExecOutput, ContainerError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|error| ContainerError::CommandFailed(format!("spawn `{program}`: {error}")))?;
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let run_fut = async {
        let stdin_fut = async {
            if let (Some(bytes), Some(mut stdin)) = (stdin_bytes, stdin_pipe) {
                if let Err(error) = stdin.write_all(bytes).await
                    && error.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(ContainerError::CommandFailed(format!(
                        "write stdin: {error}"
                    )));
                }
                let _ = stdin.shutdown().await;
            }
            Ok::<(), ContainerError>(())
        };
        let stdout_fut = async {
            match stdout_pipe {
                Some(pipe) => read_stream_bounded(pipe, max_stdout_bytes).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let stderr_fut = async {
            match stderr_pipe {
                Some(pipe) => read_stream_bounded(pipe, MAX_EXEC_STREAM_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let wait_fut = child.wait();

        let (stdin_res, stdout_res, stderr_res, status_res) =
            tokio::join!(stdin_fut, stdout_fut, stderr_fut, wait_fut);
        let status = status_res
            .map_err(|error| ContainerError::CommandFailed(format!("wait `{program}`: {error}")))?;
        let (stdout_buf, out_trunc) = stdout_res.map_err(|error| {
            ContainerError::CommandFailed(format!("read stdout `{program}`: {error}"))
        })?;
        let (stderr_buf, err_trunc) = stderr_res.map_err(|error| {
            ContainerError::CommandFailed(format!("read stderr `{program}`: {error}"))
        })?;
        stdin_res?;

        let (stdout, utf8_out_trunc) =
            truncate_utf8(&String::from_utf8_lossy(&stdout_buf), max_stdout_bytes);
        let (stderr, utf8_err_trunc) =
            truncate_utf8(&String::from_utf8_lossy(&stderr_buf), MAX_EXEC_STREAM_BYTES);
        Ok(ContainerExecOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
            timed_out: false,
            truncated: out_trunc || err_trunc || utf8_out_trunc || utf8_err_trunc,
        })
    };

    match tokio::time::timeout(timeout, run_fut).await {
        Ok(result) => result,
        Err(_) => {
            let _ = child.start_kill();
            Ok(ContainerExecOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("command timed out after {}s", timeout.as_secs()),
                timed_out: true,
                truncated: false,
            })
        },
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut split = max_bytes;
    while split > 0 && !text.is_char_boundary(split) {
        split -= 1;
    }
    (text[..split].to_owned(), true)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[test]
    fn docker_create_args_apply_hardened_flags_and_optional_workspace_mount() {
        let driver = DockerDriver::new(DockerConfig {
            memory_mb: 1024,
            cpu_count: 2.0,
            pids_limit: 128,
            network_disabled: true,
            mount_workspace: false,
            ..DockerConfig::default()
        });
        let args = driver.build_create_args("sess/1:test", Some(Path::new("/host/repo")));
        assert!(args.contains(&"--cap-drop=ALL".to_owned()));
        assert!(args.contains(&"--security-opt=no-new-privileges".to_owned()));
        assert!(args.contains(&"--network=none".to_owned()));
        assert!(args.contains(&"1024m".to_owned()));
        assert!(args.contains(&"astrcode.managed=true".to_owned()));
        assert!(args.contains(&"astrcode.session=sess_1_test".to_owned()));
        assert!(!args.contains(&"-v".to_owned()));

        let mounted = DockerDriver::new(DockerConfig {
            mount_workspace: true,
            network_disabled: false,
            ..DockerConfig::default()
        });
        let mounted_args = mounted.build_create_args("s1", Some(Path::new("/host/repo")));
        assert!(!mounted_args.contains(&"--network=none".to_owned()));
        assert!(mounted_args.contains(&"-v".to_owned()));
    }

    #[test]
    fn container_path_validation_resolves_relative_and_rejects_traversal() {
        assert_eq!(
            validate_container_path("src/main.py", "/workspace").unwrap(),
            "/workspace/src/main.py"
        );
        assert_eq!(
            validate_container_path("/tmp/out.txt", "/workspace").unwrap(),
            "/tmp/out.txt"
        );
        assert_eq!(
            validate_container_path(".", "/workspace").unwrap(),
            "/workspace"
        );
        for bad in [
            "",
            "  ",
            "../etc/passwd",
            "/workspace/../etc",
            "a\0b",
            "a\nb",
        ] {
            assert!(
                validate_container_path(bad, "/workspace").is_err(),
                "expected invalid path to fail: {bad:?}"
            );
        }
    }

    async fn spawn_mock_shipyard() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut stored_file = String::new();
            for _ in 0..8 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0_u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or_default();
                assert!(
                    raw.to_ascii_lowercase()
                        .contains("authorization: bearer test-token"),
                    "missing bearer token in request: {raw}"
                );
                let body_start = raw.find("\r\n\r\n").map(|idx| idx + 4).unwrap_or(raw.len());
                let body = &raw[body_start..];
                let (status, resp_body) = if first_line.starts_with("GET /health ") {
                    ("200 OK", json!({"ok": true}).to_string())
                } else if first_line.starts_with("POST /v1/bays ") {
                    (
                        "200 OK",
                        json!({"id": "bay-42", "workdir": "/workspace"}).to_string(),
                    )
                } else if first_line.starts_with("POST /v1/bays/bay-42/exec ") {
                    (
                        "200 OK",
                        json!({
                            "exit_code": 0,
                            "stdout": "hello from shipyard\n",
                            "stderr": "",
                            "timed_out": false
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("PUT /v1/bays/bay-42/files ") {
                    let parsed: Value = serde_json::from_str(body).unwrap();
                    stored_file = parsed["content"].as_str().unwrap().to_owned();
                    ("200 OK", json!({"ok": true}).to_string())
                } else if first_line.starts_with("GET /v1/bays/bay-42/files?") {
                    ("200 OK", json!({"content": stored_file}).to_string())
                } else if first_line.starts_with("GET /v1/bays/bay-42/files/list?") {
                    (
                        "200 OK",
                        json!({
                            "entries": [
                                {"name": "demo.txt", "path": "/workspace/demo.txt", "is_dir": false, "size": 5}
                            ]
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("DELETE /v1/bays/bay-42 ") {
                    ("200 OK", json!({"deleted": true}).to_string())
                } else {
                    ("404 Not Found", json!({"error": first_line}).to_string())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn shipyard_pool_reuses_session_container_handles_files_exec_and_destroy() {
        let (base_url, server) = spawn_mock_shipyard().await;
        let cfg = SandboxExtensionConfig {
            backend: SandboxBackendKind::Shipyard,
            shipyard: ShipyardConfig {
                base_url: Some(base_url),
                token: Some("test-token".into()),
                ..ShipyardConfig::default()
            },
            ..SandboxExtensionConfig::default()
        };
        let pool = ContainerPool::new(Arc::new(RwLock::new(cfg)));

        let health = pool.health().await;
        assert!(health.available, "{}", health.detail);

        let h1 = pool.ensure_session("sess-1", None).await.unwrap();
        let h2 = pool.ensure_session("sess-1", None).await.unwrap();
        assert_eq!(h1.id, "bay-42");
        assert_eq!(h1.id, h2.id, "second ensure must reuse active session bay");
        assert_eq!(pool.snapshot().active_count, 1);

        let (_, exec_out) = pool
            .exec(
                "sess-1",
                None,
                ContainerExecRequest {
                    command: "echo hi".into(),
                    cwd: None,
                    timeout_secs: Some(10),
                    stdin: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(exec_out.exit_code, 0);
        assert_eq!(exec_out.stdout, "hello from shipyard\n");

        let (_, written_path, written_bytes) = pool
            .write_file("sess-1", None, "demo.txt", "hello")
            .await
            .unwrap();
        assert_eq!(written_path, "/workspace/demo.txt");
        assert_eq!(written_bytes, 5);

        let (_, _, content) = pool.read_file("sess-1", None, "demo.txt").await.unwrap();
        assert_eq!(content, "hello");

        let (_, _, entries) = pool.list_files("sess-1", None, ".").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "demo.txt");

        assert!(pool.destroy_session("sess-1").await.unwrap());
        assert_eq!(pool.snapshot().active_count, 0);
        assert!(!pool.destroy_session("sess-1").await.unwrap());

        server.abort();
    }

    #[tokio::test]
    async fn backend_none_returns_backend_not_configured_and_evicts_expired_entries() {
        let pool = ContainerPool::new(Arc::new(RwLock::new(SandboxExtensionConfig::default())));
        let err = pool.ensure_session("sess-none", None).await.unwrap_err();
        assert!(matches!(err, ContainerError::BackendNotConfigured));
        assert!(!pool.health().await.available);

        // Insert a synthetic already-expired entry to verify TTL eviction tears it down cleanly.
        pool.entries.lock().insert(
            "sess-expired".into(),
            PoolSlot::Ready(PoolEntry {
                handle: ContainerHandle {
                    id: "expired-1".into(),
                    backend: SandboxBackendKind::None,
                    workdir: "/workspace".into(),
                    created_at_ms: 0,
                },
                last_used: Instant::now() - Duration::from_secs(120),
                ttl: Duration::from_secs(30),
            }),
        );
        assert_eq!(pool.snapshot().active_count, 1);
        assert_eq!(pool.evict_expired().await, 1);
        assert_eq!(pool.snapshot().active_count, 0);
    }

    #[tokio::test]
    async fn ttl_sweeper_automatically_evicts_idle_containers_and_exits_on_stop() {
        let pool = Arc::new(ContainerPool::new(Arc::new(RwLock::new(
            SandboxExtensionConfig::default(),
        ))));
        pool.entries.lock().insert(
            "sess-idle".into(),
            PoolSlot::Ready(PoolEntry {
                handle: ContainerHandle {
                    id: "idle-1".into(),
                    backend: SandboxBackendKind::None,
                    workdir: "/workspace".into(),
                    created_at_ms: 0,
                },
                last_used: Instant::now() - Duration::from_secs(90),
                ttl: Duration::from_secs(30),
            }),
        );

        let (stop_tx, stop_rx) = watch::channel(false);
        let sweeper =
            tokio::spawn(Arc::clone(&pool).run_ttl_sweeper(Duration::from_millis(20), stop_rx));
        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.snapshot().active_count > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("TTL sweeper must automatically evict expired container");

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), sweeper)
            .await
            .expect("TTL sweeper must exit promptly on stop signal")
            .expect("sweeper task should not panic");
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_creates_and_destroy_does_not_block() {
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let create_started = Arc::new(tokio::sync::Notify::new());
        let create_release = Arc::new(tokio::sync::Notify::new());
        let create_count = Arc::new(AtomicUsize::new(0));
        let delete_count = Arc::new(AtomicUsize::new(0));
        let delete_done = Arc::new(tokio::sync::Notify::new());

        let srv_started = Arc::clone(&create_started);
        let srv_release = Arc::clone(&create_release);
        let srv_creates = Arc::clone(&create_count);
        let srv_deletes = Arc::clone(&delete_count);
        let srv_delete_done = Arc::clone(&delete_done);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let started = Arc::clone(&srv_started);
                let release = Arc::clone(&srv_release);
                let creates = Arc::clone(&srv_creates);
                let deletes = Arc::clone(&srv_deletes);
                let delete_done = Arc::clone(&srv_delete_done);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let first_line = raw.lines().next().unwrap_or_default();
                    let (status, resp_body) = if first_line.starts_with("POST /v1/bays ") {
                        let seq = creates.fetch_add(1, Ordering::SeqCst) + 1;
                        started.notify_one();
                        release.notified().await;
                        (
                            "200 OK",
                            json!({"id": format!("bay-{seq}"), "workdir": "/workspace"})
                                .to_string(),
                        )
                    } else if first_line.starts_with("DELETE /v1/bays/") {
                        deletes.fetch_add(1, Ordering::SeqCst);
                        delete_done.notify_one();
                        ("200 OK", json!({"deleted": true}).to_string())
                    } else {
                        ("404 Not Found", json!({"error": first_line}).to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let cfg = SandboxExtensionConfig {
            backend: SandboxBackendKind::Shipyard,
            shipyard: ShipyardConfig {
                base_url: Some(format!("http://{addr}")),
                token: Some("test-token".into()),
                ..ShipyardConfig::default()
            },
            ..SandboxExtensionConfig::default()
        };
        let pool = Arc::new(ContainerPool::new(Arc::new(RwLock::new(cfg))));

        // 1. Two concurrent `ensure_session` calls coalesce into a single backend create.
        let p1 = Arc::clone(&pool);
        let p2 = Arc::clone(&pool);
        let t1 = tokio::spawn(async move { p1.ensure_session("sess-sf", None).await });
        create_started.notified().await;
        let t2 = tokio::spawn(async move { p2.ensure_session("sess-sf", None).await });
        tokio::task::yield_now().await;
        create_release.notify_one();
        let h1 = t1.await.unwrap().unwrap();
        let h2 = t2.await.unwrap().unwrap();
        assert_eq!(h1.id, "bay-1");
        assert_eq!(h1.id, h2.id);
        assert_eq!(create_count.load(Ordering::SeqCst), 1);

        // 2. `destroy_session` does not block while a slow create is in flight, and the orphaned
        //    bay is cleaned up automatically once creation completes.
        let p3 = Arc::clone(&pool);
        let t3 = tokio::spawn(async move { p3.ensure_session("sess-cancel", None).await });
        create_started.notified().await;
        let destroyed = tokio::time::timeout(
            Duration::from_millis(500),
            pool.destroy_session("sess-cancel"),
        )
        .await
        .expect("destroy_session must not block on slow backend create")
        .unwrap();
        assert!(destroyed);
        create_release.notify_one();
        assert!(
            t3.await.unwrap().is_err(),
            "in-flight create for destroyed session must error"
        );
        tokio::time::timeout(Duration::from_secs(2), delete_done.notified())
            .await
            .expect("orphaned bay must be destroyed automatically");
        assert_eq!(delete_count.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn cli_command_bounds_output_streaming_and_times_out_during_blocked_stdin() {
        #[cfg(windows)]
        let (spam_prog, spam_args, sleep_prog, sleep_args) = (
            "cmd.exe",
            vec![
                "/C".to_owned(),
                "for /L %i in (1,1,50) do @echo 0123456789abcdef".to_owned(),
            ],
            "powershell.exe",
            vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "Start-Sleep -Seconds 5".to_owned(),
            ],
        );
        #[cfg(not(windows))]
        let (spam_prog, spam_args, sleep_prog, sleep_args) = (
            "/bin/sh",
            vec![
                "-c".to_owned(),
                "i=0; while [ $i -lt 50 ]; do echo 0123456789abcdef; i=$((i+1)); done".to_owned(),
            ],
            "/bin/sh",
            vec!["-c".to_owned(), "sleep 5".to_owned()],
        );

        let bounded = run_cli_command_raw(spam_prog, &spam_args, None, Duration::from_secs(5), 64)
            .await
            .expect("bounded exec");
        assert!(!bounded.timed_out);
        assert_eq!(bounded.exit_code, 0);
        assert!(bounded.truncated);
        assert!(bounded.stdout.len() <= 64);

        // Large stdin payload (> OS pipe buffer) sent to a command that ignores stdin must time
        // out promptly instead of deadlocking before the timeout starts.
        let big_stdin = vec![b'x'; 512 * 1024];
        let timed = tokio::time::timeout(
            Duration::from_secs(3),
            run_cli_command_raw(
                sleep_prog,
                &sleep_args,
                Some(&big_stdin),
                Duration::from_millis(250),
                1024,
            ),
        )
        .await
        .expect("stdin timeout must not hang")
        .expect("timed out exec result");
        assert!(timed.timed_out);
    }

    #[tokio::test]
    async fn shipyard_read_file_rejects_oversized_content() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let oversized = "a".repeat(MAX_CONTAINER_FILE_BYTES + 16);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{oversized}",
                    oversized.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let driver = ShipyardDriver::new(ShipyardConfig {
            base_url: Some(format!("http://{addr}")),
            token: Some("test-token".into()),
            ..ShipyardConfig::default()
        })
        .unwrap();
        let handle = ContainerHandle {
            id: "bay-1".into(),
            backend: SandboxBackendKind::Shipyard,
            workdir: "/workspace".into(),
            created_at_ms: 0,
        };
        let err = driver
            .read_file(&handle, "/workspace/huge.bin")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ContainerError::InvalidInput(_)),
            "got {err:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn shipyard_read_file_aborts_oversized_chunked_stream_before_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: \
                              chunked\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(header.as_bytes()).await;
                let chunk_data = vec![b'a'; 65_536];
                for _ in 0..33 {
                    if socket.write_all(b"10000\r\n").await.is_err()
                        || socket.write_all(&chunk_data).await.is_err()
                        || socket.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                }
                // Deliberately hold the stream open without terminating the chunked body;
                // bounded reading must reject as soon as the byte cap is crossed.
                std::future::pending::<()>().await;
            }
        });

        let driver = ShipyardDriver::new(ShipyardConfig {
            base_url: Some(format!("http://{addr}")),
            token: Some("test-token".into()),
            ..ShipyardConfig::default()
        })
        .unwrap();
        let handle = ContainerHandle {
            id: "bay-1".into(),
            backend: SandboxBackendKind::Shipyard,
            workdir: "/workspace".into(),
            created_at_ms: 0,
        };
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            driver.read_file(&handle, "/workspace/stream.bin"),
        )
        .await
        .expect("read_file must abort oversized stream without waiting for EOF")
        .unwrap_err();
        assert!(
            matches!(err, ContainerError::InvalidInput(_)),
            "got {err:?}"
        );
        server.abort();
    }
}
