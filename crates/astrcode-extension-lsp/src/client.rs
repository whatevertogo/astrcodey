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
const DIAGNOSTICS_SETTLE_MS: u64 = 1_500;
const POLL_SLICE_MS: u64 = 100;

type LspServerKey = (String, String, String);
type SharedServerState = Arc<tokio::sync::Mutex<LspServerState>>;

#[derive(Default)]
pub(crate) struct LspServerPool {
    servers: Mutex<HashMap<LspServerKey, SharedServerState>>,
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
    fn entry(
        &self,
        session_id: &str,
        workspace_root: &str,
        language_id: &str,
    ) -> Arc<tokio::sync::Mutex<LspServerState>> {
        let key = (
            session_id.to_owned(),
            workspace_root.to_owned(),
            language_id.to_owned(),
        );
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
        guard.retain(|(owner, _, _), _| owner != session_id);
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
        let workspace_root = ctx.working_dir().to_string_lossy().into_owned();
        let entry = self.entry(
            ctx.session_id().as_str(),
            &workspace_root,
            &server.language_id,
        );
        let mut state = entry.lock().await;
        ensure_initialized(ctx, &mut state, server, ctx.working_dir()).await?;

        if let Some(rel_path) = target_path {
            sync_document(ctx, &mut state, &server.language_id, rel_path).await?;
        }

        let Some(process_id) = state.process_id.clone() else {
            return Err(ExtensionError::Internal(
                "LSP server process handle disappeared after initialization".into(),
            ));
        };
        send_request_and_wait(
            ctx,
            &mut state,
            &process_id,
            method,
            params,
            REQUEST_TIMEOUT_MS,
        )
        .await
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
        let workspace_root = ctx.working_dir().to_string_lossy().into_owned();
        let entry = self.entry(
            ctx.session_id().as_str(),
            &workspace_root,
            &server.language_id,
        );
        let mut state = entry.lock().await;
        ensure_initialized(ctx, &mut state, server, ctx.working_dir()).await?;

        let uri = sync_document(ctx, &mut state, &server.language_id, target_path).await?;
        let Some(process_id) = state.process_id.clone() else {
            return Err(ExtensionError::Internal(
                "LSP server process handle disappeared".into(),
            ));
        };

        // Try LSP 3.17 pull diagnostics first; ignore MethodNotFound and fall back to push cache.
        if let Ok(pull) = send_request_and_wait(
            ctx,
            &mut state,
            &process_id,
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
            4_000,
        )
        .await
            && let Some(items) = pull.get("items").and_then(Value::as_array)
        {
            return Ok(items.clone());
        }

        // Pump notifications briefly so push diagnostics published after didOpen/didChange arrive.
        let deadline = Instant::now() + Duration::from_millis(DIAGNOSTICS_SETTLE_MS);
        while Instant::now() < deadline {
            drain_notifications(ctx, &mut state, &process_id).await?;
            if state
                .diagnostics_by_uri
                .get(&uri)
                .is_some_and(|items| !items.is_empty())
            {
                break;
            }
            if !read_into_buffer(ctx, &mut state, &process_id, POLL_SLICE_MS).await? {
                break;
            }
            drain_notifications(ctx, &mut state, &process_id).await?;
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

    if let Err(error) = send_request_and_wait(
        ctx,
        state,
        &process_id,
        "initialize",
        init_params,
        INITIALIZE_TIMEOUT_MS,
    )
    .await
    {
        let _ = process
            .kill(HostProcessTargetRequest { id: process_id })
            .await;
        state.reset();
        return Err(error);
    }

    send_notification(ctx, &process_id, "initialized", json!({})).await?;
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

    match state.opened_docs.get_mut(&uri) {
        Some(doc) if doc.content == content => {},
        Some(doc) => {
            doc.version += 1;
            doc.content = content.clone();
            let version = doc.version;
            send_notification(
                ctx,
                &process_id,
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": content }]
                }),
            )
            .await?;
        },
        None => {
            state.opened_docs.insert(
                uri.clone(),
                OpenedDocument {
                    version: 1,
                    content: content.clone(),
                },
            );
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
        },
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

async fn send_request_and_wait(
    ctx: &ToolContext,
    state: &mut LspServerState,
    process_id: &str,
    method: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<Value, ExtensionError> {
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
    ctx.host()
        .process()?
        .write(process_id.to_owned(), wire)
        .await?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        while let Some(message) = match state.buffer.pop_message() {
            Ok(message) => message,
            Err(error) => {
                state.reset();
                return Err(ExtensionError::Internal(error));
            },
        } {
            if let Some(outcome) =
                handle_incoming_message(ctx, state, process_id, request_id, message).await?
            {
                return outcome;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ExtensionError::Internal(format!(
                "LSP request `{method}` timed out after {timeout_ms}ms"
            )));
        }
        let remaining = deadline.saturating_duration_since(now).as_millis();
        let wait_ms = remaining
            .max(1)
            .min(u128::from(POLL_SLICE_MS))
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
            while let Some(message) = match state.buffer.pop_message() {
                Ok(message) => message,
                Err(error) => {
                    state.reset();
                    return Err(ExtensionError::Internal(error));
                },
            } {
                if let Some(outcome) =
                    handle_incoming_message(ctx, state, process_id, request_id, message).await?
                {
                    return outcome;
                }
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
    while let Some(message) = state
        .buffer
        .pop_message()
        .map_err(ExtensionError::Internal)?
    {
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
) -> Result<Option<Result<Value, ExtensionError>>, ExtensionError> {
    let has_method = message.get("method").and_then(Value::as_str);
    let msg_id = message.get("id");

    // 1. Server-initiated request: acknowledge with null result so servers never deadlock.
    if let (Some(_method), Some(id)) = (has_method, msg_id) {
        let reply = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Null,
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
            let err_msg = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("LSP server returned an error");
            return Ok(Some(Err(ExtensionError::Internal(format!(
                "LSP error: {err_msg}"
            )))));
        }
        let result = message.get("result").cloned().unwrap_or(Value::Null);
        return Ok(Some(Ok(result)));
    }

    Ok(None)
}
