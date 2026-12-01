//! QQ Official Bot HTTP Webhook server and WebSocket Gateway transport.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use astrcode_extension_sdk::extension::ExtensionTasks;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as ParkingMutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use super::{
    api::QqOfficialApi,
    crypto::{sign_validation_challenge, verify_webhook_signature},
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
        ChannelHealthStateDto, ChannelStatusTracker, bind_tcp_listener_with_retry,
        format_host_port, sanitize_secret,
    },
};

const DEDUP_TTL_SECS: u64 = 60;
const MAX_DEDUP_ENTRIES: usize = 4096;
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
struct EventDeduplicator {
    seen: ParkingMutex<HashMap<String, Instant>>,
}

impl EventDeduplicator {
    fn is_duplicate(&self, event_id: &str) -> bool {
        if event_id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut guard = self.seen.lock();
        guard.retain(|_, ts| {
            now.saturating_duration_since(*ts) <= Duration::from_secs(DEDUP_TTL_SECS)
        });
        if guard.contains_key(event_id) {
            return true;
        }
        if guard.len() >= MAX_DEDUP_ENTRIES {
            guard.clear();
        }
        guard.insert(event_id.to_owned(), now);
        false
    }
}

#[derive(Clone)]
struct WebhookState {
    ctx: QqOfficialDispatchContext,
    dedup: Arc<EventDeduplicator>,
}

pub(crate) async fn run_webhook(ctx: QqOfficialDispatchContext, shutdown: CancellationToken) {
    let bind_addr = format_host_port(&ctx.cfg.listen_host, ctx.cfg.listen_port);
    let listener = match bind_tcp_listener_with_retry(
        &ctx.cfg.listen_host,
        ctx.cfg.listen_port,
        ctx.cfg.reconnect_interval_secs,
        &shutdown,
        |error| {
            ctx.status
                .set_qq_official_state(ChannelHealthStateDto::Reconnecting);
            ctx.status
                .set_qq_official_error(Some(format!("bind {bind_addr}: {error}")));
            tracing::warn!(
                extension_id = EXTENSION_ID,
                bind_addr = %bind_addr,
                error = %error,
                "qq official webhook bind address in use; retrying"
            );
        },
    )
    .await
    {
        Ok(listener) => listener,
        Err(error) => {
            if !shutdown.is_cancelled() {
                ctx.status
                    .set_qq_official_state(ChannelHealthStateDto::Error);
                ctx.status
                    .set_qq_official_error(Some(format!("bind {bind_addr}: {error}")));
                tracing::error!(
                    extension_id = EXTENSION_ID,
                    bind_addr = %bind_addr,
                    error = %error,
                    "qq official webhook bind failed"
                );
            }
            return;
        },
    };
    ctx.status
        .set_qq_official_state(ChannelHealthStateDto::Listening);
    ctx.status.set_qq_official_error(None);
    tracing::info!(
        extension_id = EXTENSION_ID,
        bind_addr = %bind_addr,
        webhook_path = %ctx.cfg.webhook_path,
        sandbox = ctx.cfg.sandbox,
        "qq official webhook server listening"
    );
    if let Err(error) = run_webhook_with_listener(listener, ctx.clone(), shutdown).await {
        ctx.status
            .set_qq_official_state(ChannelHealthStateDto::Error);
        ctx.status
            .set_qq_official_error(Some(format!("webhook server: {error}")));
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
        .with_state(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
}

async fn handle_webhook_post(
    State(state): State<WebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
    if !verify_webhook_signature(&state.ctx.client_secret, timestamp, signature, &body) {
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
    let event_ts = data
        .get("event_ts")
        .and_then(Value::as_str)
        .unwrap_or_default();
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
            Json(json!({ "error": error.to_string() })),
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
                ctx.status
                    .set_qq_official_state(ChannelHealthStateDto::Reconnecting);
                ctx.status.set_qq_official_error(Some(safe_error.clone()));
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %safe_error,
                    "failed to query qq official gateway url"
                );
                if !wait_retry(&shutdown, retry_delay).await {
                    break;
                }
                continue;
            },
        };

        match run_websocket_once(&ctx, &ws_url, &mut resume, &shutdown).await {
            Ok(()) if !shutdown.is_cancelled() => {
                ctx.status
                    .set_qq_official_state(ChannelHealthStateDto::Reconnecting);
            },
            Ok(()) => {},
            Err(error) => {
                let safe_error = sanitize_secret(&error, &ctx.client_secret);
                ctx.status
                    .set_qq_official_state(ChannelHealthStateDto::Reconnecting);
                ctx.status.set_qq_official_error(Some(safe_error.clone()));
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    ws_url = %ws_url,
                    error = %safe_error,
                    "qq official gateway connection ended"
                );
            },
        }

        if !wait_retry(&shutdown, retry_delay).await {
            break;
        }
    }
}

pub(crate) async fn run_websocket_once(
    ctx: &QqOfficialDispatchContext,
    ws_url: &str,
    resume: &mut GatewayResumeState,
    shutdown: &CancellationToken,
) -> Result<(), String> {
    let (ws_stream, _) = tokio::select! {
        () = shutdown.cancelled() => return Ok(()),
        result = connect_async(ws_url) => result.map_err(|error| error.to_string())?,
    };

    let (mut ws_sink, mut ws_incoming) = ws_stream.split();
    let Some(heartbeat_ms) = wait_for_hello(&mut ws_incoming, shutdown).await? else {
        return Ok(());
    };

    let token = tokio::select! {
        () = shutdown.cancelled() => return Ok(()),
        result = ctx.api.access_token() => result.map_err(|error| error.to_string())?,
    };
    let handshake_payload = build_gateway_handshake(&token, ctx.cfg.intents_bitmask(), resume);
    ws_sink
        .send(Message::text(handshake_payload.to_string()))
        .await
        .map_err(|error| format!("gateway identify send failed: {error}"))?;

    let mut heartbeat =
        tokio::time::interval(Duration::from_millis(heartbeat_ms.clamp(100, 120_000)));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _ = ws_sink.close().await;
                return Ok(());
            },
            _ = heartbeat.tick() => {
                let ping = json!({ "op": OP_HEARTBEAT, "d": resume.last_seq });
                ws_sink
                    .send(Message::text(ping.to_string()))
                    .await
                    .map_err(|error| format!("gateway heartbeat failed: {error}"))?;
            },
            incoming = ws_incoming.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    match handle_gateway_text(text.as_str(), ctx, resume) {
                        GatewayAction::Continue => {},
                        GatewayAction::SendHeartbeat => {
                            let ping = json!({ "op": OP_HEARTBEAT, "d": resume.last_seq });
                            ws_sink
                                .send(Message::text(ping.to_string()))
                                .await
                                .map_err(|error| format!("gateway heartbeat reply failed: {error}"))?;
                        },
                        GatewayAction::Reconnect => return Ok(()),
                        GatewayAction::InvalidSession => {
                            resume.session_id = None;
                            resume.last_seq = None;
                            return Err("received invalid session (op=9)".to_owned());
                        },
                    }
                },
                Some(Ok(Message::Ping(data))) => {
                    if ws_sink.send(Message::Pong(data)).await.is_err() {
                        return Ok(());
                    }
                },
                Some(Ok(Message::Close(frame))) => {
                    let close_code = frame.as_ref().map(|f| u16::from(f.code));
                    if close_code == Some(4004) {
                        ctx.api.invalidate_token().await;
                    }
                    if matches!(close_code, Some(4009 | 9001 | 9005)) {
                        resume.session_id = None;
                        resume.last_seq = None;
                    }
                    return Ok(());
                },
                Some(Ok(_)) => {},
                Some(Err(error)) => return Err(format!("gateway stream error: {error}")),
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
    loop {
        let next_frame = tokio::select! {
            () = shutdown.cancelled() => return Ok(None),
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
                    ctx.status
                        .set_qq_official_state(ChannelHealthStateDto::Connected);
                    ctx.status.set_qq_official_error(None);
                    tracing::info!(
                        extension_id = EXTENSION_ID,
                        session_id = ?resume.session_id,
                        "qq official gateway ready"
                    );
                },
                "RESUMED" => {
                    ctx.status
                        .set_qq_official_state(ChannelHealthStateDto::Connected);
                    ctx.status.set_qq_official_error(None);
                    tracing::info!(extension_id = EXTENSION_ID, "qq official gateway resumed");
                },
                _ => dispatch_event(event_type, &payload.d, ctx),
            }
            GatewayAction::Continue
        },
        OP_HEARTBEAT => GatewayAction::SendHeartbeat,
        OP_RECONNECT => GatewayAction::Reconnect,
        OP_INVALID_SESSION => GatewayAction::InvalidSession,
        OP_HEARTBEAT_ACK | OP_HELLO => GatewayAction::Continue,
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

async fn wait_retry(shutdown: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}
