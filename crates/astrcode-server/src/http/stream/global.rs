//! `GET /api/events` 应用级全局 SSE 流。
//!
//! 将宿主机 [`RuntimeNotification`] 映射为 [`GlobalRuntimeEventDto`] 实时广播给所有已连接端
//! （桌面端、Web 标签页等），覆盖跨端会话创建/删除/摘要与模型变更、全局配置变更及扩展注册表变更。

use std::sync::Arc;

use astrcode_protocol::http::{DaemonClientKindDto, GlobalRuntimeEventDto};
use astrcode_runtime::{RuntimeEventBus, RuntimeNotification};
use axum::{
    extract::State,
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use futures_util::{StreamExt, stream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::http::{HttpState, daemon::DaemonLeaseGuard, error_response};

type SseItem = Result<SseEvent, std::convert::Infallible>;

struct GlobalStreamState {
    _event_bus: Arc<RuntimeEventBus>,
    _lease: Option<DaemonLeaseGuard>,
    shutdown_token: Option<CancellationToken>,
    notification_rx: broadcast::Receiver<Arc<RuntimeNotification>>,
}

pub(in crate::http) async fn global_events_stream(State(http_state): State<HttpState>) -> Response {
    let Ok(lease) = http_state
        .daemon
        .try_acquire_lease(DaemonClientKindDto::Web)
    else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "daemon_shutting_down",
            "Daemon is shutting down",
        );
    };
    let shutdown_token = http_state.app.runtime().shutdown_token().clone();
    let event_bus = Arc::clone(http_state.app.event_bus());
    let notification_rx = event_bus.subscribe_global_notifications();
    tracing::debug!("global runtime SSE stream connected");

    let connected = stream::iter([Ok(SseEvent::default().comment("connected"))]);
    let live = stream::unfold(
        GlobalStreamState {
            _event_bus: event_bus,
            _lease: Some(lease),
            shutdown_token: Some(shutdown_token),
            notification_rx,
        },
        |mut state| async move {
            recv_next_global_event(&mut state)
                .await
                .map(|dto| (global_sse_item(&dto), state))
        },
    );

    Sse::new(connected.chain(live))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn recv_next_global_event(state: &mut GlobalStreamState) -> Option<GlobalRuntimeEventDto> {
    loop {
        let shutdown_fut = async {
            match state.shutdown_token.as_ref() {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = shutdown_fut => return None,
            received = state.notification_rx.recv() => match received {
                Ok(notification) => {
                    if let Some(dto) = notification_to_global_event_dto(notification.as_ref()) {
                        return Some(dto);
                    }
                },
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "global SSE stream lagged; notifying client to resync"
                    );
                    return Some(GlobalRuntimeEventDto::ResyncRequired);
                },
                Err(broadcast::error::RecvError::Closed) => return None,
            },
        }
    }
}

pub(super) fn notification_to_global_event_dto(
    notification: &RuntimeNotification,
) -> Option<GlobalRuntimeEventDto> {
    match notification {
        RuntimeNotification::Event(_)
        | RuntimeNotification::SessionResumed { .. }
        | RuntimeNotification::ExtensionCommandResult { .. } => None,
        RuntimeNotification::SessionCreated {
            session_id,
            working_dir,
            parent_session_id,
        } => Some(GlobalRuntimeEventDto::SessionCreated {
            session_id: session_id.as_str().to_owned(),
            working_dir: working_dir.clone(),
            parent_session_id: parent_session_id.as_ref().map(|id| id.as_str().to_owned()),
        }),
        RuntimeNotification::SessionDeleted { session_id } => {
            Some(GlobalRuntimeEventDto::SessionDeleted {
                session_id: session_id.as_str().to_owned(),
            })
        },
        RuntimeNotification::SessionUpdated {
            session_id,
            model_changed,
        } => Some(GlobalRuntimeEventDto::SessionUpdated {
            session_id: session_id.as_str().to_owned(),
            model_changed: *model_changed,
        }),
        RuntimeNotification::ConfigChanged => Some(GlobalRuntimeEventDto::ConfigChanged),
        RuntimeNotification::ExtensionRegistryChanged => {
            Some(GlobalRuntimeEventDto::ExtensionRegistryChanged)
        },
    }
}

fn global_sse_item(event: &GlobalRuntimeEventDto) -> SseItem {
    let data = match serde_json::to_string(event) {
        Ok(data) => data,
        Err(error) => {
            tracing::error!(%error, "failed to serialize global runtime SSE event");
            r#"{"kind":"resyncRequired"}"#.to_owned()
        },
    };
    Ok(SseEvent::default().event("runtime").data(data))
}

#[cfg(test)]
mod tests {
    use astrcode_core::types::SessionId;

    use super::*;

    #[tokio::test]
    async fn global_stream_maps_lifecycle_notifications_and_emits_resync_on_lag() {
        let (tx, rx) = broadcast::channel(2);
        let mut state = GlobalStreamState {
            _event_bus: Arc::new(RuntimeEventBus::new()),
            _lease: None,
            shutdown_token: None,
            notification_rx: rx,
        };

        tx.send(Arc::new(RuntimeNotification::SessionDeleted {
            session_id: SessionId::new("sess-del"),
        }))
        .unwrap();
        tx.send(Arc::new(RuntimeNotification::ConfigChanged))
            .unwrap();

        assert_eq!(
            recv_next_global_event(&mut state).await,
            Some(GlobalRuntimeEventDto::SessionDeleted {
                session_id: "sess-del".into(),
            })
        );
        assert_eq!(
            recv_next_global_event(&mut state).await,
            Some(GlobalRuntimeEventDto::ConfigChanged)
        );

        // Overflow channel capacity (2) -> receiver observes Lagged -> emits ResyncRequired.
        for i in 0..4 {
            let _ = tx.send(Arc::new(RuntimeNotification::SessionUpdated {
                session_id: SessionId::new(format!("sess-{i}")),
                model_changed: false,
            }));
        }
        assert_eq!(
            recv_next_global_event(&mut state).await,
            Some(GlobalRuntimeEventDto::ResyncRequired)
        );
    }
}
