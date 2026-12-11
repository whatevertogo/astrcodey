//! QQ Official Bot HTTP Webhook server and WebSocket Gateway transport.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use astrcode_extension_sdk::extension::ExtensionTasks;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{Sink, SinkExt, StreamExt};
use parking_lot::Mutex as ParkingMutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error as WsError, Message},
};
use tokio_util::sync::CancellationToken;

use super::{
    api::QqOfficialApi,
    crypto::{
        WEBHOOK_TIMESTAMP_TOLERANCE_SECS, is_fresh_webhook_timestamp, is_valid_validation_token,
        sign_validation_challenge, verify_webhook_signature,
    },
    protocol::{
        OP_CALLBACK_VALIDATION, OP_DISPATCH, OP_HEARTBEAT, OP_HEARTBEAT_ACK, OP_HELLO,
        OP_HTTP_CALLBACK_ACK, OP_IDENTIFY, OP_INVALID_SESSION, OP_RECONNECT, OP_RESUME,
        QqOfficialPayload, decode_dispatch_event,
    },
};
use crate::{
    EXTENSION_ID,
    config::QqOfficialChannelConfig,
    router::{AccessPolicy, ChannelRouter, ChannelSink},
    status::{
        ChannelHealthStateDto, ChannelStatusTracker, sanitize_secret, sanitize_url_and_secrets,
        sanitize_url_for_display, sleep_or_cancel,
    },
};

const DEDUP_TTL_SECS: u64 = WEBHOOK_TIMESTAMP_TOLERANCE_SECS;
const MAX_DEDUP_ENTRIES: usize = 4096;
const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;
const WS_CONNECT_TIMEOUT_SECS: u64 = 15;
const WS_HELLO_TIMEOUT_SECS: u64 = 15;
const WS_WRITE_TIMEOUT_SECS: u64 = 15;
const WS_CLOSE_TIMEOUT_SECS: u64 = 2;
const SIGNATURE_HEADER: &str = "X-Signature-Ed25519";
const TIMESTAMP_HEADER: &str = "X-Signature-Timestamp";

#[derive(Clone)]
pub(crate) struct QqOfficialDispatchContext {
    pub(crate) cfg: QqOfficialChannelConfig,
    pub(crate) app_id: String,
    pub(crate) client_secret: String,
    pub(crate) api: Arc<dyn QqOfficialApi>,
    pub(crate) router: Arc<ChannelRouter>,
    pub(crate) policy: AccessPolicy,
    pub(crate) sink: Arc<dyn ChannelSink>,
    pub(crate) status: Arc<ChannelStatusTracker>,
    pub(crate) tasks: ExtensionTasks,
    pub(crate) bot_id: Arc<ParkingMutex<Option<String>>>,
}

#[derive(Default)]
struct DedupState {
    entries: HashSet<String>,
    order: VecDeque<(String, Instant)>,
}

#[derive(Default)]
struct EventDeduplicator {
    state: ParkingMutex<DedupState>,
}

impl EventDeduplicator {
    fn is_duplicate(&self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let ttl = Duration::from_secs(DEDUP_TTL_SECS);
        let mut guard = self.state.lock();
        while let Some((_, ts)) = guard.order.front() {
            if now.saturating_duration_since(*ts) <= ttl {
                break;
            }
            if let Some((expired_id, _)) = guard.order.pop_front() {
                guard.entries.remove(&expired_id);
            }
        }
        if guard.entries.contains(event_id) {
            return true;
        }
        while guard.entries.len() >= MAX_DEDUP_ENTRIES {
            let Some((oldest_id, _)) = guard.order.pop_front() else {
                guard.entries.clear();
                break;
            };
            guard.entries.remove(&oldest_id);
        }
        let owned = event_id.to_owned();
        guard.entries.insert(owned.clone());
        guard.order.push_back((owned, now));
        false
    }
}

#[derive(Clone)]
struct WebhookState {
    ctx: QqOfficialDispatchContext,
    dedup: Arc<EventDeduplicator>,
}

pub(crate) async fn run_webhook(ctx: QqOfficialDispatchContext, shutdown: CancellationToken) {
    let Some((listener, bind_addr)) = ctx
        .status
        .bind_channel_listener(
            crate::origin::ChannelPlatform::QqOfficial,
            "qq official webhook",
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
        webhook_path = %ctx.cfg.webhook_path,
        sandbox = ctx.cfg.sandbox,
        "qq official webhook server listening"
    );
    if let Err(error) = run_webhook_with_listener(listener, ctx.clone(), shutdown).await {
        ctx.status.set_state_and_error(
            crate::origin::ChannelPlatform::QqOfficial,
            ChannelHealthStateDto::Error,
            Some(format!("webhook server: {error}")),
        );
        tracing::error!(
            extension_id = EXTENSION_ID,
            error = %error,
            "qq official webhook server exited with error"
        );
    }
}

pub(crate) async fn run_webhook_with_listener(
    listener: TcpListener,
    ctx: QqOfficialDispatchContext,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    let path = ctx.cfg.webhook_path.clone();
    let state = WebhookState {
        ctx,
        dedup: Arc::new(EventDeduplicator::default()),
    };
    let app = Router::new()
        .route(&path, post(handle_webhook_post))
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
        .with_state(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |dur| dur.as_secs())
}

async fn handle_webhook_post(
    State(state): State<WebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "webhook payload too large" })),
        )
            .into_response();
    }
    let Ok(payload) = serde_json::from_slice::<QqOfficialPayload>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid json" })),
        )
            .into_response();
    };

    if payload.op == OP_CALLBACK_VALIDATION {
        return handle_validation_request(&state.ctx.client_secret, &payload.d);
    }

    let timestamp = headers
        .get(TIMESTAMP_HEADER)
        .and_then(|val| val.to_str().ok());
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|val| val.to_str().ok());
    let Some(timestamp_str) = timestamp else {
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "rejected qq official webhook with missing timestamp header"
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing timestamp" })),
        )
            .into_response();
    };
    if !is_fresh_webhook_timestamp(
        timestamp_str.trim(),
        now_unix_secs(),
        WEBHOOK_TIMESTAMP_TOLERANCE_SECS,
    ) {
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "rejected qq official webhook with invalid or stale timestamp"
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid or stale timestamp" })),
        )
            .into_response();
    }
    if !verify_webhook_signature(
        &state.ctx.client_secret,
        Some(timestamp_str),
        signature,
        &body,
    ) {
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "rejected qq official webhook with invalid Ed25519 signature"
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid signature" })),
        )
            .into_response();
    }

    if let Some(event_id) = payload.id.as_deref()
        && state.dedup.is_duplicate(event_id)
    {
        return (
            StatusCode::OK,
            Json(json!({ "opcode": OP_HTTP_CALLBACK_ACK })),
        )
            .into_response();
    }

    if payload.op == OP_DISPATCH
        && let Some(event_type) = payload.t.as_deref()
    {
        dispatch_event(event_type, &payload.d, &state.ctx);
    }

    (
        StatusCode::OK,
        Json(json!({ "opcode": OP_HTTP_CALLBACK_ACK })),
    )
        .into_response()
}

fn handle_validation_request(secret: &str, data: &Value) -> Response {
    let Some(plain_token) = data.get("plain_token").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing plain_token" })),
        )
            .into_response();
    };
    if !is_valid_validation_token(plain_token) {
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "rejected qq official webhook op=13 with invalid plain_token"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid plain_token" })),
        )
            .into_response();
    }
    let Some(event_ts) = data.get("event_ts").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing event_ts" })),
        )
            .into_response();
    };
    if !is_fresh_webhook_timestamp(event_ts, now_unix_secs(), WEBHOOK_TIMESTAMP_TOLERANCE_SECS) {
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "rejected qq official webhook op=13 with invalid or stale event_ts"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid or stale event_ts" })),
        )
            .into_response();
    }
    match sign_validation_challenge(secret, event_ts, plain_token) {
        Ok(signature) => (
            StatusCode::OK,
            Json(json!({
                "plain_token": plain_token,
                "signature": signature,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": sanitize_secret(&error.to_string(), secret) })),
        )
            .into_response(),
    }
}

#[derive(Default)]
pub(crate) struct GatewayResumeState {
    pub(crate) session_id: Option<String>,
    pub(crate) last_seq: Option<u64>,
}

pub(crate) async fn run_websocket(ctx: QqOfficialDispatchContext, shutdown: CancellationToken) {
    let retry_delay = Duration::from_secs(ctx.cfg.reconnect_interval_secs.max(1));
    let mut resume = GatewayResumeState::default();

    loop {
        if shutdown.is_cancelled() {
            break;
        }
        let ws_url = match tokio::select! {
            () = shutdown.cancelled() => break,
            result = ctx.api.get_gateway_url() => result,
        } {
            Ok(url) => url,
            Err(error) => {
                let safe_error = sanitize_secret(&error.to_string(), &ctx.client_secret);
                ctx.status.set_state_and_error(
                    crate::origin::ChannelPlatform::QqOfficial,
                    ChannelHealthStateDto::Reconnecting,
                    Some(safe_error.clone()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %safe_error,
                    "failed to query qq official gateway url"
                );
                if !sleep_or_cancel(&shutdown, retry_delay).await {
                    break;
                }
                continue;
            },
        };

        match run_websocket_once(&ctx, &ws_url, &mut resume, &shutdown).await {
            Ok(()) if !shutdown.is_cancelled() => {
                ctx.status.set_state(
                    crate::origin::ChannelPlatform::QqOfficial,
                    ChannelHealthStateDto::Reconnecting,
                );
            },
            Ok(()) => {},
            Err(error) => {
                let safe_ws_url = sanitize_url_for_display(&ws_url);
                let safe_error = sanitize_url_and_secrets(&error, &ws_url, &[&ctx.client_secret]);
                ctx.status.set_state_and_error(
                    crate::origin::ChannelPlatform::QqOfficial,
                    ChannelHealthStateDto::Reconnecting,
                    Some(safe_error.clone()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    ws_url = %safe_ws_url,
                    error = %safe_error,
                    "qq official gateway connection ended"
                );
            },
        }

        if !sleep_or_cancel(&shutdown, retry_delay).await {
            break;
        }
    }
}

async fn send_gateway_message<S>(
    ws_sink: &mut S,
    msg: Message,
    shutdown: &CancellationToken,
) -> Result<bool, String>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(false),
        res = tokio::time::timeout(Duration::from_secs(WS_WRITE_TIMEOUT_SECS), ws_sink.send(msg)) => {
            match res {
                Ok(Ok(())) => Ok(true),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err(format!("gateway write timed out after {WS_WRITE_TIMEOUT_SECS}s")),
            }
        },
    }
}

async fn close_gateway_sink<S>(ws_sink: &mut S)
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_secs(WS_CLOSE_TIMEOUT_SECS), ws_sink.close()).await;
}

pub(crate) async fn run_websocket_once(
    ctx: &QqOfficialDispatchContext,
    ws_url: &str,
    resume: &mut GatewayResumeState,
    shutdown: &CancellationToken,
) -> Result<(), String> {
    let (ws_stream, _) = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(WS_CONNECT_TIMEOUT_SECS), connect_async(ws_url)) => {
            match result {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => {
                    return Err(sanitize_url_and_secrets(
                        &error.to_string(),
                        ws_url,
                        &[&ctx.client_secret],
                    ));
                },
                Err(_) => {
                    return Err(format!(
                        "gateway connect timed out after {WS_CONNECT_TIMEOUT_SECS}s"
                    ));
                },
            }
        },
    };

    let (mut ws_sink, mut ws_incoming) = ws_stream.split();
    let Some(heartbeat_ms) = wait_for_hello(&mut ws_incoming, shutdown).await? else {
        close_gateway_sink(&mut ws_sink).await;
        return Ok(());
    };

    let token = tokio::select! {
        biased;
        () = shutdown.cancelled() => {
            close_gateway_sink(&mut ws_sink).await;
            return Ok(());
        },
        result = ctx.api.access_token() => result.map_err(|error| error.to_string())?,
    };
    let handshake_payload = build_gateway_handshake(&token, ctx.cfg.intents_bitmask(), resume);
    if !send_gateway_message(
        &mut ws_sink,
        Message::text(handshake_payload.to_string()),
        shutdown,
    )
    .await
    .map_err(|error| {
        let safe = sanitize_url_and_secrets(&error, ws_url, &[&ctx.client_secret, &token]);
        format!("gateway identify send failed: {safe}")
    })? {
        close_gateway_sink(&mut ws_sink).await;
        return Ok(());
    }

    let mut heartbeat =
        tokio::time::interval(Duration::from_millis(heartbeat_ms.clamp(100, 120_000)));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut awaiting_heartbeat_ack = false;

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                close_gateway_sink(&mut ws_sink).await;
                return Ok(());
            },
            _ = heartbeat.tick() => {
                if awaiting_heartbeat_ack {
                    close_gateway_sink(&mut ws_sink).await;
                    return Err("gateway heartbeat ack timed out".to_owned());
                }
                let ping = json!({ "op": OP_HEARTBEAT, "d": resume.last_seq });
                if !send_gateway_message(&mut ws_sink, Message::text(ping.to_string()), shutdown)
                    .await
                    .map_err(|error| {
                        let safe = sanitize_url_and_secrets(
                            &error,
                            ws_url,
                            &[&ctx.client_secret, &token],
                        );
                        format!("gateway heartbeat failed: {safe}")
                    })?
                {
                    close_gateway_sink(&mut ws_sink).await;
                    return Ok(());
                }
                awaiting_heartbeat_ack = true;
            },
            incoming = ws_incoming.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    match handle_gateway_text(text.as_str(), ctx, resume) {
                        GatewayAction::Continue => {},
                        GatewayAction::HeartbeatAck => {
                            awaiting_heartbeat_ack = false;
                        },
                        GatewayAction::SendHeartbeat => {
                            let ping = json!({ "op": OP_HEARTBEAT, "d": resume.last_seq });
                            if !send_gateway_message(
                                &mut ws_sink,
                                Message::text(ping.to_string()),
                                shutdown,
                            )
                            .await
                            .map_err(|error| {
                                let safe = sanitize_url_and_secrets(
                                    &error,
                                    ws_url,
                                    &[&ctx.client_secret, &token],
                                );
                                format!("gateway heartbeat reply failed: {safe}")
                            })? {
                                close_gateway_sink(&mut ws_sink).await;
                                return Ok(());
                            }
                        },
                        GatewayAction::Reconnect => {
                            close_gateway_sink(&mut ws_sink).await;
                            return Ok(());
                        },
                        GatewayAction::InvalidSession => {
                            resume.session_id = None;
                            resume.last_seq = None;
                            close_gateway_sink(&mut ws_sink).await;
                            return Err("received invalid session (op=9)".to_owned());
                        },
                    }
                },
                Some(Ok(Message::Ping(data))) => {
                    if !matches!(
                        send_gateway_message(&mut ws_sink, Message::Pong(data), shutdown).await,
                        Ok(true)
                    ) {
                        close_gateway_sink(&mut ws_sink).await;
                        return Ok(());
                    }
                },
                Some(Ok(Message::Close(frame))) => {
                    let close_code = frame.as_ref().map(|f| u16::from(f.code));
                    if close_code == Some(4004) {
                        ctx.api.invalidate_token(Some(&token)).await;
                    }
                    if matches!(close_code, Some(4009 | 9001 | 9005)) {
                        resume.session_id = None;
                        resume.last_seq = None;
                    }
                    return Ok(());
                },
                Some(Ok(_)) => {},
                Some(Err(error)) => {
                    let safe = sanitize_url_and_secrets(
                        &error.to_string(),
                        ws_url,
                        &[&ctx.client_secret, &token],
                    );
                    return Err(format!("gateway stream error: {safe}"));
                },
                None => return Ok(()),
            },
        }
    }
}

async fn wait_for_hello<S>(
    ws_incoming: &mut S,
    shutdown: &CancellationToken,
) -> Result<Option<u64>, String>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WS_HELLO_TIMEOUT_SECS);
    loop {
        let next_frame = tokio::select! {
            biased;
            () = shutdown.cancelled() => return Ok(None),
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!(
                    "gateway timed out waiting for Hello (op=10) after {WS_HELLO_TIMEOUT_SECS}s"
                ));
            },
            item = ws_incoming.next() => item,
        };
        match next_frame {
            Some(Ok(Message::Text(text))) => {
                let payload: QqOfficialPayload = serde_json::from_str(text.as_str())
                    .map_err(|error| format!("invalid gateway hello json: {error}"))?;
                if payload.op == OP_HELLO {
                    let interval = payload
                        .d
                        .get("heartbeat_interval")
                        .and_then(Value::as_u64)
                        .unwrap_or(30_000);
                    return Ok(Some(interval));
                }
            },
            Some(Ok(Message::Close(_))) | None => {
                return Err("gateway closed before sending Hello (op=10)".to_owned());
            },
            Some(Ok(_)) => {},
            Some(Err(error)) => return Err(format!("gateway hello error: {error}")),
        }
    }
}

fn build_gateway_handshake(token: &str, intents: u32, resume: &GatewayResumeState) -> Value {
    if let Some(session_id) = resume.session_id.as_deref().filter(|id| !id.is_empty()) {
        json!({
            "op": OP_RESUME,
            "d": {
                "token": format!("QQBot {token}"),
                "session_id": session_id,
                "seq": resume.last_seq.unwrap_or(0),
            },
        })
    } else {
        json!({
            "op": OP_IDENTIFY,
            "d": {
                "token": format!("QQBot {token}"),
                "intents": intents,
                "shard": [0, 1],
            },
        })
    }
}

enum GatewayAction {
    Continue,
    HeartbeatAck,
    SendHeartbeat,
    Reconnect,
    InvalidSession,
}

fn handle_gateway_text(
    raw_text: &str,
    ctx: &QqOfficialDispatchContext,
    resume: &mut GatewayResumeState,
) -> GatewayAction {
    let Ok(payload) = serde_json::from_str::<QqOfficialPayload>(raw_text) else {
        tracing::debug!(
            extension_id = EXTENSION_ID,
            "ignored malformed qq official gateway frame"
        );
        return GatewayAction::Continue;
    };
    if let Some(seq) = payload.s.filter(|seq| *seq > 0) {
        resume.last_seq = Some(seq);
    }

    match payload.op {
        OP_DISPATCH => {
            let Some(event_type) = payload.t.as_deref() else {
                return GatewayAction::Continue;
            };
            match event_type {
                "READY" => {
                    resume.session_id = payload
                        .d
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(user_id) = payload
                        .d
                        .pointer("/user/id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        *ctx.bot_id.lock() = Some(user_id.to_owned());
                        ctx.status.set_qq_official_bot_id(user_id.to_owned());
                    }
                    ctx.status.set_state_and_error(
                        crate::origin::ChannelPlatform::QqOfficial,
                        ChannelHealthStateDto::Connected,
                        None,
                    );
                    tracing::info!(
                        extension_id = EXTENSION_ID,
                        session_id = ?resume.session_id,
                        "qq official gateway ready"
                    );
                },
                "RESUMED" => {
                    ctx.status.set_state_and_error(
                        crate::origin::ChannelPlatform::QqOfficial,
                        ChannelHealthStateDto::Connected,
                        None,
                    );
                    tracing::info!(extension_id = EXTENSION_ID, "qq official gateway resumed");
                },
                _ => dispatch_event(event_type, &payload.d, ctx),
            }
            GatewayAction::Continue
        },
        OP_HEARTBEAT => GatewayAction::SendHeartbeat,
        OP_RECONNECT => GatewayAction::Reconnect,
        OP_INVALID_SESSION => GatewayAction::InvalidSession,
        OP_HEARTBEAT_ACK => GatewayAction::HeartbeatAck,
        OP_HELLO => GatewayAction::Continue,
        _ => GatewayAction::Continue,
    }
}

fn dispatch_event(event_type: &str, data: &Value, ctx: &QqOfficialDispatchContext) {
    let known_bot_id = ctx.bot_id.lock().clone();
    if let Some(envelope) = decode_dispatch_event(
        event_type,
        data,
        &ctx.cfg.instance_id,
        &ctx.app_id,
        known_bot_id.as_deref(),
    ) {
        ctx.router.dispatch_background(
            &ctx.tasks,
            ctx.policy.clone(),
            Arc::clone(&ctx.sink),
            envelope,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{EventDeduplicator, MAX_DEDUP_ENTRIES};

    #[test]
    fn event_deduplicator_evicts_oldest_without_clearing_recent_entries() {
        let dedup = EventDeduplicator::default();
        for i in 0..MAX_DEDUP_ENTRIES {
            assert!(!dedup.is_duplicate(&format!("evt-{i}")));
        }
        // Inserting one more evicts only evt-0, keeping recent entries intact.
        assert!(!dedup.is_duplicate("evt-overflow"));
        assert!(
            dedup.is_duplicate(&format!("evt-{}", MAX_DEDUP_ENTRIES - 1)),
            "recent entry must remain deduplicated after capacity eviction"
        );
        assert!(
            !dedup.is_duplicate("evt-0"),
            "oldest entry should have been evicted"
        );
    }
}
