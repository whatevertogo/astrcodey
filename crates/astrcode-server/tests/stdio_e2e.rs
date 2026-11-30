//! 端到端集成测试：stdio JSON-RPC 客户端 → astrcode-server → 代理循环 → 响应。
//!
//! 通过 stdio JSON-RPC 与 `astrcode-server` 二进制文件通信，
//! 验证完整流水线：握手协商、会话创建、提示提交与响应流式输出。
//!
//! 默认 `#[ignore]`；运行方式：
//!
//! `ASTRCODE_RUN_STDIO_E2E=1 cargo test -p astrcode-server --test stdio_e2e -- --ignored`

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use astrcode_core::event::{AssistantDelta, DurableEventPayload, EventPayload, LiveEventPayload};
use astrcode_protocol::{
    commands::ClientCommand,
    events::ClientNotification,
    framing::{
        JsonRpcMessage, PROTOCOL_VERSION, command_to_jsonrpc_request, from_jsonl_line,
        notification_from_jsonrpc_message, to_jsonl_line,
    },
    transport::TransportError,
    version::{ClientInfo, InitializeRequest, InitializeResponse},
};
use parking_lot::Mutex;
use tokio::sync::broadcast;

const EVENT_CHANNEL_CAPACITY: usize = 1024;

struct StdioClient {
    stdin: Mutex<ChildStdin>,
    next_id: AtomicU64,
    event_tx: broadcast::Sender<ClientNotification>,
    _child: Child,
}

impl StdioClient {
    fn spawn(server_binary: &str, args: &[&str]) -> Result<Self, TransportError> {
        let mut child = Command::new(server_binary)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                TransportError::Connection(format!("Failed to spawn {}: {}", server_binary, e))
            })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| TransportError::Connection("No stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TransportError::Connection("No stdout".into()))?;
        let mut reader = BufReader::new(stdout);

        let initialize_id = 1;
        let initialize = InitializeRequest {
            protocol_version: PROTOCOL_VERSION,
            client_info: ClientInfo {
                name: "stdio-e2e".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
        };
        let initialize_message = JsonRpcMessage {
            jsonrpc: "2.0".into(),
            id: Some(initialize_id),
            method: Some("initialize".into()),
            params: Some(serde_json::to_value(initialize)?),
            result: None,
            error: None,
        };
        let initialize_line = to_jsonl_line(&initialize_message)?;
        stdin.write_all(initialize_line.as_bytes())?;
        stdin.flush()?;

        let mut response_line = String::new();
        reader.read_line(&mut response_line)?;
        let response = from_jsonl_line::<JsonRpcMessage>(&response_line)?;
        if response.id != Some(initialize_id) {
            return Err(TransportError::Connection(
                "initialize response id mismatch".into(),
            ));
        }
        if let Some(error) = response.error {
            return Err(TransportError::Server(error.message));
        }
        let result = response.result.ok_or(TransportError::UnexpectedResponse)?;
        let response = serde_json::from_value::<InitializeResponse>(result)?;
        if response.accepted_version != PROTOCOL_VERSION {
            return Err(TransportError::Connection(format!(
                "unsupported protocol version {}",
                response.accepted_version
            )));
        }

        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let tx = event_tx.clone();

        std::thread::spawn(move || {
            for line in reader.lines() {
                let line = match line {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!(
                            error = %e,
                            "failed to read server stdout, stopping event reader"
                        );
                        break;
                    },
                };
                if line.is_empty() {
                    continue;
                }
                let Ok(mut message) = from_jsonl_line::<JsonRpcMessage>(&line) else {
                    tracing::warn!(
                        line_bytes = line.len(),
                        "failed to parse server stdout line, skipping"
                    );
                    continue;
                };
                if message.jsonrpc != "2.0" {
                    tracing::warn!(
                        version = %message.jsonrpc,
                        "unsupported JSON-RPC version on server stdout, skipping"
                    );
                    continue;
                }
                let result = message.result.take();
                if let Ok(event) = notification_from_jsonrpc_message(message) {
                    let _ = tx.send(event);
                    continue;
                }
                if let Some(result) = result
                    && let Ok(event) = serde_json::from_value::<ClientNotification>(result)
                {
                    let _ = tx.send(event);
                }
            }
        });

        Ok(Self {
            stdin: Mutex::new(stdin),
            next_id: AtomicU64::new(initialize_id + 1),
            event_tx,
            _child: child,
        })
    }

    fn subscribe(&self) -> broadcast::Receiver<ClientNotification> {
        self.event_tx.subscribe()
    }

    fn send_command(&self, cmd: &ClientCommand) -> Result<(), TransportError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = command_to_jsonrpc_request(cmd, id)?;
        let line = to_jsonl_line(&message)?;
        let mut stdin = self.stdin.lock();
        stdin.write_all(line.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }
}

/// 获取服务器二进制文件路径。
///
/// 优先使用 `ASTRCODE_SERVER_BIN` 环境变量指定的路径，
/// 否则在 `target/debug/` 目录下查找。
fn server_binary() -> String {
    if let Ok(bin) = std::env::var("ASTRCODE_SERVER_BIN") {
        return bin;
    }
    if let Ok(bin) = std::env::var("CARGO_BIN_EXE_astrcode-server")
        && std::path::Path::new(&bin).exists()
    {
        return bin;
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let name = if cfg!(windows) {
        "astrcode-server.exe"
    } else {
        "astrcode-server"
    };
    let debug_path = format!("{manifest_dir}/../../target/debug/{name}");
    if std::path::Path::new(&debug_path).exists() {
        return debug_path;
    }
    format!("target/debug/{name}")
}

fn require_stdio_e2e() -> Option<String> {
    if std::env::var("ASTRCODE_RUN_STDIO_E2E").as_deref() != Ok("1") {
        panic!("set ASTRCODE_RUN_STDIO_E2E=1 to run stdio e2e tests");
    }
    let bin = server_binary();
    if !std::path::Path::new(&bin).exists() {
        panic!(
            "astrcode-server binary not found at {bin}; build with: cargo build -p astrcode-server"
        );
    }
    Some(bin)
}

/// 端到端测试：创建会话并提交提示，验证完整的响应流式输出。
///
/// 测试流程：
/// 1. 启动服务器进程并通过 stdio 连接
/// 2. 创建新会话，验证收到 SessionStarted 事件
/// 3. 提交提示文本，验证收到 TurnStarted → AssistantTextDelta → TurnCompleted 事件序列
#[tokio::test]
#[ignore = "stdio e2e: ASTRCODE_RUN_STDIO_E2E=1 and built astrcode-server required"]
async fn test_e2e_create_session_and_prompt() {
    let bin = require_stdio_e2e().expect("e2e prerequisites");

    let client = StdioClient::spawn(&bin, &[])
        .unwrap_or_else(|e| panic!("Failed to spawn server: {e}"));
    let mut stream = client.subscribe();

    client
        .send_command(&ClientCommand::CreateSession {
            working_dir: ".".into(),
        })
        .unwrap();

    let session_id = match stream.recv().await.unwrap() {
        ClientNotification::Event(event)
            if matches!(
                event.payload,
                EventPayload::Durable(DurableEventPayload::SessionStarted(_))
            ) =>
        {
            event.session_id
        },
        other => panic!("Expected SessionStarted event, got {:?}", other),
    };
    assert!(!session_id.as_str().is_empty());

    client
        .send_command(&ClientCommand::SubmitPrompt {
            text: "Hello, astrcode!".into(),
            attachments: vec![],
        })
        .unwrap();

    let mut got_turn_start = false;
    let mut got_message = false;
    let mut got_turn_end = false;

    for _ in 0..100 {
        match stream.recv().await {
            Ok(ClientNotification::Event(event)) => match event.payload {
                EventPayload::Durable(DurableEventPayload::TurnStarted) => {
                    got_turn_start = true;
                },
                EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
                    delta: AssistantDelta::Text(_),
                    ..
                }) => {
                    got_message = true;
                },
                EventPayload::Durable(DurableEventPayload::TurnEnded { .. }) => {
                    got_turn_end = true;
                    break;
                },
                EventPayload::Durable(DurableEventPayload::ErrorOccurred { message, .. })
                | EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
                    panic!("server error event: {message}");
                },
                _ => {},
            },
            Ok(ClientNotification::Error { message, .. }) => {
                panic!("server error notification: {message}");
            },
            Ok(_) => {},
            Err(e) => panic!("stream recv failed: {e}"),
        }
    }

    assert!(got_turn_start, "Should have received TurnStarted");
    assert!(
        got_message,
        "Should have received AssistantTextDelta; full pipeline should stream"
    );
    assert!(got_turn_end, "Should have received TurnCompleted");
}

/// 端到端测试：列出会话。
///
/// 验证服务器能正确响应 ListSessions 命令并返回 SessionList 通知。
#[tokio::test]
#[ignore = "stdio e2e: ASTRCODE_RUN_STDIO_E2E=1 and built astrcode-server required"]
async fn test_e2e_list_sessions() {
    let bin = require_stdio_e2e().expect("e2e prerequisites");

    let client = StdioClient::spawn(&bin, &[]).unwrap();
    let mut stream = client.subscribe();

    client.send_command(&ClientCommand::ListSessions).unwrap();

    match stream.recv().await.unwrap() {
        ClientNotification::SessionList { sessions } => {
            assert!(
                sessions.iter().all(|s| !s.session_id.is_empty()),
                "returned sessions must carry a session_id"
            );
        },
        other => panic!("Expected SessionList, got: {:?}", other),
    }
}
