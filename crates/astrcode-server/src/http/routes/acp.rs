//! WebSocket transport for ACP (Agent Client Protocol) at `GET /api/acp`.
//!
//! Bridges each upgraded WebSocket connection to [`crate::acp::serve_acp_connection`],
//! sharing the server's live [`RuntimeApp`] with HTTP/SSE and Desktop UI clients.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use agent_client_protocol::Lines;
use astrcode_protocol::http::DaemonClientKindDto;
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures_util::{SinkExt, Stream, StreamExt, stream::SplitStream};
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use super::HttpState;
use crate::{
    bootstrap::RuntimeApp,
    http::{
        ConversationTimelineReader, auth::reject_disallowed_ws_origin, daemon::DaemonLeaseGuard,
        error_response,
    },
};

const ERROR_SERVER_SHUTTING_DOWN: &str = "server_shutting_down";
const WS_OUTBOUND_QUEUE_CAPACITY: usize = 64;
const WS_CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// Worst-case RFC 8259 JSON string escaping expansion (`\u0000` = 6 bytes per ASCII control byte).
const JSON_ESCAPE_EXPANSION_FACTOR: usize = 6;

/// Upper bound for a single ACP JSON-RPC WebSocket message.
///
/// Extends [`crate::http::server::MAX_PROMPT_HTTP_BODY_BYTES`] with worst-case JSON
/// string-escaping headroom for `MAX_PROMPT_TEXT_BYTES` so any decoded prompt within
/// the text/attachment budget reaches ACP validation instead of failing at the
/// WebSocket frame layer. Decoded text and attachment caps remain enforced by
/// `validate_attachments` and `TurnScheduler`.
const MAX_ACP_WS_MESSAGE_BYTES: usize = crate::http::server::MAX_PROMPT_HTTP_BODY_BYTES
    + (JSON_ESCAPE_EXPANSION_FACTOR - 1) * astrcode_runtime::turn_scheduler::MAX_PROMPT_TEXT_BYTES;

pub(in crate::http) async fn upgrade_acp_websocket(
    State(state): State<HttpState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(rejection) = reject_disallowed_ws_origin(&state, &headers) {
        return rejection;
    }

    if state.app.runtime().shutdown_token().is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_SERVER_SHUTTING_DOWN,
            "Server is shutting down",
        );
    }

    let Ok(lease) = state.daemon.try_acquire_lease(DaemonClientKindDto::Acp) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "daemon_shutting_down",
            "Daemon is shutting down",
        );
    };

    let server_app = Arc::clone(&state.app);
    let timeline = Arc::clone(&state.conversation_timeline);
    ws.max_message_size(MAX_ACP_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_ACP_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve_acp_websocket(socket, server_app, timeline, lease))
}

async fn serve_acp_websocket(
    socket: WebSocket,
    server_app: Arc<RuntimeApp>,
    timeline: Arc<dyn ConversationTimelineReader>,
    _lease: DaemonLeaseGuard,
) {
    let (mut ws_tx, ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(WS_OUTBOUND_QUEUE_CAPACITY);
    let shutdown_token = server_app.runtime().shutdown_token().clone();

    let acp_fut = async move {
        let out_sink = PollSender::new(out_tx)
            .sink_map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "WebSocket writer closed"));
        let transport = Lines::new(out_sink, WsLineStream(ws_rx));
        if let Err(error) =
            crate::acp::serve_acp_connection(server_app, Some(timeline), transport).await
        {
            tracing::debug!(%error, "ACP WebSocket connection ended");
        }
    };

    let writer_fut = async move {
        while let Some(line) = out_rx.recv().await {
            if ws_tx.send(Message::Text(line.into())).await.is_err() {
                return;
            }
        }
        // `out_tx` dropped (normal exit or server shutdown): complete a clean WebSocket
        // close handshake instead of abruptly dropping the TCP stream.
        let close_frame = shutdown_token.is_cancelled().then(|| CloseFrame {
            code: close_code::AWAY,
            reason: "server shutting down".into(),
        });
        let _ = tokio::time::timeout(WS_CLOSE_FLUSH_TIMEOUT, async {
            let _ = ws_tx.send(Message::Close(close_frame)).await;
            let _ = ws_tx.close().await;
        })
        .await;
    };

    tokio::join!(acp_fut, writer_fut);
}

struct WsLineStream(SplitStream<WebSocket>);

impl Stream for WsLineStream {
    type Item = io::Result<String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match Pin::new(&mut self.0).poll_next(cx) {
                Poll::Ready(Some(Ok(Message::Text(text)))) => {
                    return Poll::Ready(Some(Ok(text.to_string())));
                },
                Poll::Ready(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
                Poll::Ready(Some(Ok(Message::Close(_)))) | Poll::Ready(None) => {
                    return Poll::Ready(None);
                },
                Poll::Ready(Some(Ok(Message::Binary(_)))) => {
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ACP WebSocket transport expects UTF-8 text frames",
                    ))));
                },
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Some(Err(io::Error::other(error))));
                },
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}
