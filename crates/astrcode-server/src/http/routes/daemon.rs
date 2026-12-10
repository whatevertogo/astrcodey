//! Shared daemon status (`GET /api/daemon/status`) and WebSocket lease (`GET /api/daemon/lease`).

use std::time::Duration;

use astrcode_infra::daemon::DAEMON_PROTOCOL_VERSION;
use astrcode_protocol::http::{DaemonClientKindDto, DaemonLeaseEventDto};
use axum::{
    Json,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::HttpState;
use crate::http::{auth::reject_disallowed_ws_origin, daemon::DaemonLeaseGuard, error_response};

const ERROR_DAEMON_SHUTTING_DOWN: &str = "daemon_shutting_down";
const WS_CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct DaemonLeaseQuery {
    client_kind: Option<DaemonClientKindDto>,
    client_id: Option<String>,
}

pub(in crate::http) async fn daemon_status(State(state): State<HttpState>) -> Response {
    if state.daemon.is_draining() || state.app.runtime().shutdown_token().is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_DAEMON_SHUTTING_DOWN,
            "Daemon is shutting down",
        );
    }
    Json(state.daemon.status_dto()).into_response()
}

pub(in crate::http) async fn upgrade_daemon_lease_websocket(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<DaemonLeaseQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(rejection) = reject_disallowed_ws_origin(&state, &headers) {
        return rejection;
    }

    if state.app.runtime().shutdown_token().is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_DAEMON_SHUTTING_DOWN,
            "Daemon is shutting down",
        );
    }

    let client_kind = query.client_kind.unwrap_or(DaemonClientKindDto::Other);
    let Ok(lease) = state.daemon.try_acquire_lease(client_kind) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_DAEMON_SHUTTING_DOWN,
            "Daemon is shutting down",
        );
    };

    let instance_id = state.daemon.instance_id().to_owned();
    let shutdown_token = state.app.runtime().shutdown_token().clone();
    let client_id = query.client_id;

    tracing::debug!(
        ?client_kind,
        client_id = client_id.as_deref().unwrap_or(""),
        lease_id = lease.lease_id(),
        "daemon client lease acquired"
    );

    ws.max_message_size(16 * 1024)
        .max_frame_size(16 * 1024)
        .on_upgrade(move |socket| {
            serve_daemon_lease_socket(
                socket,
                lease,
                instance_id,
                client_kind,
                client_id,
                shutdown_token,
            )
        })
}

async fn serve_daemon_lease_socket(
    mut socket: WebSocket,
    lease: DaemonLeaseGuard,
    instance_id: String,
    client_kind: DaemonClientKindDto,
    client_id: Option<String>,
    shutdown_token: tokio_util::sync::CancellationToken,
) {
    let lease_id = lease.lease_id().to_owned();
    let granted = DaemonLeaseEventDto::LeaseGranted {
        instance_id,
        lease_id: lease_id.clone(),
        protocol_version: DAEMON_PROTOCOL_VERSION,
    };
    if let Ok(payload) = serde_json::to_string(&granted)
        && socket.send(Message::Text(payload.into())).await.is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            () = shutdown_token.cancelled() => {
                let close_frame = Some(CloseFrame {
                    code: close_code::AWAY,
                    reason: "daemon shutting down".into(),
                });
                let _ = tokio::time::timeout(WS_CLOSE_FLUSH_TIMEOUT, async {
                    let _ = socket.send(Message::Close(close_frame)).await;
                })
                .await;
                break;
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Ping(data))) => {
                    if socket.send(Message::Pong(data)).await.is_err() {
                        break;
                    }
                },
                Some(Ok(Message::Pong(_) | Message::Text(_) | Message::Binary(_))) => {},
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
            }
        }
    }

    drop(lease);
    tracing::debug!(
        ?client_kind,
        client_id = client_id.as_deref().unwrap_or(""),
        %lease_id,
        "daemon client lease released"
    );
}
