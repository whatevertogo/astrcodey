//! Session-scoped LSP stdio client pool backed by `HostProcessLifetime::Session`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext},
    host::{
        HOST_PROCESS_MAX_WAIT_MS, HostProcessLifetime, HostProcessReadRequest,
        HostProcessStartRequest, HostProcessTargetRequest, HostWorkspaceReadOutput,
        HostWorkspaceReadRequest,
    },
    hostpaths::resolve_path,
};
use serde_json::{Value, json};

use crate::{
    framing::{LspFrameBuffer, encode_frame},
    servers::{ResolvedServer, path_to_file_uri},
};

const INITIALIZE_TIMEOUT_MS: u64 = 20_000;
const REQUEST_TIMEOUT_MS: u64 = 15_000;
const PULL_DIAGNOSTICS_TIMEOUT_MS: u64 = 4_000;
const DIAGNOSTICS_SETTLE_MS: u64 = 1_500;
const POLL_SLICE_MS: u64 = 100;
const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;

#[derive(Clone, Copy)]
struct LspTimeouts {
    initialize_ms: u64,
    request_ms: u64,
    pull_diagnostics_ms: u64,
    diagnostics_settle_ms: u64,
    poll_slice_ms: u64,
}

impl Default for LspTimeouts {
    fn default() -> Self {
        Self {
            initialize_ms: INITIALIZE_TIMEOUT_MS,
            request_ms: REQUEST_TIMEOUT_MS,
            pull_diagnostics_ms: PULL_DIAGNOSTICS_TIMEOUT_MS,
            diagnostics_settle_ms: DIAGNOSTICS_SETTLE_MS,
            poll_slice_ms: POLL_SLICE_MS,
        }
    }
}

#[derive(Clone, Copy)]
struct RequestBudget {
    timeout_ms: u64,
    poll_slice_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LspServerKey {
    session_id: String,
    workspace_root: String,
    command: String,
    args: Vec<String>,
}

type SharedServerState = Arc<tokio::sync::Mutex<LspServerState>>;

#[derive(Default)]
pub(crate) struct LspServerPool {
    servers: Mutex<HashMap<LspServerKey, SharedServerState>>,
    timeouts: LspTimeouts,
}

struct LspServerState {
    process_id: Option<String>,
    initialized: bool,
    next_request_id: i64,
    buffer: LspFrameBuffer,
    last_stderr: String,
    opened_docs: HashMap<String, OpenedDocument>,
    diagnostics_by_uri: HashMap<String, Vec<Value>>,
}

struct OpenedDocument {
    version: i64,
    content: String,
}

enum LspRpcOutcome {
    Ok(Value),
    RpcError { code: Option<i64>, message: String },
}

impl Default for LspServerState {
    fn default() -> Self {
        Self {
            process_id: None,
            initialized: false,
            next_request_id: 1,
            buffer: LspFrameBuffer::default(),
            last_stderr: String::new(),
            opened_docs: HashMap::new(),
            diagnostics_by_uri: HashMap::new(),
        }
    }
}

impl LspServerState {
    fn reset(&mut self) {
        self.process_id = None;
        self.initialized = false;
        self.buffer.clear();
        self.last_stderr.clear();
        self.opened_docs.clear();
        self.diagnostics_by_uri.clear();
    }
}

impl LspServerPool {
    #[cfg(test)]
    fn with_timeouts(timeouts: LspTimeouts) -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            timeouts,
        }
    }

    fn entry(
        &self,
        session_id: &str,
        workspace_root: &str,
        server: &ResolvedServer,
    ) -> Arc<tokio::sync::Mutex<LspServerState>> {
        let key = LspServerKey {
            session_id: session_id.to_owned(),
            workspace_root: workspace_root.to_owned(),
            command: server.command.clone(),
            args: server.args.clone(),
        };
        let mut guard = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(LspServerState::default()))),
        )
    }

    pub(crate) fn forget_session(&self, session_id: &str) {
        let mut guard = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|key, _| key.session_id != session_id);
    }

    pub(crate) fn invalidate_all(&self) {
        let mut guard = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
    }

    async fn lock_initialized(
        &self,
        ctx: &ToolContext,
        server: &ResolvedServer,
    ) -> Result<(tokio::sync::OwnedMutexGuard<LspServerState>, String), ExtensionError> {
        let workspace_root = ctx.working_dir().to_string_lossy().into_owned();
        let entry = self.entry(ctx.session_id().as_str(), &workspace_root, server);
        let mut state = entry.lock_owned().await;
        ensure_initialized(ctx, &mut state, server, ctx.working_dir(), self.timeouts).await?;
        let process_id = state.process_id.clone().ok_or_else(|| {
            ExtensionError::Internal(
                "LSP server process handle disappeared after initialization".into(),
            )
        })?;
        Ok((state, process_id))
    }

    /// Sends one LSP request (syncing `target_path` first if provided) and returns the JSON
    /// `result`.
    pub(crate) async fn request(
        &self,
        ctx: &ToolContext,
        server: &ResolvedServer,
        target_path: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, ExtensionError> {
        let (mut state, process_id) = self.lock_initialized(ctx, server).await?;

        if let Some(rel_path) = target_path {
            sync_document(ctx, &mut state, &server.language_id, rel_path).await?;
        }

        match send_request_and_wait_rpc(
            ctx,
            &mut state,
            &process_id,
            method,
            params,
            RequestBudget {
                timeout_ms: self.timeouts.request_ms,
                poll_slice_ms: self.timeouts.poll_slice_ms,
            },
        )
        .await?
        {
            LspRpcOutcome::Ok(result) => Ok(result),
            LspRpcOutcome::RpcError { message, .. } => {
                Err(ExtensionError::Internal(format!("LSP error: {message}")))
            },
        }
    }

    /// Syncs `target_path` and returns the latest LSP diagnostics (via pull
    /// `textDocument/diagnostic` when supported, falling back to cached
    /// `textDocument/publishDiagnostics`).
    pub(crate) async fn diagnostics(
        &self,
        ctx: &ToolContext,
        server: &ResolvedServer,
        target_path: &str,
    ) -> Result<Vec<Value>, ExtensionError> {
        let (mut state, process_id) = self.lock_initialized(ctx, server).await?;

        let uri = sync_document(ctx, &mut state, &server.language_id, target_path).await?;

        // Try LSP 3.17 pull diagnostics first; fall back to push cache ONLY on MethodNotFound
        // (-32601) or non-full reports. Fatal transport/process errors propagate immediately.
        match send_request_and_wait_rpc(
            ctx,
            &mut state,
            &process_id,
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
            RequestBudget {
                timeout_ms: self.timeouts.pull_diagnostics_ms,
                poll_slice_ms: self.timeouts.poll_slice_ms,
            },
        )
        .await?
        {
            LspRpcOutcome::Ok(pull) => {
                if let Some(items) = pull.get("items").and_then(Value::as_array) {
                    return Ok(items.clone());
                }
            },
            LspRpcOutcome::RpcError { code, message } => {
                if code != Some(JSON_RPC_METHOD_NOT_FOUND) {
                    return Err(ExtensionError::Internal(format!("LSP error: {message}")));
                }
            },
        }

        // Pump notifications briefly so push diagnostics published after didOpen/didChange arrive.
        let deadline = Instant::now() + Duration::from_millis(self.timeouts.diagnostics_settle_ms);
        loop {
            drain_notifications(ctx, &mut state, &process_id).await?;
            if state.diagnostics_by_uri.contains_key(&uri) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            let still_running =
                read_into_buffer(ctx, &mut state, &process_id, self.timeouts.poll_slice_ms).await?;
            drain_notifications(ctx, &mut state, &process_id).await?;
            if state.diagnostics_by_uri.contains_key(&uri) {
                break;
            }
            if !still_running {
                let stderr_tail = state.last_stderr.trim().to_owned();
                state.reset();
                let detail = if stderr_tail.is_empty() {
                    "LSP server exited while waiting for diagnostics".to_owned()
                } else {
                    format!("LSP server exited while waiting for diagnostics: {stderr_tail}")
                };
                return Err(ExtensionError::Internal(detail));
            }
        }
        Ok(state
            .diagnostics_by_uri
            .get(&uri)
            .cloned()
            .unwrap_or_default())
    }
}

async fn ensure_initialized(
    ctx: &ToolContext,
    state: &mut LspServerState,
    server: &ResolvedServer,
    workspace_root: &Path,
    timeouts: LspTimeouts,
) -> Result<(), ExtensionError> {
    let process = ctx.host().process()?;
    if let Some(existing_id) = state.process_id.clone() {
        let alive = process
            .read(HostProcessReadRequest {
                id: existing_id,
                wait_ms: Some(0),
            })
            .await
            .is_ok_and(|out| {
                if out.dropped_bytes > 0 {
                    // Framing stream was truncated by host buffer cap; restart cleanly.
                    return false;
                }
                if !out.stdout.is_empty() {
                    state.buffer.push_str(&out.stdout);
                }
                out.state.is_running()
            });
        if alive && state.initialized {
            return Ok(());
        }
        if let Some(dead_id) = state.process_id.take() {
            let _ = process.kill(HostProcessTargetRequest { id: dead_id }).await;
        }
        state.reset();
    }

    let mut start_req = HostProcessStartRequest::new(server.command.clone());
    start_req.args = server.args.clone();
    start_req.cwd = Some(workspace_root.to_string_lossy().into_owned());
    start_req.lifetime = HostProcessLifetime::Session;
    start_req.timeout_ms = None;

    let handle = process.start(start_req).await?;
    let process_id = handle.id;
    state.process_id = Some(process_id.clone());

    let root_uri = path_to_file_uri(workspace_root);
    let root_name = workspace_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let init_params = json!({
        "processId": std::process::id(),
        "clientInfo": {
            "name": "astrcode-lsp",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "rootUri": root_uri,
        "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
        "capabilities": {
            "textDocument": {
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "definition": { "linkSupport": true },
                "references": {},
                "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                "publishDiagnostics": { "relatedInformation": true },
                "diagnostic": {},
            },
            "workspace": {
                "symbol": {},
                "workspaceFolders": true,
            }
        }
    });

    let init_outcome = send_request_and_wait_rpc(
        ctx,
        state,
        &process_id,
        "initialize",
        init_params,
        RequestBudget {
            timeout_ms: timeouts.initialize_ms,
            poll_slice_ms: timeouts.poll_slice_ms,
        },
    )
    .await;
    match init_outcome {
        Ok(LspRpcOutcome::Ok(_)) => {},
        Ok(LspRpcOutcome::RpcError { message, .. }) => {
            let _ = process
                .kill(HostProcessTargetRequest { id: process_id })
                .await;
            state.reset();
            return Err(ExtensionError::Internal(format!("LSP error: {message}")));
        },
        Err(error) => {
            let _ = process
                .kill(HostProcessTargetRequest { id: process_id })
                .await;
            state.reset();
            return Err(error);
        },
    }

    if let Err(error) = send_notification(ctx, &process_id, "initialized", json!({})).await {
        let _ = process
            .kill(HostProcessTargetRequest { id: process_id })
            .await;
        state.reset();
        return Err(error);
    }
    state.initialized = true;
    Ok(())
}

async fn sync_document(
    ctx: &ToolContext,
    state: &mut LspServerState,
    language_id: &str,
    relative_path: &str,
) -> Result<String, ExtensionError> {
    let output = ctx
        .host()
        .workspace()?
        .read(HostWorkspaceReadRequest::new(relative_path))
        .await?;
    let content = match output {
        HostWorkspaceReadOutput::Text { content, .. } => content,
        _ => {
            return Err(ExtensionError::invalid_input(
                format!("LSP target `{relative_path}` is not a UTF-8 text file"),
                Some("pass a source code file path inside the workspace".into()),
            ));
        },
    };
    let abs_path: PathBuf = resolve_path(ctx.working_dir(), Path::new(relative_path));
    let uri = path_to_file_uri(&abs_path);
    let Some(process_id) = state.process_id.clone() else {
        return Err(ExtensionError::Internal("LSP server is not running".into()));
    };

    let existing_version = match state.opened_docs.get(&uri) {
        Some(doc) if doc.content == content => return Ok(uri),
        Some(doc) => Some(doc.version),
        None => None,
    };

    // Update `opened_docs` and invalidate cached diagnostics ONLY AFTER `send_notification`
    // succeeds so a failed write never leaves local tracking ahead of the language server.
    if let Some(prev_version) = existing_version {
        let next_version = prev_version + 1;
        send_notification(
            ctx,
            &process_id,
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": next_version },
                "contentChanges": [{ "text": content }]
            }),
        )
        .await?;
        if let Some(doc) = state.opened_docs.get_mut(&uri) {
            doc.version = next_version;
            doc.content = content;
        }
        state.diagnostics_by_uri.remove(&uri);
    } else {
        send_notification(
            ctx,
            &process_id,
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": content,
                }
            }),
        )
        .await?;
        state.opened_docs.insert(
            uri.clone(),
            OpenedDocument {
                version: 1,
                content,
            },
        );
        state.diagnostics_by_uri.remove(&uri);
    }
    Ok(uri)
}

async fn send_notification(
    ctx: &ToolContext,
    process_id: &str,
    method: &str,
    params: Value,
) -> Result<(), ExtensionError> {
    let payload = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    let wire =
        encode_frame(&payload).map_err(|error| ExtensionError::Internal(error.to_string()))?;
    ctx.host()
        .process()?
        .write(process_id.to_owned(), wire)
        .await?;
    Ok(())
}

async fn send_request_and_wait_rpc(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
    method: &str,
    params: Value,
    budget: RequestBudget,
) -> Result<LspRpcOutcome, ExtensionError> {
    let request_id = state.next_request_id;
    state.next_request_id += 1;
    let payload = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": method,
        "params": params,
    });
    let wire =
        encode_frame(&payload).map_err(|error| ExtensionError::Internal(error.to_string()))?;
    if let Err(error) = ctx
        .host()
        .process()?
        .write(process_id.to_owned(), wire)
        .await
    {
        let _ = ctx
            .host()
            .process()?
            .kill(HostProcessTargetRequest {
                id: process_id.to_owned(),
            })
            .await;
        state.reset();
        return Err(error.into());
    }

    let deadline = Instant::now() + Duration::from_millis(budget.timeout_ms);
    loop {
        if let Some(outcome) = drain_for_response(ctx, state, process_id, request_id).await? {
            return Ok(outcome);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = send_notification(
                ctx,
                process_id,
                "$/cancelRequest",
                json!({ "id": request_id }),
            )
            .await;
            let _ = ctx
                .host()
                .process()?
                .kill(HostProcessTargetRequest {
                    id: process_id.to_owned(),
                })
                .await;
            state.reset();
            return Err(ExtensionError::Internal(format!(
                "LSP request `{method}` timed out after {}ms",
                budget.timeout_ms
            )));
        }
        let remaining = deadline.saturating_duration_since(now).as_millis();
        let wait_ms = remaining
            .max(1)
            .min(u128::from(budget.poll_slice_ms))
            .min(u128::from(HOST_PROCESS_MAX_WAIT_MS)) as u64;
        let still_running = match read_into_buffer(ctx, state, process_id, wait_ms).await {
            Ok(running) => running,
            Err(error) => {
                state.reset();
                return Err(error);
            },
        };
        if !still_running {
            // Drain any final buffered frames before declaring unexpected exit.
            if let Some(outcome) = drain_for_response(ctx, state, process_id, request_id).await? {
                return Ok(outcome);
            }
            let stderr_tail = state.last_stderr.trim().to_owned();
            state.reset();
            let detail = if stderr_tail.is_empty() {
                format!("LSP server exited while handling `{method}`")
            } else {
                format!("LSP server exited while handling `{method}`: {stderr_tail}")
            };
            return Err(ExtensionError::Internal(detail));
        }
    }
}

async fn drain_for_response(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
    request_id: i64,
) -> Result<Option<LspRpcOutcome>, ExtensionError> {
    while let Some(message) = match state.buffer.pop_message() {
        Ok(message) => message,
        Err(error) => {
            let _ = ctx
                .host()
                .process()?
                .kill(HostProcessTargetRequest {
                    id: process_id.to_owned(),
                })
                .await;
            state.reset();
            return Err(ExtensionError::Internal(error));
        },
    } {
        if let Some(outcome) =
            handle_incoming_message(ctx, state, process_id, request_id, message).await?
        {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}

async fn read_into_buffer(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
    wait_ms: u64,
) -> Result<bool, ExtensionError> {
    let read = ctx
        .host()
        .process()?
        .read(HostProcessReadRequest {
            id: process_id.to_owned(),
            wait_ms: Some(wait_ms),
        })
        .await?;
    if read.dropped_bytes > 0 {
        // Host IncrementalOutput omits middle bytes above 1 MiB, which permanently desyncs
        // Content-Length framing; kill and reset so the next call restarts cleanly.
        let _ = ctx
            .host()
            .process()?
            .kill(HostProcessTargetRequest {
                id: process_id.to_owned(),
            })
            .await;
        state.reset();
        return Err(ExtensionError::Internal(format!(
            "LSP stdout dropped {} bytes; reset language server to recover framing",
            read.dropped_bytes
        )));
    }
    if !read.stdout.is_empty() {
        state.buffer.push_str(&read.stdout);
    }
    if !read.stderr.is_empty() {
        state.last_stderr.push_str(&read.stderr);
        if state.last_stderr.len() > 2048 {
            let mut cut = state.last_stderr.len() - 2048;
            while !state.last_stderr.is_char_boundary(cut) {
                cut += 1;
            }
            state.last_stderr.drain(..cut);
        }
    }
    Ok(read.state.is_running())
}

async fn drain_notifications(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
) -> Result<(), ExtensionError> {
    while let Some(message) = match state.buffer.pop_message() {
        Ok(message) => message,
        Err(error) => {
            let _ = ctx
                .host()
                .process()?
                .kill(HostProcessTargetRequest {
                    id: process_id.to_owned(),
                })
                .await;
            state.reset();
            return Err(ExtensionError::Internal(error));
        },
    } {
        let _ = handle_incoming_message(ctx, state, process_id, -1, message).await?;
    }
    Ok(())
}

async fn handle_incoming_message(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
    expected_id: i64,
    message: Value,
) -> Result<Option<LspRpcOutcome>, ExtensionError> {
    let has_method = message.get("method").and_then(Value::as_str);
    let msg_id = message.get("id");

    // 1. Server-initiated request: reply per LSP spec so servers never deadlock or reject schema.
    if let (Some(method), Some(id)) = (has_method, msg_id) {
        let result = if method == "workspace/configuration" {
            let count = message
                .get("params")
                .and_then(|params| params.get("items"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Value::Array(vec![Value::Null; count])
        } else {
            Value::Null
        };
        let reply = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        if let Ok(wire) = encode_frame(&reply) {
            let _ = ctx
                .host()
                .process()?
                .write(process_id.to_owned(), wire)
                .await;
        }
        return Ok(None);
    }

    // 2. Server notification (cache diagnostics).
    if let Some(method) = has_method {
        if method == "textDocument/publishDiagnostics"
            && let Some(params) = message.get("params")
            && let Some(uri) = params.get("uri").and_then(Value::as_str)
            && let Some(diags) = params.get("diagnostics").and_then(Value::as_array)
        {
            state
                .diagnostics_by_uri
                .insert(uri.to_owned(), diags.clone());
        }
        return Ok(None);
    }

    // 3. Response to one of our requests.
    if msg_id.and_then(Value::as_i64) == Some(expected_id) {
        if let Some(error) = message.get("error") {
            let code = error.get("code").and_then(Value::as_i64);
            let err_msg = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("LSP server returned an error")
                .to_owned();
            return Ok(Some(LspRpcOutcome::RpcError {
                code,
                message: err_msg,
            }));
        }
        let result = message.get("result").cloned().unwrap_or(Value::Null);
        return Ok(Some(LspRpcOutcome::Ok(result)));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use astrcode_extension_sdk::{
        WireErrorCode,
        extension::ExtensionCapability,
        host::{
            HostError, HostOperation, HostProcessHandleOutput, HostProcessInputAction,
            HostProcessInputRequest, HostProcessReadOutput, HostProcessState,
            internal::{HostInvoker, HostScope, extension_host},
        },
        testing::ToolContextBuilder,
    };

    use super::*;

    type HandlerFn = Box<dyn FnMut(&mut MockLspState, Value) + Send>;

    struct MockLspState {
        next_pid: usize,
        started_commands: Vec<(String, Vec<String>)>,
        killed_ids: Vec<String>,
        received_messages: Vec<Value>,
        inbound_buffer: LspFrameBuffer,
        stdout_queue: VecDeque<HostProcessReadOutput>,
        files: HashMap<String, String>,
        running: bool,
        fail_next_write_for_method: Option<String>,
        on_client_message: HandlerFn,
    }

    impl MockLspState {
        fn new(on_client_message: impl FnMut(&mut MockLspState, Value) + Send + 'static) -> Self {
            Self {
                next_pid: 0,
                started_commands: Vec::new(),
                killed_ids: Vec::new(),
                received_messages: Vec::new(),
                inbound_buffer: LspFrameBuffer::default(),
                stdout_queue: VecDeque::new(),
                files: HashMap::new(),
                running: true,
                fail_next_write_for_method: None,
                on_client_message: Box::new(on_client_message),
            }
        }

        fn push_server_message(&mut self, msg: &Value) {
            let wire = encode_frame(msg).unwrap();
            self.stdout_queue.push_back(HostProcessReadOutput {
                id: format!("lsp-{}", self.next_pid),
                stdout: wire.clone(),
                stderr: String::new(),
                combined: wire,
                dropped_bytes: 0,
                state: HostProcessState::Running {},
            });
        }

        fn push_raw_read(&mut self, out: HostProcessReadOutput) {
            self.stdout_queue.push_back(out);
        }
    }

    struct MockLspHost {
        state: Mutex<MockLspState>,
    }

    impl MockLspHost {
        fn new(state: MockLspState) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(state),
            })
        }

        fn tool_context(self: &Arc<Self>, working_dir: &str) -> ToolContext {
            let host = extension_host(
                Arc::clone(self) as Arc<dyn HostInvoker>,
                HostScope::new(
                    [
                        ExtensionCapability::WorkspaceRead,
                        ExtensionCapability::ProcessSpawn,
                    ],
                    [
                        HostOperation::WorkspaceRead,
                        HostOperation::ProcessSpawn,
                        HostOperation::ProcessStart,
                        HostOperation::ProcessRead,
                        HostOperation::ProcessInput,
                        HostOperation::ProcessKill,
                    ],
                    true,
                    true,
                ),
            );
            ToolContextBuilder::new("astrcode-lsp", "lsp")
                .session("sess-1", working_dir, None)
                .host(host)
                .build()
        }
    }

    #[async_trait::async_trait]
    impl HostInvoker for MockLspHost {
        async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
            let mut state = self.state.lock().unwrap();
            match operation {
                HostOperation::WorkspaceRead => {
                    let req: HostWorkspaceReadRequest = serde_json::from_value(input).unwrap();
                    let content =
                        state.files.get(&req.path).cloned().ok_or_else(|| {
                            HostError::new(WireErrorCode::ReadFailed, "missing file")
                        })?;
                    let lines = content.lines().count();
                    let bytes = content.len();
                    Ok(serde_json::to_value(HostWorkspaceReadOutput::Text {
                        content,
                        bytes,
                        total_lines: lines,
                        line_offset: 0,
                        returned_lines: lines,
                        has_more_lines: false,
                    })
                    .unwrap())
                },
                HostOperation::ProcessStart => {
                    let req: HostProcessStartRequest = serde_json::from_value(input).unwrap();
                    state.next_pid += 1;
                    let id = format!("lsp-{}", state.next_pid);
                    state.started_commands.push((req.command, req.args));
                    state.running = true;
                    state.inbound_buffer.clear();
                    Ok(serde_json::to_value(HostProcessHandleOutput { id }).unwrap())
                },
                HostOperation::ProcessInput => {
                    let req: HostProcessInputRequest = serde_json::from_value(input).unwrap();
                    if let HostProcessInputAction::Write { input: data } = req.action {
                        if let Some(target_method) = state.fail_next_write_for_method.clone()
                            && data.contains(&format!("\"method\":\"{target_method}\""))
                        {
                            state.fail_next_write_for_method = None;
                            return Err(HostError::new(
                                WireErrorCode::StdinFailed,
                                "simulated stdin failure",
                            ));
                        }
                        state.inbound_buffer.push_str(&data);
                        while let Some(msg) = state.inbound_buffer.pop_message().unwrap() {
                            state.received_messages.push(msg.clone());
                            // Temporarily swap out callback to pass `&mut MockLspState`.
                            let mut cb = std::mem::replace(
                                &mut state.on_client_message,
                                Box::new(|_, _| {}),
                            );
                            cb(&mut state, msg);
                            state.on_client_message = cb;
                        }
                    }
                    Ok(json!({ "ok": true }))
                },
                HostOperation::ProcessRead => {
                    let req: HostProcessReadRequest = serde_json::from_value(input).unwrap();
                    if let Some(next) = state.stdout_queue.pop_front() {
                        return Ok(serde_json::to_value(next).unwrap());
                    }
                    let proc_state = if state.running {
                        HostProcessState::Running {}
                    } else {
                        HostProcessState::Exited { status: Some(1) }
                    };
                    Ok(serde_json::to_value(HostProcessReadOutput {
                        id: req.id,
                        stdout: String::new(),
                        stderr: String::new(),
                        combined: String::new(),
                        dropped_bytes: 0,
                        state: proc_state,
                    })
                    .unwrap())
                },
                HostOperation::ProcessKill => {
                    let req: HostProcessTargetRequest = serde_json::from_value(input).unwrap();
                    state.killed_ids.push(req.id);
                    state.running = false;
                    state.stdout_queue.clear();
                    Ok(json!({ "ok": true }))
                },
                other => Err(HostError::new(
                    WireErrorCode::Unsupported,
                    format!("unexpected op {other:?}"),
                )),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn fast_timeouts() -> LspTimeouts {
        LspTimeouts {
            initialize_ms: 200,
            request_ms: 80,
            pull_diagnostics_ms: 80,
            diagnostics_settle_ms: 120,
            poll_slice_ms: 10,
        }
    }

    fn test_server(lang: &str, cmd: &str, args: &[&str]) -> ResolvedServer {
        ResolvedServer {
            language_id: lang.to_owned(),
            command: cmd.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn workspace_configuration_returns_sized_array_and_shares_pool_across_ts_and_js() {
        let host = MockLspHost::new(MockLspState::new(|state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            match method {
                Some("initialize") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "capabilities": {} }
                    }));
                },
                Some("textDocument/hover") => {
                    // Server sends workspace/configuration request with 3 items before replying.
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": 99,
                        "method": "workspace/configuration",
                        "params": {
                            "items": [
                                { "section": "typescript" },
                                { "section": "javascript" },
                                { "section": "editor" }
                            ]
                        }
                    }));
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "contents": "const x: number" }
                    }));
                },
                _ => {},
            }
        }));
        {
            let mut st = host.state.lock().unwrap();
            st.files.insert("src/a.ts".into(), "const a = 1;".into());
            st.files.insert("src/b.js".into(), "const b = 2;".into());
        }

        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let ts = test_server("typescript", "typescript-language-server", &["--stdio"]);
        let js = test_server("javascript", "typescript-language-server", &["--stdio"]);

        let hover_ts = pool
            .request(&ctx, &ts, Some("src/a.ts"), "textDocument/hover", json!({}))
            .await
            .unwrap();
        assert_eq!(hover_ts["contents"], "const x: number");

        let hover_js = pool
            .request(&ctx, &js, Some("src/b.js"), "textDocument/hover", json!({}))
            .await
            .unwrap();
        assert_eq!(hover_js["contents"], "const x: number");

        let st = host.state.lock().unwrap();
        assert_eq!(
            st.started_commands.len(),
            1,
            "TS and JS must share one typescript-language-server process"
        );
        let config_reply = st
            .received_messages
            .iter()
            .find(|msg| msg.get("id") == Some(&json!(99)))
            .expect("client must reply to workspace/configuration");
        assert_eq!(config_reply["result"], json!([null, null, null]));
    }

    #[tokio::test]
    async fn dropped_bytes_resets_server_and_next_request_recovers_cleanly() {
        let drop_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let drop_flag = Arc::clone(&drop_once);
        let host = MockLspHost::new(MockLspState::new(move |state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            match method {
                Some("initialize") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "capabilities": {} }
                    }));
                },
                Some("textDocument/hover") => {
                    if drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        state.push_raw_read(HostProcessReadOutput {
                            id: format!("lsp-{}", state.next_pid),
                            stdout: "Content-Length: 9999\r\n\r\n{\"truncated".into(),
                            stderr: String::new(),
                            combined: String::new(),
                            dropped_bytes: 4096,
                            state: HostProcessState::Running {},
                        });
                    } else {
                        state.push_server_message(&json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "contents": "recovered" }
                        }));
                    }
                },
                _ => {},
            }
        }));
        host.state
            .lock()
            .unwrap()
            .files
            .insert("src/lib.rs".into(), "fn main() {}".into());

        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let rust = test_server("rust", "rust-analyzer", &[]);

        let err = pool
            .request(
                &ctx,
                &rust,
                Some("src/lib.rs"),
                "textDocument/hover",
                json!({}),
            )
            .await
            .expect_err("dropped_bytes must fail instead of desyncing framing");
        assert!(err.to_string().contains("dropped 4096 bytes"));

        // Next call must cleanly spawn a fresh process and succeed.
        let recovered = pool
            .request(
                &ctx,
                &rust,
                Some("src/lib.rs"),
                "textDocument/hover",
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(recovered["contents"], "recovered");

        let st = host.state.lock().unwrap();
        assert_eq!(st.started_commands.len(), 2);
        assert_eq!(st.killed_ids, vec!["lsp-1"]);
    }

    #[tokio::test]
    async fn did_change_clears_stale_diagnostics_and_opened_docs_rolls_back_on_write_failure() {
        let host = MockLspHost::new(MockLspState::new(|state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            match method {
                Some("initialize") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "capabilities": {} }
                    }));
                },
                Some("textDocument/didOpen") => {
                    let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap();
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": uri,
                            "diagnostics": [{ "severity": 1, "message": "type error" }]
                        }
                    }));
                },
                Some("textDocument/didChange") => {
                    let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap();
                    // Fixed file publishes empty diagnostics list.
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": uri,
                            "diagnostics": []
                        }
                    }));
                },
                Some("textDocument/diagnostic") => {
                    // Server does not support LSP 3.17 pull diagnostics -> MethodNotFound.
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "error": { "code": -32601, "message": "method not found" }
                    }));
                },
                _ => {},
            }
        }));
        {
            let mut st = host.state.lock().unwrap();
            st.files
                .insert("src/lib.rs".into(), "let x: i32 = \"bad\";".into());
            st.fail_next_write_for_method = Some("textDocument/didOpen".into());
        }

        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let rust = test_server("rust", "rust-analyzer", &[]);

        // First call fails on didOpen write -> opened_docs must NOT record the file as opened.
        assert!(pool.diagnostics(&ctx, &rust, "src/lib.rs").await.is_err());

        // Second call must send didOpen (not didChange) and receive the initial error diagnostic.
        let initial = pool.diagnostics(&ctx, &rust, "src/lib.rs").await.unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0]["message"], "type error");

        // Edit file to fix the bug -> didChange must clear stale cached diagnostics and return [].
        host.state
            .lock()
            .unwrap()
            .files
            .insert("src/lib.rs".into(), "let x: i32 = 42;".into());
        let after_fix = pool.diagnostics(&ctx, &rust, "src/lib.rs").await.unwrap();
        assert!(
            after_fix.is_empty(),
            "stale diagnostics must be cleared after didChange"
        );

        let st = host.state.lock().unwrap();
        let did_opens = st
            .received_messages
            .iter()
            .filter(|m| m.get("method") == Some(&json!("textDocument/didOpen")))
            .count();
        let did_changes = st
            .received_messages
            .iter()
            .filter(|m| m.get("method") == Some(&json!("textDocument/didChange")))
            .count();
        assert_eq!(did_opens, 1);
        assert_eq!(did_changes, 1);
    }

    #[tokio::test]
    async fn diagnostics_propagates_fatal_server_crash_instead_of_returning_empty() {
        let host = MockLspHost::new(MockLspState::new(|state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            match method {
                Some("initialize") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "capabilities": {} }
                    }));
                },
                Some("textDocument/diagnostic") => {
                    // Simulate server crash while handling pull diagnostics.
                    state.running = false;
                    state.push_raw_read(HostProcessReadOutput {
                        id: format!("lsp-{}", state.next_pid),
                        stdout: String::new(),
                        stderr: "fatal panic in analyzer".into(),
                        combined: String::new(),
                        dropped_bytes: 0,
                        state: HostProcessState::Exited { status: Some(101) },
                    });
                },
                _ => {},
            }
        }));
        host.state
            .lock()
            .unwrap()
            .files
            .insert("src/lib.rs".into(), "fn main() {}".into());

        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let rust = test_server("rust", "rust-analyzer", &[]);

        let err = pool
            .diagnostics(&ctx, &rust, "src/lib.rs")
            .await
            .expect_err("fatal server crash must propagate as error");
        assert!(err.to_string().contains("fatal panic in analyzer"));
    }

    #[tokio::test]
    async fn request_timeout_sends_cancel_request_and_resets_server() {
        let host = MockLspHost::new(MockLspState::new(|state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            if method == Some("initialize") {
                state.push_server_message(&json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap(),
                    "result": { "capabilities": {} }
                }));
            }
            // Deliberately never respond to `textDocument/definition`.
        }));
        host.state
            .lock()
            .unwrap()
            .files
            .insert("src/lib.rs".into(), "fn main() {}".into());

        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let rust = test_server("rust", "rust-analyzer", &[]);

        let err = pool
            .request(
                &ctx,
                &rust,
                Some("src/lib.rs"),
                "textDocument/definition",
                json!({}),
            )
            .await
            .expect_err("hung request must time out");
        assert!(err.to_string().contains("timed out"));

        let st = host.state.lock().unwrap();
        let cancel = st
            .received_messages
            .iter()
            .find(|m| m.get("method") == Some(&json!("$/cancelRequest")))
            .expect("timeout must emit $/cancelRequest");
        assert_eq!(cancel["params"]["id"], json!(2));
        assert_eq!(st.killed_ids, vec!["lsp-1"]);
    }

    #[tokio::test]
    async fn invalidate_all_forces_fresh_server_spawn_after_config_reload() {
        let host = MockLspHost::new(MockLspState::new(|state, msg| {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").and_then(Value::as_i64);
            match method {
                Some("initialize") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "capabilities": {} }
                    }));
                },
                Some("workspace/symbol") => {
                    state.push_server_message(&json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": []
                    }));
                },
                _ => {},
            }
        }));
        let pool = LspServerPool::with_timeouts(fast_timeouts());
        let ctx = host.tool_context("/repo");
        let rust = test_server("rust", "rust-analyzer", &[]);

        pool.request(
            &ctx,
            &rust,
            None,
            "workspace/symbol",
            json!({ "query": "Foo" }),
        )
        .await
        .unwrap();
        assert_eq!(host.state.lock().unwrap().started_commands.len(), 1);

        pool.invalidate_all();

        pool.request(
            &ctx,
            &rust,
            None,
            "workspace/symbol",
            json!({ "query": "Foo" }),
        )
        .await
        .unwrap();
        assert_eq!(host.state.lock().unwrap().started_commands.len(), 2);
    }
}
