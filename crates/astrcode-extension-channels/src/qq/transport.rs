//! OneBot v11 Reverse WebSocket and Forward WebSocket transport & connection hub.

use std::{
    collections::{BTreeSet, HashMap},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use astrcode_extension_sdk::extension::ExtensionTasks;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use parking_lot::Mutex as ParkingMutex;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc, oneshot},
};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{
        ClientRequestBuilder, Error as WsError, Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::{Response as HttpResponse, StatusCode, Uri, uri::InvalidUri},
    },
};
use tokio_util::sync::CancellationToken;

use super::protocol::{
    OneBotActionResponse, OneBotError, OneBotFrame, decode_inbound, parse_frame,
};
use crate::{
    EXTENSION_ID,
    config::QqChannelConfig,
    router::{AccessPolicy, ChannelRouter, ChannelSink},
    status::{
        ChannelHealthStateDto, ChannelStatusTracker, sanitize_url_and_secrets,
        sanitize_url_for_display, sleep_or_cancel,
    },
};

const OUTBOUND_QUEUE_CAPACITY: usize = 64;
const MAX_REVERSE_WS_CONNECTIONS: usize = 64;
const WS_CONNECT_TIMEOUT_SECS: u64 = 15;
const WS_HANDSHAKE_TIMEOUT_SECS: u64 = 15;
const WS_WRITE_TIMEOUT_SECS: u64 = 15;
const WS_CLOSE_TIMEOUT_SECS: u64 = 2;
const WS_PING_INTERVAL_SECS: u64 = 30;

struct ActiveConnection {
    self_id: Option<String>,
    tx: mpsc::Sender<Message>,
}

struct PendingAction {
    conn_id: u64,
    tx: oneshot::Sender<Result<OneBotActionResponse, OneBotError>>,
}

#[derive(Default)]
pub(crate) struct OneBotConnectionHub {
    next_conn_id: AtomicU64,
    // Lock acquisition order: `connections` before `pending_actions` (never inverted).
    connections: ParkingMutex<HashMap<u64, ActiveConnection>>,
    pending_actions: ParkingMutex<HashMap<String, PendingAction>>,
}

struct PendingActionGuard<'a> {
    hub: &'a OneBotConnectionHub,
    echo: String,
    armed: bool,
}

impl Drop for PendingActionGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.hub.pending_actions.lock().remove(&self.echo);
        }
    }
}

impl OneBotConnectionHub {
    pub(crate) fn allocate_connection(
        &self,
        self_id: Option<String>,
    ) -> (u64, mpsc::Receiver<Message>) {
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        self.connections
            .lock()
            .insert(conn_id, ActiveConnection { self_id, tx });
        (conn_id, rx)
    }

    pub(crate) fn set_connection_self_id(&self, conn_id: u64, self_id: String) {
        if let Some(conn) = self.connections.lock().get_mut(&conn_id)
            && conn.self_id.as_deref() != Some(self_id.as_str())
        {
            conn.self_id = Some(self_id);
        }
    }

    pub(crate) fn unregister_connection(&self, conn_id: u64) {
        self.connections.lock().remove(&conn_id);
        let mut orphaned = Vec::new();
        {
            let mut pending = self.pending_actions.lock();
            let keys: Vec<String> = pending
                .iter()
                .filter(|(_, item)| item.conn_id == conn_id)
                .map(|(echo, _)| echo.clone())
                .collect();
            for key in keys {
                if let Some(item) = pending.remove(&key) {
                    orphaned.push(item.tx);
                }
            }
        }
        for tx in orphaned {
            let _ = tx.send(Err(OneBotError::Disconnected));
        }
    }

    pub(crate) fn resolve_action(&self, response: OneBotActionResponse) {
        let sender = self
            .pending_actions
            .lock()
            .remove(&response.echo)
            .map(|pending| pending.tx);
        if let Some(tx) = sender {
            let _ = tx.send(Ok(response));
        }
    }

    pub(crate) fn connection_snapshot(&self) -> (usize, Vec<String>) {
        let connections = self.connections.lock();
        let count = connections.len();
        let self_ids: BTreeSet<String> = connections
            .values()
            .filter_map(|conn| conn.self_id.clone())
            .collect();
        (count, self_ids.into_iter().collect())
    }

    pub(crate) async fn call_action(
        &self,
        self_id: Option<&str>,
        echo: String,
        payload: String,
        timeout: Duration,
        shutdown: &CancellationToken,
    ) -> Result<Option<serde_json::Value>, OneBotError> {
        let (conn_id, tx, rx) = {
            let connections = self.connections.lock();
            let chosen =
                select_connection(&connections, self_id).ok_or(OneBotError::NotConnected)?;
            let (resp_tx, resp_rx) = oneshot::channel();
            self.pending_actions.lock().insert(
                echo.clone(),
                PendingAction {
                    conn_id: chosen.0,
                    tx: resp_tx,
                },
            );
            (chosen.0, chosen.1, resp_rx)
        };

        let mut guard = PendingActionGuard {
            hub: self,
            echo,
            armed: true,
        };

        if let Err(error) = tx.send(Message::text(payload)).await {
            return Err(OneBotError::SendFailed(format!(
                "connection {conn_id}: {error}"
            )));
        }

        let response = tokio::select! {
            () = shutdown.cancelled() => return Err(OneBotError::Cancelled),
            () = tokio::time::sleep(timeout) => return Err(OneBotError::Timeout),
            result = rx => match result {
                Ok(inner) => inner?,
                Err(_) => return Err(OneBotError::Disconnected),
            },
        };
        guard.armed = false;
        response.into_result()
    }
}

fn select_connection(
    connections: &HashMap<u64, ActiveConnection>,
    self_id: Option<&str>,
) -> Option<(u64, mpsc::Sender<Message>)> {
    if let Some(target_self_id) = self_id.filter(|id| !id.is_empty()) {
        if let Some((&conn_id, conn)) = connections
            .iter()
            .filter(|(_, conn)| conn.self_id.as_deref() == Some(target_self_id))
            .max_by_key(|&(&conn_id, _)| conn_id)
        {
            return Some((conn_id, conn.tx.clone()));
        }
        // Only fall back to an unidentified connection (e.g. a freshly opened ForwardWS before
        // its first meta/message frame); never route one bot's reply through another bot.
        return connections
            .iter()
            .filter(|(_, conn)| conn.self_id.is_none())
            .max_by_key(|&(&conn_id, _)| conn_id)
            .map(|(&conn_id, conn)| (conn_id, conn.tx.clone()));
    }
    connections
        .iter()
        .max_by_key(|&(&conn_id, _)| conn_id)
        .map(|(&conn_id, conn)| (conn_id, conn.tx.clone()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandshakeMeta {
    pub(crate) self_id: Option<String>,
    pub(crate) accepts_api: bool,
}

pub(crate) fn tokens_equal(expected: &str, actual: &str) -> bool {
    // HMAC-SHA256 verification compares fixed-size MACs in constant time without
    // leaking length differences or calling ring's deprecated constant_time helper.
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"astrcode-qq-reverse-ws-token");
    let expected_tag = ring::hmac::sign(&key, expected.as_bytes());
    ring::hmac::verify(&key, actual.as_bytes(), expected_tag.as_ref()).is_ok()
}

fn normalize_ws_path(path: &str) -> &str {
    if path == "/" {
        "/"
    } else {
        path.trim_end_matches('/')
    }
}

pub(crate) fn validate_reverse_ws_request(
    req: &Request,
    expected_path: &str,
    expected_token: Option<&str>,
) -> Result<HandshakeMeta, (StatusCode, &'static str)> {
    if normalize_ws_path(req.uri().path()) != normalize_ws_path(expected_path) {
        return Err((StatusCode::NOT_FOUND, "unexpected websocket path"));
    }

    if let Some(expected) = expected_token.filter(|token| !token.is_empty()) {
        let provided = extract_request_token(req);
        if !provided
            .as_deref()
            .is_some_and(|token| tokens_equal(expected, token))
        {
            return Err((StatusCode::UNAUTHORIZED, "unauthorized"));
        }
    }

    let self_id = req
        .headers()
        .get("X-Self-ID")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let accepts_api = req
        .headers()
        .get("X-Client-Role")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .is_none_or(|role| !role.eq_ignore_ascii_case("event"));

    Ok(HandshakeMeta {
        self_id,
        accepts_api,
    })
}

fn extract_request_token(req: &Request) -> Option<String> {
    if let Some(auth) = req
        .headers()
        .get("Authorization")
        .and_then(|value| value.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace)
            && (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("token"))
        {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }
    }

    req.uri().query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "access_token")
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    })
}

fn handshake_error_response(status: StatusCode, reason: &str) -> ErrorResponse {
    HttpResponse::builder()
        .status(status)
        .body(Some(reason.to_owned()))
        .unwrap_or_else(|_| HttpResponse::new(Some(reason.to_owned())))
}

#[derive(Clone)]
pub(crate) struct QqDispatchContext {
    pub(crate) cfg: QqChannelConfig,
    pub(crate) hub: Arc<OneBotConnectionHub>,
    pub(crate) router: Arc<ChannelRouter>,
    pub(crate) policy: AccessPolicy,
    pub(crate) sink: Arc<dyn ChannelSink>,
    pub(crate) status: Arc<ChannelStatusTracker>,
    pub(crate) tasks: ExtensionTasks,
}

pub(crate) async fn run_reverse_ws(
    ctx: QqDispatchContext,
    access_token: Option<String>,
    shutdown: CancellationToken,
) {
    let Some((listener, bind_addr)) = ctx
        .status
        .bind_channel_listener(
            crate::origin::ChannelPlatform::Qq,
            "qq reverse websocket",
            &ctx.cfg.listen_host,
            ctx.cfg.listen_port,
            ctx.cfg.reconnect_interval_secs,
            &shutdown,
        )
        .await
    else {
        return;
    };
    tracing::info!(
        extension_id = EXTENSION_ID,
        bind_addr = %bind_addr,
        ws_path = %ctx.cfg.ws_path,
        "qq onebot reverse websocket listening"
    );
    run_reverse_ws_with_listener(listener, ctx, access_token, shutdown).await;
}

pub(crate) async fn run_reverse_ws_with_listener(
    listener: TcpListener,
    ctx: QqDispatchContext,
    access_token: Option<String>,
    shutdown: CancellationToken,
) {
    let conn_permits = Arc::new(Semaphore::new(MAX_REVERSE_WS_CONNECTIONS));
    loop {
        let (stream, peer_addr) = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!(
                        extension_id = EXTENSION_ID,
                        error = %error,
                        "qq reverse websocket accept failed"
                    );
                    continue;
                },
            },
        };

        let Ok(permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                %peer_addr,
                max_connections = MAX_REVERSE_WS_CONNECTIONS,
                "rejected qq reverse websocket connection: concurrency cap reached"
            );
            drop(stream);
            continue;
        };

        let conn_ctx = ctx.clone();
        let expected_token = access_token.clone();
        let conn_shutdown = shutdown.clone();
        ctx.tasks.spawn("qq-onebot-reverse-conn", async move {
            let _permit = permit;
            handle_reverse_connection(stream, peer_addr, conn_ctx, expected_token, conn_shutdown)
                .await;
        });
    }
}

async fn handle_reverse_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    ctx: QqDispatchContext,
    expected_token: Option<String>,
    shutdown: CancellationToken,
) {
    let expected_path = ctx.cfg.ws_path.clone();
    let mut meta_slot = None;
    // tungstenite's `Callback` trait mandates unboxed `ErrorResponse` (136 bytes).
    #[allow(clippy::result_large_err)]
    let handshake =
        accept_hdr_async(
            stream,
            |req: &Request, res: Response| match validate_reverse_ws_request(
                req,
                &expected_path,
                expected_token.as_deref(),
            ) {
                Ok(meta) => {
                    meta_slot = Some(meta);
                    Ok(res)
                },
                Err((status, reason)) => Err(handshake_error_response(status, reason)),
            },
        );
    let ws_stream = match tokio::select! {
        biased;
        () = shutdown.cancelled() => return,
        res = tokio::time::timeout(Duration::from_secs(WS_HANDSHAKE_TIMEOUT_SECS), handshake) => res,
    } {
        Ok(Ok(ws_stream)) => ws_stream,
        Ok(Err(error)) => {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                %peer_addr,
                error = %error,
                "qq reverse websocket handshake rejected or failed"
            );
            return;
        },
        Err(_) => {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                %peer_addr,
                timeout_secs = WS_HANDSHAKE_TIMEOUT_SECS,
                "qq reverse websocket handshake timed out"
            );
            return;
        },
    };

    let meta = meta_slot.unwrap_or(HandshakeMeta {
        self_id: None,
        accepts_api: true,
    });
    tracing::info!(
        extension_id = EXTENSION_ID,
        %peer_addr,
        self_id = ?meta.self_id,
        accepts_api = meta.accepts_api,
        "qq onebot reverse websocket connected"
    );

    if meta.accepts_api {
        let (conn_id, rx) = ctx.hub.allocate_connection(meta.self_id);
        drive_ws_stream(conn_id, ws_stream, Some(rx), &ctx, &shutdown).await;
        ctx.hub.unregister_connection(conn_id);
    } else {
        drive_ws_stream(0, ws_stream, None, &ctx, &shutdown).await;
    }
}

pub(crate) async fn run_forward_ws(
    ctx: QqDispatchContext,
    ws_url: String,
    access_token: Option<String>,
    shutdown: CancellationToken,
) {
    let retry_delay = Duration::from_secs(ctx.cfg.reconnect_interval_secs.max(1));
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        let outcome = run_forward_ws_once(&ctx, &ws_url, access_token.as_deref(), &shutdown).await;
        match outcome {
            Ok(()) if !shutdown.is_cancelled() => {
                ctx.status.set_state(
                    crate::origin::ChannelPlatform::Qq,
                    ChannelHealthStateDto::Reconnecting,
                );
            },
            Ok(()) => {},
            Err(error) => {
                let safe_ws_url = sanitize_url_for_display(&ws_url);
                let safe_error = sanitize_url_and_secrets(
                    &error,
                    &ws_url,
                    &[access_token.as_deref().unwrap_or("")],
                );
                ctx.status.set_state_and_error(
                    crate::origin::ChannelPlatform::Qq,
                    ChannelHealthStateDto::Reconnecting,
                    Some(safe_error.clone()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    ws_url = %safe_ws_url,
                    error = %safe_error,
                    "qq forward websocket connection error"
                );
            },
        }
        if !sleep_or_cancel(&shutdown, retry_delay).await {
            break;
        }
    }
}

pub(crate) fn build_forward_ws_request(
    ws_url: &str,
    access_token: Option<&str>,
) -> Result<ClientRequestBuilder, InvalidUri> {
    let uri: Uri = ws_url.parse()?;
    let mut builder = ClientRequestBuilder::new(uri);
    if let Some(token) = access_token.filter(|token| !token.is_empty()) {
        builder = builder.with_header("Authorization", format!("Bearer {token}"));
    }
    Ok(builder)
}

pub(crate) async fn run_forward_ws_once(
    ctx: &QqDispatchContext,
    ws_url: &str,
    access_token: Option<&str>,
    shutdown: &CancellationToken,
) -> Result<(), String> {
    let safe_ws_url = sanitize_url_for_display(ws_url);
    let builder = build_forward_ws_request(ws_url, access_token)
        .map_err(|error| format!("invalid websocket uri `{safe_ws_url}`: {error}"))?;

    let (ws_stream, _) = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(WS_CONNECT_TIMEOUT_SECS), connect_async(builder)) => {
            match result {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => {
                    return Err(sanitize_url_and_secrets(
                        &error.to_string(),
                        ws_url,
                        &[access_token.unwrap_or("")],
                    ));
                },
                Err(_) => {
                    return Err(format!(
                        "forward websocket connect timed out after {WS_CONNECT_TIMEOUT_SECS}s"
                    ));
                },
            }
        },
    };

    ctx.status.set_state_and_error(
        crate::origin::ChannelPlatform::Qq,
        ChannelHealthStateDto::Connected,
        None,
    );
    tracing::info!(
        extension_id = EXTENSION_ID,
        ws_url = %safe_ws_url,
        "qq onebot forward websocket connected"
    );
    let (conn_id, rx) = ctx.hub.allocate_connection(None);
    drive_ws_stream(conn_id, ws_stream, Some(rx), ctx, shutdown).await;
    ctx.hub.unregister_connection(conn_id);
    Ok(())
}

async fn send_ws_message<S>(ws_sink: &mut S, msg: Message, shutdown: &CancellationToken) -> bool
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    tokio::select! {
        biased;
        () = shutdown.cancelled() => false,
        res = tokio::time::timeout(Duration::from_secs(WS_WRITE_TIMEOUT_SECS), ws_sink.send(msg)) => {
            matches!(res, Ok(Ok(())))
        },
    }
}

async fn close_ws_sink<S>(ws_sink: &mut S)
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_secs(WS_CLOSE_TIMEOUT_SECS), ws_sink.close()).await;
}

async fn drive_ws_stream<S>(
    conn_id: u64,
    ws_stream: S,
    mut rx: Option<mpsc::Receiver<Message>>,
    ctx: &QqDispatchContext,
    shutdown: &CancellationToken,
) where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send,
{
    let (mut ws_sink, mut ws_incoming) = ws_stream.split();
    let mut ping_interval = tokio::time::interval(Duration::from_secs(WS_PING_INTERVAL_SECS));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;
    let mut awaiting_activity = false;

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                close_ws_sink(&mut ws_sink).await;
                break;
            },
            _ = ping_interval.tick() => {
                if awaiting_activity {
                    tracing::warn!(
                        extension_id = EXTENSION_ID,
                        conn_id,
                        "qq onebot websocket keepalive timed out; closing stale connection"
                    );
                    close_ws_sink(&mut ws_sink).await;
                    break;
                }
                if !send_ws_message(&mut ws_sink, Message::Ping(Default::default()), shutdown).await {
                    close_ws_sink(&mut ws_sink).await;
                    break;
                }
                awaiting_activity = true;
            },
            outgoing = recv_optional(&mut rx) => match outgoing {
                Some(msg) => {
                    if !send_ws_message(&mut ws_sink, msg, shutdown).await {
                        close_ws_sink(&mut ws_sink).await;
                        break;
                    }
                },
                None => break,
            },
            incoming = ws_incoming.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    awaiting_activity = false;
                    handle_text_frame(conn_id, text.as_str(), ctx);
                },
                Some(Ok(Message::Ping(payload))) => {
                    awaiting_activity = false;
                    if !send_ws_message(&mut ws_sink, Message::Pong(payload), shutdown).await {
                        close_ws_sink(&mut ws_sink).await;
                        break;
                    }
                },
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                    awaiting_activity = false;
                },
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {},
                Some(Err(error)) => {
                    tracing::warn!(
                        extension_id = EXTENSION_ID,
                        conn_id,
                        error = %error,
                        "qq onebot websocket stream error"
                    );
                    break;
                },
            },
        }
    }
}

async fn recv_optional(rx: &mut Option<mpsc::Receiver<Message>>) -> Option<Message> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn handle_text_frame(conn_id: u64, raw_text: &str, ctx: &QqDispatchContext) {
    match parse_frame(raw_text) {
        Ok(OneBotFrame::ActionResponse(resp)) => ctx.hub.resolve_action(resp),
        Ok(OneBotFrame::LifecycleOrHeartbeat { self_id }) => {
            if conn_id > 0
                && let Some(self_id) = self_id
            {
                ctx.hub.set_connection_self_id(conn_id, self_id);
            }
        },
        Ok(OneBotFrame::Message(event)) => {
            if conn_id > 0 {
                ctx.hub
                    .set_connection_self_id(conn_id, event.self_id.clone());
            }
            if let Some(envelope) = decode_inbound(event, &ctx.cfg.instance_id) {
                ctx.router.dispatch_background(
                    &ctx.tasks,
                    ctx.policy.clone(),
                    Arc::clone(&ctx.sink),
                    envelope,
                );
            }
        },
        Ok(OneBotFrame::Ignored) => {},
        Err(error) => {
            tracing::debug!(
                extension_id = EXTENSION_ID,
                conn_id,
                error = %error,
                "ignored malformed onebot frame"
            );
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::sync::mpsc;

    use super::{ActiveConnection, select_connection, tokens_equal};

    #[test]
    fn select_connection_never_falls_back_to_another_bot() {
        let (tx_b, _rx_b) = mpsc::channel(1);
        let mut connections = HashMap::new();
        connections.insert(
            2,
            ActiveConnection {
                self_id: Some("bot-b".to_owned()),
                tx: tx_b,
            },
        );

        // Requesting disconnected bot-a must NOT route to bot-b.
        assert!(select_connection(&connections, Some("bot-a")).is_none());
        // Requesting bot-b succeeds.
        assert_eq!(select_connection(&connections, Some("bot-b")).unwrap().0, 2);

        // An unidentified connection (e.g. fresh ForwardWS) can serve as fallback.
        let (tx_unid, _rx_unid) = mpsc::channel(1);
        connections.insert(
            3,
            ActiveConnection {
                self_id: None,
                tx: tx_unid,
            },
        );
        assert_eq!(select_connection(&connections, Some("bot-a")).unwrap().0, 3);
    }

    #[test]
    fn tokens_equal_compares_in_constant_time() {
        assert!(tokens_equal("secret-123", "secret-123"));
        assert!(!tokens_equal("secret-123", "secret-124"));
        assert!(!tokens_equal("short", "longer-secret"));
    }
}
