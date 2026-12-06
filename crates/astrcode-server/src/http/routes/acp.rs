//! WebSocket transport for ACP (Agent Client Protocol) at `GET /api/acp`.
//!
//! Bridges each upgraded WebSocket connection to [`crate::acp::serve_acp_connection`],
//! sharing the server's live [`ServerApp`] with HTTP/SSE and Desktop UI clients.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use agent_client_protocol::Lines;
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::{
    Sink, Stream, StreamExt,
    stream::{SplitSink, SplitStream},
};

use super::HttpState;
use crate::{bootstrap::ServerApp, http::error_response};

/// Upper bound for a single ACP JSON-RPC WebSocket message.
///
/// Matches the HTTP prompt body budget (text + base64 image/resource attachments +
/// JSON-RPC envelope headroom) so `promptCapabilities.{image,embeddedContext}` payloads
/// work identically over WebSocket.
const MAX_ACP_WS_MESSAGE_BYTES: usize = astrcode_runtime::turn_scheduler::MAX_PROMPT_TEXT_BYTES
    + astrcode_core::message_attachment::MAX_ATTACHMENTS
        * astrcode_core::message_attachment::MAX_ATTACHMENT_WIRE_CONTENT_BYTES
    + 64 * 1024;

pub(in crate::http) async fn upgrade_acp_websocket(
    State(state): State<HttpState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Browsers do not run CORS preflight before WebSocket upgrades. Enforce the
    // same Origin allowlist as `CorsLayer` to prevent cross-site WebSocket
    // hijacking from arbitrary web pages while allowing non-browser ACP clients
    // that omit `Origin`.
    if let Some(origin) = headers.get(header::ORIGIN)
        && !state.allowed_origins.contains(origin)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            "WebSocket origin is not allowed",
        );
    }

    if state.app.runtime().shutdown_token().is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_shutting_down",
            "Server is shutting down",
        );
    }

    let server_app = Arc::clone(&state.app);
    ws.max_message_size(MAX_ACP_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_ACP_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve_acp_websocket(socket, server_app))
}

async fn serve_acp_websocket(socket: WebSocket, server_app: Arc<ServerApp>) {
    let (ws_tx, ws_rx) = socket.split();
    let transport = Lines::new(WsLineSink(ws_tx), WsLineStream(ws_rx));
    if let Err(error) = crate::acp::serve_acp_connection(server_app, transport).await {
        tracing::debug!(%error, "ACP WebSocket connection ended");
    }
}

struct WsLineSink(SplitSink<WebSocket, Message>);

impl Sink<String> for WsLineSink {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0)
            .poll_ready(cx)
            .map_err(io::Error::other)
    }

    fn start_send(mut self: Pin<&mut Self>, item: String) -> Result<(), Self::Error> {
        Pin::new(&mut self.0)
            .start_send(Message::Text(item.into()))
            .map_err(io::Error::other)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0)
            .poll_flush(cx)
            .map_err(io::Error::other)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0)
            .poll_close(cx)
            .map_err(io::Error::other)
    }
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
