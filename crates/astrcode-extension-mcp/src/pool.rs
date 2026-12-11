//! Persistent MCP process pool.
//!
//! MCP server processes are spawned once during pre-warm and kept alive for the
//! extension lifecycle. All `list_tools` and `call_tool` requests reuse
//! the same long-lived connections, eliminating per-request spawn/initialize/kill
//! overhead from turn and session paths.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
};

// Re-export for use in lib.rs
pub(crate) use self::error::McpPoolError;
use crate::{
    config::{McpServerConfig, McpServerTransport},
    http_client::HttpPooledClient,
    protocol::{self, CallToolResult, JsonRpcResponse, McpTool},
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const STDERR_TAIL_BYTES: usize = 8192;
const STDOUT_CHANNEL_CAPACITY: usize = 64;

mod error {
    #[derive(Debug, thiserror::Error)]
    pub(crate) enum McpPoolError {
        #[error("spawn MCP server '{server}': {source}")]
        Spawn {
            server: String,
            source: std::io::Error,
        },
        #[error("MCP server '{server}' did not expose {stream}")]
        MissingPipe {
            server: String,
            stream: &'static str,
        },
        #[error("write MCP request: {0}")]
        Write(std::io::Error),
        #[error("read MCP stdout: {0}")]
        Stdout(std::io::Error),
        #[error("parse MCP response from stdout: {source}; line: {line}")]
        ParseResponse {
            line: String,
            source: serde_json::Error,
        },
        #[error("MCP request {id} timed out after {timeout_ms}ms; stderr tail: {stderr}")]
        Timeout {
            id: u64,
            timeout_ms: u128,
            stderr: String,
        },
        #[error("MCP stdout closed before response {id}; stderr tail: {stderr}")]
        Closed { id: u64, stderr: String },
        #[error(
            "MCP response id mismatch: expected {expected}, got {actual:?}; stderr tail: {stderr}"
        )]
        MismatchedResponse {
            expected: u64,
            actual: Option<u64>,
            stderr: String,
        },
        #[error("MCP server returned JSON-RPC error {code}: {message}; stderr tail: {stderr}")]
        Rpc {
            code: i32,
            message: String,
            stderr: String,
        },
        #[error("parse MCP result: {0}")]
        Result(serde_json::Error),
        #[error("HTTP request failed: {message}")]
        Http { message: String },
        #[error("HTTP request to {url} timed out")]
        HttpTimeout { url: String },
        #[error("HTTP MCP session expired with status {status} from {url}; body: {body}")]
        HttpSessionExpired {
            status: u16,
            url: String,
            body: String,
        },
        #[error("a pooled MCP stdio server process is no longer running")]
        UnhealthyProcess,
    }
}

/// Persistent pool of MCP server processes/connections.
///
/// Each pooled client serializes its requests while independent servers may
/// run in parallel.
pub(crate) struct McpProcessPool {
    pool: AsyncMutex<HashMap<ServerId, Arc<PooledClient>>>,
    init_locks: AsyncMutex<HashMap<ServerId, Arc<AsyncMutex<()>>>>,
    timeout: Duration,
}

/// Structural identifier for a server config (transport + connection params).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ServerId(McpServerTransport);

impl ServerId {
    fn from_config(server: &McpServerConfig) -> Self {
        Self(server.transport.clone())
    }
}

enum PooledClient {
    Stdio(Box<StdioPooledClient>),
    Http(Box<HttpPooledClient>),
}

/// Long-lived stdio MCP process.
struct StdioPooledClient {
    /// Child process handle. Wrapped in Option so shutdown can take it.
    child: std::sync::Mutex<Option<Child>>,
    stdin: AsyncMutex<Option<tokio::process::ChildStdin>>,
    responses: AsyncMutex<mpsc::Receiver<Result<JsonRpcResponse, McpPoolError>>>,
    request_lock: AsyncMutex<()>,
    next_id: AtomicU64,
    timeout: Duration,
    stderr_buffer: Arc<AsyncMutex<TailBuffer>>,
    stdout_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    stderr_task: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Drop for StdioPooledClient {
    fn drop(&mut self) {
        // 进程回收依赖 spawn 时设置的 `kill_on_drop(true)`:`Child` 随结构体
        // drop 时由 tokio 的 ChildDropGuard 触发 kill,这里只需终止 I/O 任务。
        for task in [&mut self.stdout_task, &mut self.stderr_task] {
            let task = task.get_mut().unwrap_or_else(|error| error.into_inner());
            if let Some(task) = task.take() {
                task.abort();
            }
        }
    }
}

// ─── McpProcessPool ──────────────────────────────────────────────────────

impl McpProcessPool {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            pool: AsyncMutex::new(HashMap::new()),
            init_locks: AsyncMutex::new(HashMap::new()),
            timeout,
        }
    }

    /// Execute `tools/list`, restoring a dead pooled process if needed.
    pub(crate) async fn list_tools(
        &self,
        server: &McpServerConfig,
    ) -> Result<Vec<McpTool>, McpPoolError> {
        self.execute_with_reconnect(
            server,
            error_invalidates_client,
            list_tools_from_entry,
            list_tools_from_entry,
        )
        .await
    }

    /// Execute `tools/call`, restoring a dead pooled process if needed.
    pub(crate) async fn call_tool(
        &self,
        server: &McpServerConfig,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpPoolError> {
        let initial_arguments = arguments.clone();
        self.execute_with_reconnect(
            server,
            should_retry_call_after_reconnect,
            |entry| call_tool_from_entry(entry, tool_name, initial_arguments),
            |entry| call_tool_from_entry(entry, tool_name, arguments),
        )
        .await
    }

    async fn execute_with_reconnect<T, First, FirstFuture, Retry, RetryFuture>(
        &self,
        server: &McpServerConfig,
        should_retry: fn(&McpPoolError) -> bool,
        first: First,
        retry: Retry,
    ) -> Result<T, McpPoolError>
    where
        First: FnOnce(Arc<PooledClient>) -> FirstFuture,
        FirstFuture: Future<Output = Result<T, McpPoolError>>,
        Retry: FnOnce(Arc<PooledClient>) -> RetryFuture,
        RetryFuture: Future<Output = Result<T, McpPoolError>>,
    {
        let (id, entry) = self.pooled_entry(server).await?;
        let error = match first(Arc::clone(&entry)).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let retry_after_reconnect = should_retry(&error);
        if error_invalidates_client(&error) {
            self.evict_entry_if_current(&id, &entry).await;
        }
        if !retry_after_reconnect {
            return Err(error);
        }

        let (retry_id, retry_entry) = self.pooled_entry(server).await?;
        let result = retry(Arc::clone(&retry_entry)).await;
        if let Err(error) = &result
            && error_invalidates_client(error)
        {
            self.evict_entry_if_current(&retry_id, &retry_entry).await;
        }
        result
    }

    async fn pooled_entry(
        &self,
        server: &McpServerConfig,
    ) -> Result<(ServerId, Arc<PooledClient>), McpPoolError> {
        self.ensure_pooled(server).await
    }

    /// Probe initialized MCP connections without silently respawning them.
    pub(crate) async fn health(&self) -> Result<(), McpPoolError> {
        let entries: Vec<_> = {
            let pool = self.pool.lock().await;
            pool.values().cloned().collect()
        };
        for entry in entries {
            if let PooledClient::Stdio(client) = entry.as_ref()
                && !client_healthy(client)
            {
                return Err(McpPoolError::UnhealthyProcess);
            }
            list_tools_from_entry(entry).await?;
        }
        Ok(())
    }

    /// Shut down all pooled processes gracefully (stdin close → wait → kill).
    pub(crate) async fn shutdown(&self) {
        let entries = {
            let mut pool = self.pool.lock().await;
            pool.drain().map(|(_, entry)| entry).collect::<Vec<_>>()
        };
        self.init_locks.lock().await.clear();
        shutdown_all(entries).await;
    }

    /// Drop pooled clients that are no longer referenced by any warm cache.
    pub(crate) async fn retain_servers(&self, servers: &[McpServerConfig]) {
        let active = servers
            .iter()
            .map(ServerId::from_config)
            .collect::<HashSet<_>>();
        let stale = {
            let mut pool = self.pool.lock().await;
            let stale_ids = pool
                .keys()
                .filter(|id| !active.contains(*id))
                .cloned()
                .collect::<Vec<_>>();
            stale_ids
                .into_iter()
                .filter_map(|id| pool.remove(&id))
                .collect::<Vec<_>>()
        };
        self.init_locks
            .lock()
            .await
            .retain(|id, _| active.contains(id));
        shutdown_all(stale).await;
    }

    async fn evict_entry_if_current(&self, id: &ServerId, expected: &Arc<PooledClient>) {
        let removed = {
            let mut pool = self.pool.lock().await;
            let is_current = pool
                .get(id)
                .is_some_and(|entry| Arc::ptr_eq(entry, expected));
            is_current.then(|| pool.remove(id)).flatten()
        };
        if let Some(entry) = removed {
            shutdown_pooled(entry).await;
        }
    }

    /// Ensure a server has a live pooled client. If the current one is dead,
    /// respawn and reinitialize with per-server deduplication.
    async fn ensure_pooled(
        &self,
        server: &McpServerConfig,
    ) -> Result<(ServerId, Arc<PooledClient>), McpPoolError> {
        let id = ServerId::from_config(server);
        if let Some(entry) = self.live_entry(&id).await {
            return Ok((id, entry));
        }

        let init_lock = {
            let mut locks = self.init_locks.lock().await;
            Arc::clone(
                locks
                    .entry(id.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _init = init_lock.lock().await;

        let removed = {
            let mut pool = self.pool.lock().await;
            match pool.get(&id) {
                Some(entry) => match entry.as_ref() {
                    PooledClient::Stdio(client) if client_healthy(client) => {
                        return Ok((id, Arc::clone(entry)));
                    },
                    PooledClient::Stdio(_) => pool.remove(&id),
                    PooledClient::Http(_) => {
                        // HTTP health is validated by requests; session-expired responses
                        // evict the entry and force a fresh initialize on retry.
                        return Ok((id, Arc::clone(entry)));
                    },
                },
                None => None,
            }
        };
        if let Some(removed) = removed {
            shutdown_pooled(removed).await;
        }

        let candidate = match &server.transport {
            McpServerTransport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let client = spawn_stdio(
                    &server.name,
                    command,
                    args,
                    env,
                    cwd.as_deref(),
                    self.timeout,
                )
                .await?;
                Arc::new(PooledClient::Stdio(Box::new(client)))
            },
            McpServerTransport::Http { url, headers } => {
                let client = HttpPooledClient::initialize(url, headers, self.timeout).await?;
                Arc::new(PooledClient::Http(Box::new(client)))
            },
        };
        self.pool
            .lock()
            .await
            .insert(id.clone(), Arc::clone(&candidate));
        Ok((id, candidate))
    }

    async fn live_entry(&self, id: &ServerId) -> Option<Arc<PooledClient>> {
        let pool = self.pool.lock().await;
        let entry = pool.get(id)?;
        match entry.as_ref() {
            PooledClient::Stdio(client) if client_healthy(client) => Some(Arc::clone(entry)),
            PooledClient::Stdio(_) => None,
            PooledClient::Http(_) => Some(Arc::clone(entry)),
        }
    }
}

async fn list_tools_from_entry(entry: Arc<PooledClient>) -> Result<Vec<McpTool>, McpPoolError> {
    match entry.as_ref() {
        PooledClient::Stdio(client) => {
            execute_stdio_request(
                client,
                protocol::list_tools_request,
                protocol::parse_list_tools,
            )
            .await
        },
        PooledClient::Http(client) => client.list_tools().await,
    }
}

async fn call_tool_from_entry(
    entry: Arc<PooledClient>,
    tool_name: &str,
    arguments: Value,
) -> Result<CallToolResult, McpPoolError> {
    match entry.as_ref() {
        PooledClient::Stdio(client) => {
            execute_stdio_request(
                client,
                |id| protocol::call_tool_request(id, tool_name, arguments),
                protocol::parse_call_tool,
            )
            .await
        },
        PooledClient::Http(client) => client.call_tool(tool_name, arguments).await,
    }
}

async fn execute_stdio_request<T>(
    client: &StdioPooledClient,
    build_request: impl FnOnce(u64) -> Value,
    parse_result: fn(Value) -> Result<T, serde_json::Error>,
) -> Result<T, McpPoolError> {
    let _request = client.request_lock.lock().await;
    let id = client.next_id.fetch_add(1, Ordering::SeqCst);
    let result = request_result_stdio(client, build_request(id), id).await?;
    parse_result(result).map_err(McpPoolError::Result)
}

fn should_retry_call_after_reconnect(error: &McpPoolError) -> bool {
    matches!(error, McpPoolError::HttpSessionExpired { .. })
}

fn error_invalidates_client(error: &McpPoolError) -> bool {
    matches!(
        error,
        McpPoolError::Write(_)
            | McpPoolError::Stdout(_)
            | McpPoolError::ParseResponse { .. }
            | McpPoolError::Timeout { .. }
            | McpPoolError::Closed { .. }
            | McpPoolError::MismatchedResponse { .. }
            | McpPoolError::HttpSessionExpired { .. }
    )
}

// ─── Stdio helpers ─────────────────────────────────────────────────────

async fn shutdown_stdio(client: &StdioPooledClient) {
    drop(client.stdin.lock().await.take());
    let child_opt = {
        let mut guard = client
            .child
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        guard.take()
    };
    if let Some(mut child) = child_opt
        && tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait())
            .await
            .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let stdout_task = client
        .stdout_task
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    let stderr_task = client
        .stderr_task
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    tokio::join!(
        finish_stdio_task("stdout", stdout_task),
        finish_stdio_task("stderr", stderr_task),
    );
}

async fn finish_stdio_task(stream: &'static str, task: Option<JoinHandle<()>>) {
    let Some(mut task) = task else {
        return;
    };
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut task).await {
        Ok(Ok(())) => {},
        Ok(Err(error)) if !error.is_cancelled() => {
            tracing::warn!(%error, stream, "MCP stdio task failed during shutdown");
        },
        Ok(Err(_)) => {},
        Err(_) => {
            tracing::warn!(stream, "MCP stdio task timed out during shutdown");
            task.abort();
            let _ = task.await;
        },
    }
}

async fn shutdown_pooled(client: Arc<PooledClient>) {
    if let PooledClient::Stdio(client) = client.as_ref() {
        shutdown_stdio(client).await;
    }
}

async fn shutdown_all(clients: Vec<Arc<PooledClient>>) {
    futures_util::future::join_all(clients.into_iter().map(shutdown_pooled)).await;
}

// ─── Stdio client ────────────────────────────────────────────────────────

async fn spawn_stdio(
    server_name: &str,
    command_bin: &str,
    args: &[String],
    env: &std::collections::BTreeMap<String, String>,
    cwd: Option<&std::path::Path>,
    timeout: Duration,
) -> Result<StdioPooledClient, McpPoolError> {
    let mut command = Command::new(command_bin);
    command
        .args(args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_command_window(&mut command);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    fn take_pipe<T>(
        pipe: Option<T>,
        server: &str,
        stream: &'static str,
    ) -> Result<T, McpPoolError> {
        pipe.ok_or_else(|| McpPoolError::MissingPipe {
            server: server.to_owned(),
            stream,
        })
    }

    let mut child = command.spawn().map_err(|source| McpPoolError::Spawn {
        server: server_name.to_owned(),
        source,
    })?;
    let stdin = take_pipe(child.stdin.take(), server_name, "stdin")?;
    let stdout = take_pipe(child.stdout.take(), server_name, "stdout")?;
    let stderr = take_pipe(child.stderr.take(), server_name, "stderr")?;

    let (tx, responses) = mpsc::channel(STDOUT_CHANNEL_CAPACITY);
    let stdout_task = tokio::spawn(read_stdout(stdout, tx));
    let stderr_buffer = Arc::new(AsyncMutex::new(TailBuffer::new(STDERR_TAIL_BYTES)));
    let stderr_task = tokio::spawn(drain_stderr(stderr, Arc::clone(&stderr_buffer)));

    let client = StdioPooledClient {
        child: std::sync::Mutex::new(Some(child)),
        stdin: AsyncMutex::new(Some(stdin)),
        responses: AsyncMutex::new(responses),
        request_lock: AsyncMutex::new(()),
        next_id: AtomicU64::new(2),
        timeout,
        stderr_buffer,
        stdout_task: std::sync::Mutex::new(Some(stdout_task)),
        stderr_task: std::sync::Mutex::new(Some(stderr_task)),
    };

    initialize_stdio(&client).await?;

    Ok(client)
}

fn client_healthy(client: &StdioPooledClient) -> bool {
    match client.child.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        },
        Err(_) => false,
    }
}

async fn initialize_stdio(client: &StdioPooledClient) -> Result<(), McpPoolError> {
    request_result_stdio(client, protocol::initialize_request(1), 1).await?;
    send_stdio(client, protocol::initialized_notification()).await
}

async fn request_result_stdio(
    client: &StdioPooledClient,
    message: Value,
    id: u64,
) -> Result<Value, McpPoolError> {
    send_stdio(client, message).await?;
    read_result_stdio(client, id).await
}

async fn send_stdio(client: &StdioPooledClient, message: Value) -> Result<(), McpPoolError> {
    let mut guard = client.stdin.lock().await;
    let stdin = guard.as_mut().ok_or_else(|| {
        McpPoolError::Write(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "MCP stdio stdin is closed",
        ))
    })?;
    stdin
        .write_all(protocol::serialize_line(&message).as_bytes())
        .await
        .map_err(McpPoolError::Write)?;
    stdin.flush().await.map_err(McpPoolError::Write)
}

async fn read_result_stdio(client: &StdioPooledClient, id: u64) -> Result<Value, McpPoolError> {
    let mut responses = client.responses.lock().await;
    let deadline = tokio::time::Instant::now() + client.timeout;
    loop {
        let received = tokio::time::timeout_at(deadline, responses.recv()).await;
        let received = match received {
            Ok(r) => r,
            Err(_) => {
                return Err(McpPoolError::Timeout {
                    id,
                    timeout_ms: client.timeout.as_millis(),
                    stderr: stderr_tail_stdio(client).await,
                });
            },
        };
        let Some(next) = received else {
            return Err(McpPoolError::Closed {
                id,
                stderr: stderr_tail_stdio(client).await,
            });
        };
        let response = next?;

        let Some(actual_id) = response.id else {
            continue; // notification — skip
        };
        if actual_id != id {
            return Err(McpPoolError::MismatchedResponse {
                expected: id,
                actual: Some(actual_id),
                stderr: stderr_tail_stdio(client).await,
            });
        }
        if let Some(error) = response.error {
            return Err(McpPoolError::Rpc {
                code: error.code,
                message: error.message,
                stderr: stderr_tail_stdio(client).await,
            });
        }
        return Ok(response.result.unwrap_or(Value::Null));
    }
}

async fn stderr_tail_stdio(client: &StdioPooledClient) -> String {
    client.stderr_buffer.lock().await.as_string()
}

// ─── Stdio I/O helpers ───────────────────────────────────────────────────

async fn read_stdout(
    stdout: tokio::process::ChildStdout,
    tx: mpsc::Sender<Result<JsonRpcResponse, McpPoolError>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let parsed = serde_json::from_str::<JsonRpcResponse>(&line).map_err(|source| {
                    McpPoolError::ParseResponse {
                        line: line.clone(),
                        source,
                    }
                });
                if tx.send(parsed).await.is_err() {
                    return;
                }
            },
            Ok(None) => return,
            Err(error) => {
                let _ = tx.send(Err(McpPoolError::Stdout(error))).await;
                return;
            },
        }
    }
}

async fn drain_stderr(stderr: tokio::process::ChildStderr, tail: Arc<AsyncMutex<TailBuffer>>) {
    use tokio::io::AsyncReadExt;
    let mut stderr = stderr;
    let mut buf = [0u8; 4096];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) => return,
            Ok(n) => tail.lock().await.push(&buf[..n]),
            Err(error) => {
                tail.lock()
                    .await
                    .push(format!("\n[stderr read error: {error}]").as_bytes());
                return;
            },
        }
    }
}

struct TailBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl TailBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() > self.limit {
            let overflow = self.bytes.len() - self.limit;
            self.bytes.drain(..overflow);
        }
    }

    fn as_string(&self) -> String {
        String::from_utf8_lossy(&self.bytes).trim().to_string()
    }
}

#[cfg(windows)]
fn hide_command_window(command: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_command_window(_: &mut Command) {}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        process::Command as StdCommand,
    };

    use serde_json::json;
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Mutex,
    };

    use super::*;
    use crate::config::McpServerTransport;

    #[tokio::test]
    async fn concurrent_workspace_refreshes_share_one_initialization_attempt() {
        for fail_initialize in [false, true] {
            let server = fake_stdio_server_with_env(BTreeMap::from([(
                "ASTRCODE_FAKE_MCP_EXIT_ON_INITIALIZE".into(),
                if fail_initialize { "1" } else { "0" }.into(),
            )]));
            let shared = crate::McpShared::new(McpProcessPool::new(Duration::from_secs(5)));
            let mut config = crate::config::McpConfig {
                servers: vec![server.config.clone()],
                diagnostics: Vec::new(),
                fingerprint: 1,
            };
            tokio::join!(
                shared.refresh_if_stale("/workspace", || config.clone()),
                shared.refresh_if_stale("/workspace", || config.clone()),
            );
            assert_eq!(
                fs::read_to_string(&server.marker).unwrap().lines().count(),
                1,
                "concurrent refreshes should share one failed or successful attempt"
            );
            shared
                .refresh_if_stale("/workspace", || config.clone())
                .await;
            let entry = shared.get_entry("/workspace").unwrap();
            assert_eq!(
                entry.candidates.is_empty(),
                fail_initialize,
                "{:?}",
                entry.diagnostics
            );
            assert_eq!(entry.diagnostics.is_empty(), !fail_initialize);
            if !fail_initialize {
                assert_eq!(
                    entry.tool_lookup.get("mcp__fake__echo"),
                    Some(&(server.config.clone(), "echo".into()))
                );
            }
            assert_eq!(
                fs::read_to_string(&server.marker).unwrap().lines().count(),
                if fail_initialize { 2 } else { 1 }
            );

            config.fingerprint = 2;
            shared
                .refresh_if_stale("/workspace", || config.clone())
                .await;
            assert_eq!(
                shared.get_entry("/workspace").unwrap().config_fingerprint,
                2
            );
            assert_eq!(
                fs::read_to_string(&server.marker).unwrap().lines().count(),
                if fail_initialize { 3 } else { 1 }
            );
            if !fail_initialize {
                let mut alias = server.config.clone();
                alias.name = "FAKE".into();
                config.servers.push(alias);
                config.fingerprint = 3;
                shared
                    .refresh_if_stale("/workspace", || config.clone())
                    .await;
                let entry = shared.get_entry("/workspace").unwrap();
                assert_eq!(entry.candidates.len(), 1);
                assert_eq!(entry.diagnostics.len(), 1);
                assert_eq!(
                    entry.tool_lookup.get("mcp__fake__echo"),
                    Some(&(server.config.clone(), "echo".into()))
                );
            }
            shared.pool.shutdown().await;
        }
    }

    #[tokio::test]
    async fn reuses_prewarmed_stdio_process_and_recovers_after_exit() {
        let server = fake_stdio_server();
        let pool = McpProcessPool::new(Duration::from_secs(5));

        pool.ensure_pooled(&server.config).await.unwrap();
        let tools = pool.list_tools(&server.config).await.unwrap();
        let result = pool
            .call_tool(&server.config, "echo", json!({"text": "hello"}))
            .await
            .unwrap();

        assert_eq!(tools[0].name, "echo");
        assert_eq!(protocol::render_call_content(&result), "called");
        assert_eq!(
            fs::read_to_string(&server.marker).unwrap().lines().count(),
            1
        );
        assert!(pool.health().await.is_ok());

        let entry = {
            let pool = pool.pool.lock().await;
            pool.get(&ServerId::from_config(&server.config))
                .cloned()
                .unwrap()
        };
        let PooledClient::Stdio(client) = entry.as_ref() else {
            panic!("expected stdio MCP client");
        };
        let child = client.child.lock().unwrap().take().unwrap();
        drop(entry);
        let mut child = child;
        child.kill().await.unwrap();
        child.wait().await.unwrap();

        assert!(pool.health().await.is_err());
        assert_eq!(
            pool.list_tools(&server.config).await.unwrap()[0].name,
            "echo"
        );
        assert!(pool.health().await.is_ok());
        assert_eq!(
            fs::read_to_string(&server.marker).unwrap().lines().count(),
            2
        );
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn reuses_http_session_after_prewarm() {
        let server = TestHttpServer::start(vec![
            TestResponse::initialize("session-1"),
            TestResponse::accepted(),
            TestResponse::tool_list(2),
            TestResponse::tool_list(3),
            TestResponse::json(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "result": {
                    "content": [{"type": "text", "text": "called"}],
                    "isError": false
                }
            })),
        ])
        .await;
        let config = http_server_config(&server);
        let pool = McpProcessPool::new(Duration::from_secs(5));

        pool.ensure_pooled(&config).await.unwrap();
        assert!(pool.health().await.is_ok());
        assert_eq!(pool.list_tools(&config).await.unwrap()[0].name, "echo");
        assert_eq!(
            protocol::render_call_content(
                &pool.call_tool(&config, "echo", json!({})).await.unwrap()
            ),
            "called"
        );

        let requests = server.requests().await;
        assert_eq!(requests.len(), 5);
        assert!(requests[0].body.contains("\"method\":\"initialize\""));
        assert!(requests[1].body.contains("\"notifications/initialized\""));
        assert!(requests[2].body.contains("\"method\":\"tools/list\""));
        assert!(requests[3].body.contains("\"method\":\"tools/list\""));
        assert!(requests[4].body.contains("\"method\":\"tools/call\""));
        for request in &requests[1..] {
            assert_eq!(
                request.headers.get("mcp-session-id").map(String::as_str),
                Some("session-1")
            );
        }
    }

    #[tokio::test]
    async fn reconnects_http_session_after_expired_response() {
        let server = TestHttpServer::start(vec![
            TestResponse::initialize("session-1"),
            TestResponse::accepted(),
            TestResponse::status(reqwest::StatusCode::NOT_FOUND, "expired"),
            TestResponse::initialize("session-2"),
            TestResponse::accepted(),
            TestResponse::tool_list(2),
        ])
        .await;
        let config = http_server_config(&server);
        let pool = McpProcessPool::new(Duration::from_secs(5));

        pool.ensure_pooled(&config).await.unwrap();
        assert_eq!(pool.list_tools(&config).await.unwrap()[0].name, "echo");

        let requests = server.requests().await;
        assert_eq!(requests.len(), 6);
        assert!(requests[2].body.contains("\"method\":\"tools/list\""));
        assert_eq!(
            requests[2]
                .headers
                .get("mcp-session-id")
                .map(String::as_str),
            Some("session-1")
        );
        assert!(requests[3].body.contains("\"method\":\"initialize\""));
        assert!(requests[5].body.contains("\"method\":\"tools/list\""));
        assert_eq!(
            requests[5]
                .headers
                .get("mcp-session-id")
                .map(String::as_str),
            Some("session-2")
        );
    }

    #[tokio::test]
    async fn recovers_after_stdio_process_exits_during_call() {
        let server = fake_stdio_server_with_env(BTreeMap::from([(
            "ASTRCODE_FAKE_MCP_EXIT_ON_CALL".into(),
            "1".into(),
        )]));
        let pool = McpProcessPool::new(Duration::from_secs(5));

        pool.ensure_pooled(&server.config).await.unwrap();
        let error = pool
            .call_tool(&server.config, "echo", json!({"text": "hello"}))
            .await
            .expect_err("server exits before call response");
        assert!(matches!(error, McpPoolError::Closed { .. }));

        assert_eq!(
            pool.list_tools(&server.config).await.unwrap()[0].name,
            "echo"
        );
        assert_eq!(
            fs::read_to_string(&server.marker).unwrap().lines().count(),
            2
        );
        pool.shutdown().await;
    }

    struct FakeStdioServer {
        _temp: TempDir,
        marker: PathBuf,
        config: McpServerConfig,
    }

    struct TestHttpServer {
        addr: std::net::SocketAddr,
        requests: Arc<Mutex<Vec<TestRequest>>>,
    }

    impl TestHttpServer {
        async fn start(responses: Vec<TestResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let server_requests = Arc::clone(&requests);
            tokio::spawn(async move {
                for response in responses {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    server_requests
                        .lock()
                        .await
                        .push(read_request(&mut socket).await);
                    socket
                        .write_all(response.as_http().as_bytes())
                        .await
                        .unwrap();
                }
            });
            Self { addr, requests }
        }

        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }

        async fn requests(&self) -> Vec<TestRequest> {
            self.requests.lock().await.clone()
        }
    }

    fn http_server_config(server: &TestHttpServer) -> McpServerConfig {
        McpServerConfig {
            name: "http-fake".into(),
            transport: McpServerTransport::Http {
                url: server.url(),
                headers: BTreeMap::new(),
            },
        }
    }

    #[derive(Clone)]
    struct TestRequest {
        headers: BTreeMap<String, String>,
        body: String,
    }

    struct TestResponse {
        status: reqwest::StatusCode,
        headers: BTreeMap<String, String>,
        body: String,
    }

    impl TestResponse {
        fn initialize(session_id: &str) -> Self {
            Self::json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"protocolVersion": "2025-06-18"}
            }))
            .header("Mcp-Session-Id", session_id)
        }

        fn tool_list(id: u64) -> Self {
            Self::json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [{"name": "echo"}]}
            }))
        }

        fn json(body: Value) -> Self {
            Self {
                status: reqwest::StatusCode::OK,
                headers: BTreeMap::from([("Content-Type".into(), "application/json".into())]),
                body: body.to_string(),
            }
        }

        fn accepted() -> Self {
            Self {
                status: reqwest::StatusCode::ACCEPTED,
                headers: BTreeMap::new(),
                body: String::new(),
            }
        }

        fn status(status: reqwest::StatusCode, body: &str) -> Self {
            Self {
                status,
                headers: BTreeMap::new(),
                body: body.into(),
            }
        }

        fn header(mut self, key: &str, value: &str) -> Self {
            self.headers.insert(key.into(), value.into());
            self
        }

        fn as_http(&self) -> String {
            let reason = self.status.canonical_reason().unwrap_or("");
            let mut output = format!(
                "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                self.status.as_u16(),
                self.body.len()
            );
            for (key, value) in &self.headers {
                output.push_str(&format!("{key}: {value}\r\n"));
            }
            output.push_str("\r\n");
            output.push_str(&self.body);
            output
        }
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> TestRequest {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            bytes.extend_from_slice(&buffer[..count]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let header_end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let headers = String::from_utf8_lossy(&bytes[..header_end])
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_string()))
            .collect::<BTreeMap<_, _>>();
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        while bytes.len() - header_end < content_length {
            let count = socket.read(&mut buffer).await.unwrap();
            bytes.extend_from_slice(&buffer[..count]);
        }

        TestRequest {
            headers,
            body: String::from_utf8_lossy(&bytes[header_end..header_end + content_length])
                .to_string(),
        }
    }

    fn fake_stdio_server() -> FakeStdioServer {
        fake_stdio_server_with_env(BTreeMap::new())
    }

    fn fake_stdio_server_with_env(extra_env: BTreeMap<String, String>) -> FakeStdioServer {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("fake_mcp_server.rs");
        fs::write(&source, FAKE_SERVER_SOURCE).unwrap();
        let exe = temp.path().join(exe_name("fake_mcp_server"));
        compile_fake_server(&source, &exe);
        let marker = temp.path().join("initializes.txt");
        let mut env = BTreeMap::from([(
            "ASTRCODE_FAKE_MCP_MARKER".into(),
            marker.to_string_lossy().to_string(),
        )]);
        env.extend(extra_env);
        FakeStdioServer {
            config: McpServerConfig {
                name: "fake".into(),
                transport: McpServerTransport::Stdio {
                    command: exe.to_string_lossy().to_string(),
                    args: Vec::new(),
                    env,
                    cwd: None,
                },
            },
            marker,
            _temp: temp,
        }
    }

    fn compile_fake_server(source: &Path, exe: &Path) {
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let output = StdCommand::new(rustc)
            .arg(source)
            .arg("-o")
            .arg(exe)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "compile fake MCP server\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn exe_name(stem: &str) -> PathBuf {
        let mut name = PathBuf::from(stem);
        if cfg!(windows) {
            name.set_extension("exe");
        }
        name
    }

    const FAKE_SERVER_SOURCE: &str = r#"
use std::{
    fs::OpenOptions,
    io::{self, BufRead, Write},
    process,
};

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        let id = request_id(&line);
        if line.contains("\"method\":\"initialize\"") {
            let marker = std::env::var("ASTRCODE_FAKE_MCP_MARKER").unwrap();
            writeln!(
                OpenOptions::new().create(true).append(true).open(marker).unwrap(),
                "initialized"
            ).unwrap();
            if std::env::var("ASTRCODE_FAKE_MCP_EXIT_ON_INITIALIZE").ok().as_deref() == Some("1") {
                process::exit(0);
            }
            writeln!(
                stdout,
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"protocolVersion\":\"2025-06-18\"}}}}",
                id
            ).unwrap();
        } else if line.contains("\"method\":\"tools/list\"") {
            writeln!(
                stdout,
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"tools\":[{{\"name\":\"echo\"}}]}}}}",
                id
            ).unwrap();
        } else if line.contains("\"method\":\"tools/call\"") {
            if std::env::var("ASTRCODE_FAKE_MCP_EXIT_ON_CALL").ok().as_deref() == Some("1") {
                process::exit(0);
            }
            writeln!(
                stdout,
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"called\"}}],\"isError\":false}}}}",
                id
            ).unwrap();
        }
        stdout.flush().unwrap();
    }
}

fn request_id(line: &str) -> u64 {
    let Some(start) = line.find("\"id\":") else {
        return 0;
    };
    line[start + 5..]
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}
"#;
}
