//! Fixed-backend container sandbox drivers (`docker` CLI + `shipyard` HTTP API) and per-session
//! [`ContainerPool`] lifecycle management.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    sync::{Mutex as AsyncMutex, watch},
};
use url::Url;

use crate::config::{DockerConfig, SandboxBackendKind, SandboxExtensionConfig, ShipyardConfig};

const MAX_EXEC_STREAM_BYTES: usize = 256 * 1024;
const MAX_CONTAINER_FILE_BYTES: usize = 2 * 1024 * 1024;
const HEALTH_TIMEOUT_SECS: u64 = 5;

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

/// Session-keyed container pool with lazy creation, TTL eviction, and explicit destruction.
pub(crate) struct ContainerPool {
    config: Arc<RwLock<SandboxExtensionConfig>>,
    entries: Mutex<HashMap<String, PoolEntry>>,
    session_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl ContainerPool {
    pub(crate) fn new(config: Arc<RwLock<SandboxExtensionConfig>>) -> Self {
        Self {
            config,
            entries: Mutex::new(HashMap::new()),
            session_locks: Mutex::new(HashMap::new()),
        }
    }

    fn session_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.session_locks.lock();
        Arc::clone(
            locks
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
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
        let cfg = self.current_config();
        let driver = ContainerDriver::from_config(&cfg)?;
        let lock = self.session_lock(&session_id);
        let _guard = lock.lock().await;

        let stale = {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.get_mut(&session_id) {
                if entry.handle.backend == cfg.backend && entry.last_used.elapsed() < entry.ttl {
                    entry.last_used = Instant::now();
                    return Ok(entry.handle.clone());
                }
                entries.remove(&session_id).map(|old| old.handle)
            } else {
                None
            }
        };

        if let Some(stale_handle) = stale {
            self.destroy_handle_best_effort(&cfg, &stale_handle).await;
        }

        let handle = driver.create_container(&session_id, host_workspace).await?;
        let ttl = Duration::from_secs(cfg.ttl_secs());
        self.entries.lock().insert(
            session_id,
            PoolEntry {
                handle: handle.clone(),
                last_used: Instant::now(),
                ttl,
            },
        );
        Ok(handle)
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
        let lock = self.session_lock(&session_id);
        let _guard = lock.lock().await;
        let removed = self.entries.lock().remove(&session_id);
        self.session_locks.lock().remove(&session_id);
        let Some(entry) = removed else {
            return Ok(false);
        };
        let cfg = self.current_config();
        self.destroy_handle(&cfg, &entry.handle).await?;
        Ok(true)
    }

    pub(crate) async fn evict_expired(&self) -> usize {
        let expired: Vec<ContainerHandle> = {
            let mut entries = self.entries.lock();
            let expired_keys: Vec<String> = entries
                .iter()
                .filter(|(_, entry)| entry.last_used.elapsed() >= entry.ttl)
                .map(|(key, _)| key.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| entries.remove(&key).map(|entry| entry.handle))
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
        let handles: Vec<ContainerHandle> = {
            let mut entries = self.entries.lock();
            entries.drain().map(|(_, entry)| entry.handle).collect()
        };
        self.session_locks.lock().clear();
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
            .map(|(session_id, entry)| ActiveContainerSummary {
                session_id: session_id.clone(),
                container_id: entry.handle.id.clone(),
                backend: entry.handle.backend,
                workdir: entry.handle.workdir.clone(),
                idle_secs: entry.last_used.elapsed().as_secs(),
                ttl_secs: entry.ttl.as_secs(),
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
        if let Some(entry) = self.entries.lock().get_mut(session_id) {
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(15)))
            .build()
            .map_err(|error| ContainerError::Http(error.to_string()))?;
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
        match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    async fn create_container(&self, session_id: &str) -> Result<ContainerHandle, ContainerError> {
        let url = format!("{}/v1/bays", self.base_url);
        let resp = self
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
        let body: Value = resp
            .json()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        if !status.is_success() {
            return Err(ContainerError::Http(format!(
                "POST /v1/bays failed ({status}): {body}"
            )));
        }
        let id = body
            .get("id")
            .or_else(|| body.get("bay_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ContainerError::Http("Shipyard /v1/bays response missing `id` field".into())
            })?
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
        let url = format!("{}/v1/bays/{}/exec", self.base_url, handle.id);
        let timeout_secs = request.timeout_secs.unwrap_or(self.timeout_secs);
        let resp = self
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
        let body: Value = resp
            .json()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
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
        let resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        let raw_text = resp
            .text()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        if !status.is_success() {
            return Err(ContainerError::Http(format!(
                "GET /v1/bays/{}/files failed ({status}): {raw_text}",
                handle.id
            )));
        }
        if let Ok(json_body) = serde_json::from_str::<Value>(&raw_text)
            && let Some(content) = json_body.get("content").and_then(Value::as_str)
        {
            return Ok(content.to_owned());
        }
        Ok(raw_text)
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
        let resp = self
            .apply_auth(self.client.get(url))
            .send()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|error| ContainerError::Http(error.to_string()))?;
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
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(bytes)
            .await
            .map_err(|error| ContainerError::CommandFailed(format!("write stdin: {error}")))?;
        drop(stdin);
    }

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let (stdout, out_trunc) =
                truncate_utf8(&String::from_utf8_lossy(&output.stdout), max_stdout_bytes);
            let (stderr, err_trunc) = truncate_utf8(
                &String::from_utf8_lossy(&output.stderr),
                MAX_EXEC_STREAM_BYTES,
            );
            Ok(ContainerExecOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout,
                stderr,
                timed_out: false,
                truncated: out_trunc || err_trunc,
            })
        },
        Ok(Err(error)) => Err(ContainerError::CommandFailed(format!(
            "wait `{program}`: {error}"
        ))),
        Err(_) => Ok(ContainerExecOutput {
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("command timed out after {}s", timeout.as_secs()),
            timed_out: true,
            truncated: false,
        }),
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
            PoolEntry {
                handle: ContainerHandle {
                    id: "expired-1".into(),
                    backend: SandboxBackendKind::None,
                    workdir: "/workspace".into(),
                    created_at_ms: 0,
                },
                last_used: Instant::now() - Duration::from_secs(120),
                ttl: Duration::from_secs(30),
            },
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
            PoolEntry {
                handle: ContainerHandle {
                    id: "idle-1".into(),
                    backend: SandboxBackendKind::None,
                    workdir: "/workspace".into(),
                    created_at_ms: 0,
                },
                last_used: Instant::now() - Duration::from_secs(90),
                ttl: Duration::from_secs(30),
            },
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
}
