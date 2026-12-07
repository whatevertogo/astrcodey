//! WebSocket transport for ACP (Agent Client Protocol) at `GET /api/acp`.
//!
//! Bridges each upgraded WebSocket connection to [`crate::acp::serve_acp_connection`],
//! sharing the server's live [`ServerApp`] with HTTP/SSE and Desktop UI clients.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use agent_client_protocol::Lines;
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt, stream::SplitStream};
use tokio::sync::mpsc;

use super::HttpState;
use crate::{bootstrap::ServerApp, http::error_response};

const ERROR_ORIGIN_NOT_ALLOWED: &str = "origin_not_allowed";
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
    // Browsers do not run CORS preflight before WebSocket upgrades. Enforce the
    // same Origin allowlist as `CorsLayer` to prevent cross-site WebSocket
    // hijacking from arbitrary web pages while allowing non-browser ACP clients
    // that omit `Origin`.
    if let Some(origin) = headers.get(header::ORIGIN)
        && !state.allowed_origins.contains(origin)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            ERROR_ORIGIN_NOT_ALLOWED,
            "WebSocket origin is not allowed",
        );
    }

    if state.app.runtime().shutdown_token().is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_SERVER_SHUTTING_DOWN,
            "Server is shutting down",
        );
    }

    let server_app = Arc::clone(&state.app);
    ws.max_message_size(MAX_ACP_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_ACP_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve_acp_websocket(socket, server_app))
}

async fn serve_acp_websocket(socket: WebSocket, server_app: Arc<ServerApp>) {
    let (mut ws_tx, ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(WS_OUTBOUND_QUEUE_CAPACITY);
    let shutdown_token = server_app.runtime().shutdown_token().clone();

    let acp_fut = async move {
        let transport = Lines::new(ChannelLineSink::new(out_tx), WsLineStream(ws_rx));
        if let Err(error) = crate::acp::serve_acp_connection(server_app, transport).await {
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

type ReserveFuture = Pin<
    Box<dyn Future<Output = Result<mpsc::OwnedPermit<String>, mpsc::error::SendError<()>>> + Send>,
>;

struct ChannelLineSink {
    tx: Option<mpsc::Sender<String>>,
    permit: Option<mpsc::OwnedPermit<String>>,
    reserve_fut: Option<ReserveFuture>,
}

impl ChannelLineSink {
    fn new(tx: mpsc::Sender<String>) -> Self {
        Self {
            tx: Some(tx),
            permit: None,
            reserve_fut: None,
        }
    }
}

impl Sink<String> for ChannelLineSink {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.permit.is_some() {
            return Poll::Ready(Ok(()));
        }
        if self.reserve_fut.is_none() {
            let Some(tx) = self.tx.clone() else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "WebSocket writer closed",
                )));
            };
            self.reserve_fut = Some(Box::pin(tx.reserve_owned()));
        }
        let Some(fut) = self.reserve_fut.as_mut() else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WebSocket writer closed",
            )));
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(permit)) => {
                self.reserve_fut = None;
                self.permit = Some(permit);
                Poll::Ready(Ok(()))
            },
            Poll::Ready(Err(_)) => {
                self.reserve_fut = None;
                self.tx = None;
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "WebSocket writer closed",
                )))
            },
        }
    }

    fn start_send(mut self: Pin<&mut Self>, item: String) -> Result<(), Self::Error> {
        let Some(permit) = self.permit.take() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WebSocket writer not ready",
            ));
        };
        permit.send(item);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.permit = None;
        self.reserve_fut = None;
        self.tx = None;
        Poll::Ready(Ok(()))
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
