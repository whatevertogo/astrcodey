#[cfg(unix)]
use std::time::Instant;
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use astrcode_core::{
    shell::{ShellFamily, resolve_shell},
    tool::{
        ToolCapabilities, ToolExecutionContext, ToolPlanningContext, ToolResult,
        access::ResourceLease,
    },
    types::SessionId,
};
use astrcode_extensions::{runner::ExtensionRunner, testing::extension_runner_with_extensions};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

async fn invoke(
    runner: &ExtensionRunner,
    workspace: &Path,
    name: &str,
    arguments: Value,
    cancellation: CancellationToken,
) -> ToolResult {
    let working_dir = workspace.to_string_lossy().into_owned();
    let tool = runner
        .tool_catalog_snapshot_typed(&working_dir)
        .await
        .tools
        .into_iter()
        .find(|tool| tool.definition().name == name)
        .unwrap();
    let call_id = Some(uuid::Uuid::new_v4().to_string());
    let planning =
        ToolPlanningContext::new(SessionId::new("shell-test"), &working_dir, call_id.clone());
    let plan = tool.plan(&arguments, &planning).await.unwrap();
    let execution = ToolExecutionContext::new(
        SessionId::new("shell-test"),
        working_dir,
        call_id,
        None,
        ToolCapabilities::default(),
    )
    .with_cancellation(cancellation)
    .with_resource_lease(ResourceLease::from_plan(&plan));
    tool.execute(arguments, &execution)
        .await
        .unwrap()
        .into_parts()
        .0
}

async fn coding_runner() -> Arc<ExtensionRunner> {
    let extension = astrcode_bundled_extensions::bundled_extensions(&BTreeMap::new())
        .into_iter()
        .find(|extension| extension.manifest().id() == "astrcode-coding")
        .unwrap();
    extension_runner_with_extensions(Duration::from_secs(5), None, vec![extension])
        .await
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn shell_yields_without_restarting_and_collects_terminal_output() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = coding_runner().await;

    let invocation = CancellationToken::new();
    let started = invoke(
        &runner, workspace.path(), "shell",
        json!({"command": "printf x >> executions; printf first; sleep 0.15; printf last; exit 7", "yieldTimeMs": 0}),
        invocation.clone(),
    ).await;
    assert!(!started.is_error, "{started:?}");
    assert_eq!(started.metadata["executionStatus"], "running");
    assert!(started.metadata["timeoutSecs"].is_null());
    invocation.cancel();
    let completed = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": started.metadata["shellId"], "blockUntilMs": 3000}),
        CancellationToken::new(),
    )
    .await;
    assert!(completed.is_error);
    assert_eq!(completed.metadata["exitCode"], 7);
    assert_eq!(completed.metadata["executionStatus"], "failed");
    assert!(completed.metadata["shellId"].is_null());
    assert!(completed.content.contains("do not poll"));
    let output = format!("{}{}", started.content, completed.content);
    assert!(output.contains("first"));
    assert!(output.contains("last"));
    assert_eq!(
        std::fs::read(workspace.path().join("executions")).unwrap(),
        b"x"
    );

    let foreground = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({"command": "printf first; sleep 0.05; printf last", "yieldTimeMs": 3000}),
        CancellationToken::new(),
    )
    .await;
    assert!(!foreground.is_error);
    assert_eq!(foreground.metadata["executionStatus"], "succeeded");
    assert!(foreground.content.contains("firstlast"));

    let execution_started = Instant::now();
    let background = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({"command": "sleep 10", "runInBackground": true, "timeout": 1}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(background.metadata["executionStatus"], "running");
    assert_eq!(background.metadata["timeoutSecs"], 1);
    let short_poll = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": background.metadata["shellId"], "blockUntilMs": 100}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(short_poll.metadata["executionStatus"], "running");
    let timed_out = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": background.metadata["shellId"], "blockUntilMs": 5000}),
        CancellationToken::new(),
    )
    .await;
    assert!(timed_out.is_error);
    assert_eq!(timed_out.metadata["executionStatus"], "timed_out");
    assert_eq!(timed_out.metadata["timedOut"], true);
    assert!(timed_out.metadata["shellId"].is_null());
    assert!(execution_started.elapsed() < Duration::from_secs(4));

    let cancellation = CancellationToken::new();
    let execution = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({"command": "printf '%s' $$ > cancelled.pid; exec sleep 10", "yieldTimeMs": 3000}),
        cancellation.clone(),
    );
    let cancel = async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !std::fs::read_to_string(workspace.path().join("cancelled.pid"))
                .is_ok_and(|pid| pid.parse::<u32>().is_ok())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancellation.cancel();
    };
    let (cancelled, ()) = tokio::join!(execution, cancel);
    assert!(cancelled.is_error);
    assert!(!cancelled.metadata.contains_key("shellId"));
    let pid = std::fs::read_to_string(workspace.path().join("cancelled.pid")).unwrap();
    let pid: u32 = pid.parse().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while tokio::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .output()
            .await
            .unwrap()
            .status
            .success()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancellation must terminate and reap the child before runner cleanup");
    assert!(runner.shutdown().await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn shell_poll_keeps_partial_output_on_cancellation_and_excludes_overlapping_polls() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = coding_runner().await;
    let started = invoke(
        &runner, workspace.path(), "shell",
        json!({"command": "sleep 0.05; printf preserved; sleep 0.4; printf tail", "yieldTimeMs": 0}),
        CancellationToken::new(),
    ).await;
    let cancellation = CancellationToken::new();
    let poll = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": started.metadata["shellId"], "blockUntilMs": 3000}),
        cancellation.clone(),
    );
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancellation.cancel();
    };
    let (interrupted, ()) = tokio::join!(poll, cancel);
    assert!(interrupted.is_error);
    assert_eq!(interrupted.metadata["errorCode"], "cancelled");
    assert!(interrupted.content.contains("preserved"), "{interrupted:?}");
    let completed = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": started.metadata["shellId"], "blockUntilMs": 3000}),
        CancellationToken::new(),
    )
    .await;
    assert!(!completed.is_error, "{completed:?}");
    assert!(completed.content.contains("tail"));

    let started = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({"command": "sleep 0.15; printf done", "yieldTimeMs": 0}),
        CancellationToken::new(),
    )
    .await;
    let first = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": started.metadata["shellId"], "blockUntilMs": 3000}),
        CancellationToken::new(),
    );
    let second = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({"shellId": started.metadata["shellId"], "blockUntilMs": 0}),
        CancellationToken::new(),
    );
    let (completed, busy) = tokio::join!(first, second);
    assert!(!completed.is_error, "{completed:?}");
    assert!(completed.metadata["shellId"].is_null());
    assert_eq!(busy.metadata["errorCode"], "peer_busy");
    assert_eq!(busy.metadata["retryable"], true);
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn shell_poll_supports_follow_up_stdin_and_explicit_kill() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = coding_runner().await;
    let is_powershell = resolve_shell().family == ShellFamily::PowerShell;
    let echo_stdin_cmd = if is_powershell {
        "[Console]::In.ReadToEnd()"
    } else {
        "cat"
    };
    let sleep_cmd = if is_powershell {
        "Write-Output 'boot'; Start-Sleep -Seconds 30"
    } else {
        "printf boot; sleep 30"
    };

    // 1. Keep stdin open, send follow-up input via shell_poll, and close stdin for EOF.
    let started = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({
            "command": echo_stdin_cmd,
            "keepStdinOpen": true,
            "yieldTimeMs": 50
        }),
        CancellationToken::new(),
    )
    .await;
    assert!(!started.is_error, "{started:?}");
    assert_eq!(started.metadata["executionStatus"], "running");
    let shell_id = started.metadata["shellId"].as_str().unwrap().to_owned();

    let fed = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({
            "shellId": shell_id,
            "stdin": "hello from poll\n",
            "action": "close_stdin",
            "blockUntilMs": 5000
        }),
        CancellationToken::new(),
    )
    .await;
    assert!(!fed.is_error, "{fed:?}");
    assert_eq!(fed.metadata["executionStatus"], "succeeded");
    assert!(fed.metadata["shellId"].is_null());
    assert!(fed.content.contains("hello from poll"), "{fed:?}");

    // 2. Start a background sleeper and explicitly terminate it via shell_poll(action="kill").
    let bg = invoke(
        &runner,
        workspace.path(),
        "shell",
        json!({
            "command": sleep_cmd,
            "yieldTimeMs": 200
        }),
        CancellationToken::new(),
    )
    .await;
    assert!(!bg.is_error, "{bg:?}");
    assert_eq!(bg.metadata["executionStatus"], "running");
    let bg_id = bg.metadata["shellId"].as_str().unwrap().to_owned();

    let killed = invoke(
        &runner,
        workspace.path(),
        "shell_poll",
        json!({
            "shellId": bg_id,
            "action": "kill"
        }),
        CancellationToken::new(),
    )
    .await;
    assert!(!killed.is_error, "{killed:?}");
    assert_eq!(killed.metadata["executionStatus"], "killed");
    assert!(killed.metadata["shellId"].is_null());
    assert!(killed.content.contains("terminated as requested"));
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn shell_session_persists_cwd_env_reports_nonzero_exit_and_resets() {
    let workspace = tempfile::tempdir().unwrap();
    let subdir = workspace.path().join("sub_dir");
    std::fs::create_dir_all(&subdir).unwrap();
    let runner = coding_runner().await;
    let is_powershell = resolve_shell().family == ShellFamily::PowerShell;

    let set_state_cmd = if is_powershell {
        "$env:ASTRCODE_PERSIST_TOKEN = 'phase2_ok'; Set-Location 'sub_dir'; Write-Output 'set_done'"
    } else {
        "export ASTRCODE_PERSIST_TOKEN=phase2_ok && cd sub_dir && printf 'set_done\\n'"
    };
    let read_state_cmd = if is_powershell {
        "Write-Output \"TOKEN=$env:ASTRCODE_PERSIST_TOKEN|CWD=$((Get-Location).Path)\""
    } else {
        "printf 'TOKEN=%s|CWD=%s\\n' \"$ASTRCODE_PERSIST_TOKEN\" \"$PWD\""
    };
    let failing_cmd = if is_powershell {
        "cmd /c exit 7"
    } else {
        "(exit 7)"
    };

    // 1. Set env var and change directory in named persistent session.
    let first = invoke(
        &runner,
        workspace.path(),
        "shell_session",
        json!({ "command": set_state_cmd, "session": "smoke" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!first.is_error, "{first:?}");
    assert_eq!(first.metadata["persistent"], true);
    assert_eq!(first.metadata["exitCode"], 0);
    assert!(first.content.contains("set_done"), "{first:?}");

    // 2. Subsequent call in the same session observes persisted env var and cwd.
    let second = invoke(
        &runner,
        workspace.path(),
        "shell_session",
        json!({ "command": read_state_cmd, "session": "smoke" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!second.is_error, "{second:?}");
    assert!(
        second.content.contains("TOKEN=phase2_ok|CWD="),
        "{second:?}"
    );
    assert!(second.content.contains("sub_dir"), "{second:?}");

    // 3. Failing command reports non-zero exit code without killing the persistent session.
    let failed = invoke(
        &runner,
        workspace.path(),
        "shell_session",
        json!({ "command": failing_cmd, "session": "smoke" }),
        CancellationToken::new(),
    )
    .await;
    assert!(failed.is_error, "{failed:?}");
    assert_eq!(failed.metadata["exitCode"], 7, "{failed:?}");

    // 4. Session is still alive and still preserves state after a non-zero command.
    let still_alive = invoke(
        &runner,
        workspace.path(),
        "shell_session",
        json!({ "command": read_state_cmd, "session": "smoke" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!still_alive.is_error, "{still_alive:?}");
    assert!(
        still_alive.content.contains("TOKEN=phase2_ok|CWD="),
        "{still_alive:?}"
    );
    assert!(still_alive.content.contains("sub_dir"), "{still_alive:?}");

    // 5. reset=true terminates and recreates the shell cleanly, clearing env and cwd.
    let reset = invoke(
        &runner,
        workspace.path(),
        "shell_session",
        json!({ "command": read_state_cmd, "session": "smoke", "reset": true }),
        CancellationToken::new(),
    )
    .await;
    assert!(!reset.is_error, "{reset:?}");
    assert!(!reset.content.contains("phase2_ok"), "{reset:?}");
    assert!(!reset.content.contains("sub_dir"), "{reset:?}");

    assert!(runner.shutdown().await.is_empty());
}

fn find_python_binary() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|&candidate| {
        std::process::Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    })
}

fn find_rust_analyzer_binary() -> bool {
    std::process::Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[tokio::test]
async fn lsp_tool_communicates_over_real_stdio_jsonrpc_server() {
    let Some(python) = find_python_binary() else {
        eprintln!("skipping mock LSP stdio test: python not found on PATH");
        return;
    };

    let workspace = tempfile::tempdir().unwrap();
    let src_dir = workspace.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let sample_file = src_dir.join("demo.mock");
    std::fs::write(&sample_file, "fn greet() -> i32 { 42 }\n").unwrap();

    // Minimal real JSON-RPC 2.0 stdio LSP server that exercises:
    // - Content-Length framing (multi-byte safe)
    // - Server-initiated client/registerCapability request (tests anti-deadlock ack)
    // - didOpen / didChange notifications
    // - publishDiagnostics notification
    // - definition, references, hover, documentSymbol, workspaceSymbol responses
    let mock_server_path = workspace.path().join("mock_lsp.py");
    std::fs::write(
        &mock_server_path,
        r#"import json, sys

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        if line.lower().startswith(b"content-length:"):
            content_length = int(line.split(b":", 1)[1].strip())
    if content_length is None:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

last_text = {}

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    msg_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        # Send a server-initiated request before replying to verify client auto-ack!
        send_msg({
            "jsonrpc": "2.0",
            "id": 999,
            "method": "client/registerCapability",
            "params": {"registrations": []}
        })
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"capabilities": {"hoverProvider": True, "definitionProvider": True}}
        })
    elif method == "textDocument/didOpen":
        doc = params["textDocument"]
        last_text[doc["uri"]] = doc["text"]
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": doc["uri"],
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}},
                    "severity": 2,
                    "source": "mock-lsp",
                    "message": f"opened_len={len(doc['text'])}"
                }]
            }
        })
    elif method == "textDocument/didChange":
        uri = params["textDocument"]["uri"]
        text = params["contentChanges"][0]["text"]
        last_text[uri] = text
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}},
                    "severity": 1,
                    "source": "mock-lsp",
                    "message": f"changed_len={len(text)}"
                }]
            }
        })
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [{
                "uri": uri,
                "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}
            }]
        })
    elif method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [
                {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}},
                {"uri": uri, "range": {"start": {"line": 0, "character": 10}, "end": {"line": 0, "character": 15}}}
            ]
        })
    elif method == "textDocument/hover":
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"contents": {"kind": "markdown", "value": "```mock\nfn greet() -> i32\n```"}}
        })
    elif method == "textDocument/documentSymbol":
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [{
                "name": "greet",
                "kind": 12,
                "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}
            }]
        })
    elif method == "workspace/symbol":
        uri = next(iter(last_text.keys()), "file:///unknown")
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": [{
                "name": "greet",
                "kind": 12,
                "location": {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 8}}}
            }]
        })
    elif method == "textDocument/diagnostic":
        # Return MethodNotFound so client exercises push publishDiagnostics fallback.
        send_msg({
            "jsonrpc": "2.0",
            "id": msg_id,
            "error": {"code": -32601, "message": "Method not found"}
        })
    elif msg_id is not None and method is not None:
        send_msg({"jsonrpc": "2.0", "id": msg_id, "result": None})
"#,
    )
    .unwrap();

    let runner = Arc::new(ExtensionRunner::builder(Duration::from_secs(15)).build());
    let states = astrcode_bundled_extensions::bundled_extension_ids()
        .into_iter()
        .map(|id| (id.to_owned(), id == "astrcode-lsp"))
        .collect::<BTreeMap<_, _>>();
    let bundled = astrcode_bundled_extensions::BundledExtensionSource::new(states);
    let configs = BTreeMap::from([(
        "astrcode-lsp".to_owned(),
        json!({
            "servers": {
                "mocklang": {
                    "command": python,
                    "args": ["-u", mock_server_path.to_string_lossy()],
                    "extensions": ["mock"]
                }
            }
        }),
    )]);
    let prepared = astrcode_extensions::loader::prepare_extension_generation(
        &runner,
        &astrcode_extensions::loader::ExtensionLoadContext {
            working_dir: Some(workspace.path().to_string_lossy().into_owned()),
            host_router: Some(runner.host_router()),
            transport_profile: astrcode_core::transport::TransportProfile::default(),
        },
        &[&bundled],
        &configs,
    )
    .await
    .unwrap();
    prepared.commit_with(|_| {}).await;

    let def = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "definition", "path": "src/demo.mock", "line": 1, "character": 4 }),
        CancellationToken::new(),
    )
    .await;
    assert!(!def.is_error, "{def:?}");
    assert!(def.content.contains("src/demo.mock:1:4"), "{def:?}");

    let hover = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "hover", "path": "src/demo.mock", "line": 1, "character": 4 }),
        CancellationToken::new(),
    )
    .await;
    assert!(!hover.is_error, "{hover:?}");
    assert!(hover.content.contains("fn greet() -> i32"), "{hover:?}");

    let refs = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "references", "path": "src/demo.mock", "line": 1, "character": 4 }),
        CancellationToken::new(),
    )
    .await;
    assert!(!refs.is_error, "{refs:?}");
    assert!(refs.content.contains("References (2)"), "{refs:?}");

    let doc_sym = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "documentSymbol", "path": "src/demo.mock" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!doc_sym.is_error, "{doc_sym:?}");
    assert!(
        doc_sym.content.contains("[function] greet (line 1)"),
        "{doc_sym:?}"
    );

    let ws_sym = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "workspaceSymbol", "language": "mocklang", "query": "greet" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!ws_sym.is_error, "{ws_sym:?}");
    assert!(ws_sym.content.contains("[function] greet"), "{ws_sym:?}");

    let diag1 = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "diagnostics", "path": "src/demo.mock" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!diag1.is_error, "{diag1:?}");
    assert!(diag1.content.contains("opened_len="), "{diag1:?}");

    // Modify file on disk -> triggers textDocument/didChange and updates diagnostics.
    std::fs::write(&sample_file, "fn greet() -> i32 { 42 }\nfn second() {}\n").unwrap();
    let diag2 = invoke(
        &runner,
        workspace.path(),
        "lsp",
        json!({ "operation": "diagnostics", "path": "src/demo.mock" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!diag2.is_error, "{diag2:?}");
    assert!(diag2.content.contains("changed_len="), "{diag2:?}");

    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn lsp_tool_live_rust_analyzer_smoke() {
    if !find_rust_analyzer_binary() {
        eprintln!("skipping live rust-analyzer smoke test: rust-analyzer not found on PATH");
        return;
    }

    // Run against a real workspace crate so rustup's active toolchain resolution matches
    // `find_rust_analyzer_binary` (a bare temp dir may select a toolchain without rust-analyzer).
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let probe = std::process::Command::new("rust-analyzer")
        .arg("--version")
        .current_dir(workspace_root)
        .output();
    if !probe.is_ok_and(|out| out.status.success()) {
        eprintln!("skipping live rust-analyzer smoke test: rust-analyzer unavailable in workspace");
        return;
    }

    let lsp_ext = astrcode_bundled_extensions::bundled_extensions(&BTreeMap::new())
        .into_iter()
        .find(|ext| ext.manifest().id() == "astrcode-lsp")
        .unwrap();
    let runner = extension_runner_with_extensions(Duration::from_secs(30), None, vec![lsp_ext])
        .await
        .unwrap();

    // documentSymbol works immediately after syntax parse without waiting for full sysroot load.
    let doc_sym = invoke(
        &runner,
        workspace_root,
        "lsp",
        json!({ "operation": "documentSymbol", "path": "crates/astrcode-extension-lsp/src/framing.rs" }),
        CancellationToken::new(),
    )
    .await;
    assert!(!doc_sym.is_error, "{doc_sym:?}");
    assert!(doc_sym.content.contains("encode_frame"), "{doc_sym:?}");
    assert!(doc_sym.content.contains("LspFrameBuffer"), "{doc_sym:?}");

    assert!(runner.shutdown().await.is_empty());
}
