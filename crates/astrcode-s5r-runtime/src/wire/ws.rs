//! WebSocket framing transport for S5R 3.0 remote extensions.
//!
//! Each WebSocket Text (UTF-8 JSON) or Binary message carries one complete S5R
//! `WireMessage` JSON payload without stdio decimal length prefixes. Both sides
//! enforce [`MAX_FRAME_BYTES`] (16 MiB) at the tungstenite parser boundary and
//! negotiate [`S5R_WS_SUBPROTOCOL`] (`astrcode-s5r-v3`).

use std::{
    collections::BTreeMap,
    io,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::Mutex,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_hdr_async_with_config, connect_async_with_config,
    tungstenite::{
        ClientRequestBuilder, Error as WsError, Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::{
            HeaderValue, Response as HttpResponse, StatusCode, Uri, header::SEC_WEBSOCKET_PROTOCOL,
        },
        protocol::WebSocketConfig,
    },
};

use super::frame::{FrameError, FrameTransport, MAX_FRAME_BYTES};

/// WebSocket subprotocol negotiated during the HTTP Upgrade handshake.
pub const S5R_WS_SUBPROTOCOL: &str = "astrcode-s5r-v3";

const WS_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_DATA_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_WS_PATH: &str = "/s5r";

/// Client-side S5R WebSocket transport (outbound TCP or TLS connection).
pub type ClientWsTransport = WebSocketFrameTransport<MaybeTlsStream<TcpStream>>;

/// Outbound WebSocket connection parameters for an S5R host.
#[derive(Debug, Clone)]
pub struct WsClientConfig {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub connect_timeout: Duration,
}

/// Inbound WebSocket upgrade validation parameters for an S5R worker server.
#[derive(Debug, Clone)]
pub struct WsAcceptConfig {
    pub path: String,
    pub bearer_token: Option<String>,
    pub handshake_timeout: Duration,
}

impl Default for WsAcceptConfig {
    fn default() -> Self {
        Self {
            path: DEFAULT_WS_PATH.to_owned(),
            bearer_token: None,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        }
    }
}

/// Errors produced while establishing a WebSocket S5R connection.
#[derive(Debug, thiserror::Error)]
pub enum WsTransportError {
    #[error("invalid WebSocket URL: {0}")]
    InvalidUrl(String),
    #[error("invalid WebSocket handshake header '{name}': {reason}")]
    InvalidHeader { name: String, reason: String },
    #[error("WebSocket handshake timed out after {timeout_ms}ms")]
    Timeout { timeout_ms: u64 },
    #[error("WebSocket handshake rejected: {0}")]
    Handshake(String),
    #[error("WebSocket I/O error: {0}")]
    Io(String),
}

fn s5r_ws_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_FRAME_BYTES);
    config.max_frame_size = Some(MAX_FRAME_BYTES);
    config
}

/// [`FrameTransport`] backed by an established WebSocket stream.
pub struct WebSocketFrameTransport<S> {
    reader: Mutex<SplitStream<WebSocketStream<S>>>,
    writer: Mutex<SplitSink<WebSocketStream<S>, Message>>,
    inbound_activity: AtomicU64,
    closed: AtomicBool,
}

impl<S> WebSocketFrameTransport<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    pub fn from_stream(stream: WebSocketStream<S>) -> Self {
        let (writer, reader) = stream.split();
        Self {
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            inbound_activity: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    fn record_inbound_activity(&self) {
        self.inbound_activity.fetch_add(1, Ordering::AcqRel);
    }

    /// Strictly monotonic count of inbound WebSocket data and control frames
    /// (including `Pong`) received since connection establishment.
    pub fn inbound_activity_count(&self) -> u64 {
        self.inbound_activity.load(Ordering::Acquire)
    }

    async fn send_control(&self, message: Message, label: &'static str) -> Result<(), FrameError> {
        let mut writer = self.writer.lock().await;
        match tokio::time::timeout(WS_CONTROL_WRITE_TIMEOUT, writer.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(map_ws_error(error)),
            Err(_) => Err(FrameError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out sending WebSocket {label}"),
            ))),
        }
    }

    /// Sends a WebSocket `Ping` control frame with a bounded write timeout.
    pub async fn send_ping(&self) -> Result<(), FrameError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(FrameError::Closed);
        }
        self.send_control(Message::Ping(Vec::new().into()), "Ping")
            .await
    }

    /// Sends a WebSocket `Close` frame and shuts down the write half cleanly. Idempotent.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut writer = self.writer.lock().await;
        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, writer.send(Message::Close(None))).await;
        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, writer.close()).await;
    }

    fn accept_data_frame(&self, bytes: &[u8]) -> Result<Vec<u8>, FrameError> {
        self.record_inbound_activity();
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge {
                size: bytes.len(),
                max: MAX_FRAME_BYTES,
            });
        }
        Ok(bytes.to_vec())
    }
}

#[async_trait::async_trait]
impl<S> FrameTransport for WebSocketFrameTransport<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    async fn read_frame(&self) -> Result<Vec<u8>, FrameError> {
        let mut reader = self.reader.lock().await;
        loop {
            match reader.next().await {
                Some(Ok(Message::Text(text))) => {
                    return self.accept_data_frame(text.as_bytes());
                },
                Some(Ok(Message::Binary(data))) => {
                    return self.accept_data_frame(&data);
                },
                Some(Ok(Message::Ping(payload))) => {
                    self.record_inbound_activity();
                    self.send_control(Message::Pong(payload), "Pong").await?;
                },
                Some(Ok(Message::Pong(_))) => {
                    self.record_inbound_activity();
                },
                Some(Ok(Message::Close(_))) | None => {
                    self.closed.store(true, Ordering::Release);
                    return Err(FrameError::Closed);
                },
                Some(Ok(Message::Frame(_))) => {},
                Some(Err(error)) => return Err(map_ws_error(error)),
            }
        }
    }

    async fn write_frame(&self, payload: &[u8]) -> Result<(), FrameError> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge {
                size: payload.len(),
                max: MAX_FRAME_BYTES,
            });
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(FrameError::Closed);
        }
        let message = match std::str::from_utf8(payload) {
            Ok(text) => Message::Text(text.into()),
            Err(_) => Message::Binary(payload.to_vec().into()),
        };
        let mut writer = self.writer.lock().await;
        match tokio::time::timeout(WS_DATA_WRITE_TIMEOUT, writer.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(map_ws_error(error)),
            Err(_) => Err(FrameError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out writing WebSocket data frame",
            ))),
        }
    }
}

/// Connects an S5R host to a remote WebSocket worker endpoint.
///
/// Enforces `ws://` / `wss://`, negotiates [`S5R_WS_SUBPROTOCOL`], applies
/// [`MAX_FRAME_BYTES`] limits, and redacts secrets/query strings from errors.
pub async fn connect_ws(config: &WsClientConfig) -> Result<ClientWsTransport, WsTransportError> {
    let uri: Uri = config.url.parse().map_err(
        |error: tokio_tungstenite::tungstenite::http::uri::InvalidUri| {
            WsTransportError::InvalidUrl(error.to_string())
        },
    )?;
    if !uri.scheme_str().is_some_and(|scheme| {
        scheme.eq_ignore_ascii_case("ws") || scheme.eq_ignore_ascii_case("wss")
    }) {
        return Err(WsTransportError::InvalidUrl(
            "scheme must be ws:// or wss://".into(),
        ));
    }
    let Some(authority) = uri.authority() else {
        return Err(WsTransportError::InvalidUrl(
            "URL must include a non-empty host".into(),
        ));
    };
    if authority.as_str().contains('@') {
        return Err(WsTransportError::InvalidUrl(
            "URL must not embed credentials".into(),
        ));
    }
    let mut builder = ClientRequestBuilder::new(uri).with_sub_protocol(S5R_WS_SUBPROTOCOL);
    for (name, value) in &config.headers {
        validate_outbound_header(name, value)?;
        builder = builder.with_header(name, value);
    }

    let timeout_ms = u64::try_from(config.connect_timeout.as_millis()).unwrap_or(u64::MAX);
    let (stream, response) = match tokio::time::timeout(
        config.connect_timeout,
        connect_async_with_config(builder, Some(s5r_ws_config()), false),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(error)) => {
            return Err(map_connect_error(
                error,
                &config.url,
                config.headers.values(),
            ));
        },
        Err(_) => return Err(WsTransportError::Timeout { timeout_ms }),
    };

    let negotiated = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    if negotiated != Some(S5R_WS_SUBPROTOCOL) {
        WebSocketFrameTransport::from_stream(stream).close().await;
        return Err(WsTransportError::Handshake(format!(
            "server did not negotiate required subprotocol '{S5R_WS_SUBPROTOCOL}' (got {:?})",
            negotiated
        )));
    }

    Ok(WebSocketFrameTransport::from_stream(stream))
}

/// Accepts an inbound WebSocket upgrade for an S5R worker server.
///
/// Validates the request path, optional Bearer token (constant-time HMAC), and
/// required [`S5R_WS_SUBPROTOCOL`] header before upgrading the stream.
pub async fn accept_ws<S>(
    stream: S,
    config: &WsAcceptConfig,
) -> Result<WebSocketFrameTransport<S>, WsTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let expected_path = normalize_ws_path(&config.path).to_owned();
    let expected_token = config
        .bearer_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);

    // tungstenite's `Callback` trait mandates unboxed `ErrorResponse` (136 bytes).
    #[allow(clippy::result_large_err)]
    let handshake = accept_hdr_async_with_config(
        stream,
        move |req: &Request, mut res: Response| {
            validate_inbound_upgrade(req, &mut res, &expected_path, expected_token.as_deref())?;
            Ok(res)
        },
        Some(s5r_ws_config()),
    );

    let timeout_ms = u64::try_from(config.handshake_timeout.as_millis()).unwrap_or(u64::MAX);
    let ws_stream = match tokio::time::timeout(config.handshake_timeout, handshake).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(WsError::Http(response))) => {
            return Err(WsTransportError::Handshake(format!(
                "upgrade rejected with HTTP {}",
                response.status()
            )));
        },
        Ok(Err(error)) => return Err(WsTransportError::Handshake(error.to_string())),
        Err(_) => return Err(WsTransportError::Timeout { timeout_ms }),
    };

    Ok(WebSocketFrameTransport::from_stream(ws_stream))
}

#[allow(clippy::result_large_err)]
fn validate_inbound_upgrade(
    req: &Request,
    res: &mut Response,
    expected_path: &str,
    expected_token: Option<&str>,
) -> Result<(), ErrorResponse> {
    if normalize_ws_path(req.uri().path()) != expected_path {
        return Err(handshake_error_response(
            StatusCode::NOT_FOUND,
            "unexpected S5R WebSocket path",
        ));
    }

    if let Some(expected) = expected_token {
        let provided = extract_bearer_token(req);
        if !provided
            .as_deref()
            .is_some_and(|token| tokens_equal(expected, token))
        {
            return Err(handshake_error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
            ));
        }
    }

    let offers_s5r = req
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|list| list.split(','))
        .any(|proto| proto.trim() == S5R_WS_SUBPROTOCOL);
    if !offers_s5r {
        return Err(handshake_error_response(
            StatusCode::BAD_REQUEST,
            "missing required Sec-WebSocket-Protocol: astrcode-s5r-v3",
        ));
    }
    res.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(S5R_WS_SUBPROTOCOL),
    );
    Ok(())
}

fn handshake_error_response(status: StatusCode, body: &'static str) -> ErrorResponse {
    HttpResponse::builder()
        .status(status)
        .body(Some(body.to_owned()))
        .unwrap_or_else(|_| HttpResponse::new(Some(body.to_owned())))
}

fn normalize_ws_path(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        "/"
    } else {
        trimmed.trim_end_matches('/')
    }
}

fn extract_bearer_token(req: &Request) -> Option<String> {
    let auth = req.headers().get("Authorization")?.to_str().ok()?.trim();
    let (scheme, rest) = auth.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn tokens_equal(expected: &str, actual: &str) -> bool {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"astrcode-s5r-ws-bearer-token");
    let expected_tag = ring::hmac::sign(&key, expected.as_bytes());
    ring::hmac::verify(&key, actual.as_bytes(), expected_tag.as_ref()).is_ok()
}

fn validate_outbound_header(name: &str, value: &str) -> Result<(), WsTransportError> {
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "host" | "upgrade" | "connection")
        || lower.starts_with("sec-websocket-")
    {
        return Err(WsTransportError::InvalidHeader {
            name: name.to_owned(),
            reason: "cannot override reserved WebSocket handshake header".into(),
        });
    }
    if tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(name.as_bytes())
        .is_err()
    {
        return Err(WsTransportError::InvalidHeader {
            name: name.to_owned(),
            reason: "invalid HTTP header name".into(),
        });
    }
    if HeaderValue::from_str(value).is_err() {
        return Err(WsTransportError::InvalidHeader {
            name: name.to_owned(),
            reason: "invalid HTTP header value".into(),
        });
    }
    Ok(())
}

fn map_connect_error<'a>(
    error: WsError,
    raw_url: &str,
    header_values: impl Iterator<Item = &'a String>,
) -> WsTransportError {
    let message = match &error {
        WsError::Http(response) => format!("HTTP status {}", response.status()),
        other => sanitize_error_text(&other.to_string(), raw_url, header_values),
    };
    match error {
        WsError::Http(_) | WsError::Protocol(_) => WsTransportError::Handshake(message),
        _ => WsTransportError::Io(message),
    }
}

fn sanitize_error_text<'a>(
    message: &str,
    raw_url: &str,
    secrets: impl Iterator<Item = &'a String>,
) -> String {
    let mut sanitized = message.to_owned();
    let safe_url = raw_url.split(['?', '#']).next().unwrap_or(raw_url);
    if raw_url != safe_url {
        sanitized = sanitized.replace(raw_url, safe_url);
    }
    for secret in secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 {
            sanitized = sanitized.replace(trimmed, "<redacted>");
        }
    }
    sanitized
}

fn map_ws_error(error: WsError) -> FrameError {
    match error {
        WsError::ConnectionClosed | WsError::AlreadyClosed => FrameError::Closed,
        WsError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => FrameError::Closed,
        WsError::Capacity(capacity) => match capacity {
            tokio_tungstenite::tungstenite::error::CapacityError::MessageTooLong {
                size,
                max_size,
            } => FrameError::TooLarge {
                size,
                max: max_size,
            },
            other => FrameError::Io(io::Error::other(other.to_string())),
        },
        WsError::Io(io_err) => FrameError::Io(io_err),
        other => FrameError::Io(io::Error::other(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_ws_server(
        config: WsAcceptConfig,
    ) -> (
        String,
        tokio::task::JoinHandle<Result<WebSocketFrameTransport<TcpStream>, WsTransportError>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let path = normalize_ws_path(&config.path).to_owned();
        let url = format!("ws://{addr}{path}");
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept_ws(stream, &config).await
        });
        (url, handle)
    }

    #[tokio::test]
    async fn ws_frame_transport_exchanges_text_binary_ping_and_close() {
        let (url, server_task) = spawn_ws_server(WsAcceptConfig {
            path: "/s5r".into(),
            bearer_token: Some("top-secret-token".into()),
            handshake_timeout: Duration::from_secs(5),
        })
        .await;

        let client = connect_ws(&WsClientConfig {
            url,
            headers: BTreeMap::from([("Authorization".into(), "Bearer top-secret-token".into())]),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .expect("client connect");
        let server = server_task.await.unwrap().expect("server accept");

        client.write_frame(br#"{"type":"ping"}"#).await.unwrap();
        assert_eq!(server.read_frame().await.unwrap(), br#"{"type":"ping"}"#);

        // Non-UTF-8 binary payload still round-trips cleanly.
        let binary = vec![0xff, 0x00, 0xfe, 0x42];
        server.write_frame(&binary).await.unwrap();
        assert_eq!(client.read_frame().await.unwrap(), binary);

        // Ping from client is transparently answered with Pong while server reads next frame.
        let before_activity = client.inbound_activity_count();
        client.send_ping().await.unwrap();
        let server_read = tokio::spawn(async move {
            let frame = server.read_frame().await.unwrap();
            (server, frame)
        });
        client.write_frame(br#"{"ok":true}"#).await.unwrap();
        let (server, frame) = server_read.await.unwrap();
        assert_eq!(frame, br#"{"ok":true}"#);
        // Send another frame back from server so client pumps the Pong + data frame.
        server.write_frame(br#"{"ack":true}"#).await.unwrap();
        assert_eq!(client.read_frame().await.unwrap(), br#"{"ack":true}"#);
        assert!(client.inbound_activity_count() > before_activity);

        // Graceful close surfaces FrameError::Closed on peer.
        client.close().await;
        assert!(matches!(server.read_frame().await, Err(FrameError::Closed)));
    }

    #[tokio::test]
    async fn ws_handshake_rejects_bad_token_wrong_path_and_missing_subprotocol() {
        // Bad bearer token -> 401
        let (url, server_task) = spawn_ws_server(WsAcceptConfig {
            path: "/s5r".into(),
            bearer_token: Some("expected-token".into()),
            handshake_timeout: Duration::from_secs(5),
        })
        .await;
        let err = connect_ws(&WsClientConfig {
            url,
            headers: BTreeMap::from([("Authorization".into(), "Bearer wrong-token".into())]),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .err()
        .expect("wrong token must be rejected");
        assert!(
            matches!(err, WsTransportError::Handshake(_)),
            "expected handshake rejection, got {err}"
        );
        assert!(!err.to_string().contains("wrong-token"));
        assert!(server_task.await.unwrap().is_err());

        // Wrong path -> 404
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept_ws(stream, &WsAcceptConfig::default()).await
        });
        let err = connect_ws(&WsClientConfig {
            url: format!("ws://{addr}/other"),
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .err()
        .expect("wrong path must be rejected");
        assert!(matches!(err, WsTransportError::Handshake(_)));
        assert!(server_task.await.unwrap().is_err());

        // Server that fails to echo Sec-WebSocket-Protocol -> rejected by client
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = tokio_tungstenite::accept_async(stream).await;
        });
        let err = connect_ws(&WsClientConfig {
            url: format!("ws://{addr}/s5r"),
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .err()
        .expect("missing subprotocol must be rejected");
        assert!(
            matches!(err, WsTransportError::Handshake(_)),
            "expected handshake rejection, got: {err}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("SubProtocol") || msg.contains(S5R_WS_SUBPROTOCOL),
            "unexpected error: {msg}"
        );
        let _ = raw_server.await;
    }

    #[tokio::test]
    async fn ws_transport_enforces_max_frame_bytes() {
        let (url, server_task) = spawn_ws_server(WsAcceptConfig::default()).await;
        let client = connect_ws(&WsClientConfig {
            url,
            headers: BTreeMap::new(),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();
        let _server = server_task.await.unwrap().unwrap();

        let oversized = vec![b'a'; MAX_FRAME_BYTES + 1];
        assert!(matches!(
            client.write_frame(&oversized).await,
            Err(FrameError::TooLarge { .. })
        ));
    }
}
