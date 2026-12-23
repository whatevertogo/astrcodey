//! `GET /api/sessions/{id}/stream` SSE 流。
//!
//! 三段流串联：
//! 1. `replay_error_stream`：cursor 解析或重放失败时推一条 `RehydrateRequired`。
//! 2. `replay_stream`：从 EventLog history 拉事件转 deltas（按 cursor 起点）。
//! 3. `live_stream`：订阅当前 conversation 的事件广播与全局非事件通知。

mod child_sessions;
mod global;
mod replay;

use std::sync::Arc;

use astrcode_core::{
    event::{DurableEventPayload, Event, EventPayload, Phase},
    types::SessionId,
};
use astrcode_protocol::http::{ConversationBlockDto, ConversationDeltaDto, DaemonClientKindDto};
use astrcode_runtime::{RuntimeEventBus, RuntimeNotification};
use astrcode_session_projection::AgentSessionStatus;
use astrcode_storage::SessionBlobStore;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use child_sessions::ChildSessionTracker;
use futures_util::{StreamExt, stream};
pub(in crate::http) use global::global_events_stream;
use replay::{ReplayedSettlements, parse_replay_cursor, replay_after_cursor};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::http::{
    HttpState,
    daemon::DaemonLeaseGuard,
    error_response,
    projection::{
        blocks::hydrate_event_for_http,
        live::{event_to_deltas, event_to_replay_deltas},
    },
    session_read_error_response,
};

type SseItem = Result<axum::response::sse::Event, std::convert::Infallible>;

/// SSE live stream 的内部状态。
///
/// 从 `stream::unfold` 的匿名元组中抽出，提高可读性并方便未来扩展。
struct LiveStreamState {
    /// 保活网关广播发送端，确保活跃 SSE 连接生命周期内全局通知流不被提前关闭。
    _event_bus: Arc<RuntimeEventBus>,
    /// 绑定到本 SSE 连接的后台租约，连接断开或流结束时自动释放。
    _lease: Option<DaemonLeaseGuard>,
    shutdown_token: Option<CancellationToken>,
    blob_store: Option<Arc<dyn SessionBlobStore>>,
    event_rx: broadcast::Receiver<Arc<Event>>,
    notification_rx: broadcast::Receiver<Arc<RuntimeNotification>>,
    session_id: SessionId,
    /// 已有快照或 replay 覆盖的位置，live 阶段跳过 <= 该值的持久事件。
    replay_max_seq: Option<u64>,
    replayed_settlements: ReplayedSettlements,
    /// 需要主动关闭流时设为 true，下一次 poll 返回 None。
    closing: bool,
    /// 单个事件产出多条 delta 时，剩余待发送的缓冲。
    pending: std::collections::VecDeque<SseItem>,
    /// 会话是否已有消息，用于正确计算 can_request_compact。
    has_messages: bool,
    /// 是否已完成初始 stale event 排水。
    drained: bool,
    child_sessions: ChildSessionTracker,
    /// 本连接处理过的父会话持久位置及其十进制缓存，避免每帧实时 delta 重复格式化。
    cursor: CachedCursor,
}

struct CachedCursor {
    value: u64,
    encoded: String,
}

impl CachedCursor {
    fn new(value: u64) -> Self {
        Self {
            value,
            encoded: value.to_string(),
        }
    }

    fn as_str(&self) -> &str {
        &self.encoded
    }

    fn update(&mut self, seq: Option<u64>) {
        if let Some(seq) = seq
            && self.value != seq
        {
            self.value = seq;
            self.encoded.clear();
            let _ = std::fmt::Write::write_fmt(&mut self.encoded, format_args!("{seq}"));
        }
    }
}

/// 与 `ConversationStreamEnvelopeDto` 线缆格式完全一致的借用序列化视图，免去每帧拷贝
/// `session_id`/`cursor`。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationStreamEnvelopeRef<'a> {
    session_id: &'a str,
    cursor: ConversationCursorRef<'a>,
    delta: &'a ConversationDeltaDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationCursorRef<'a> {
    value: &'a str,
}

enum LiveInput {
    Event(Arc<Event>),
    Notification(Arc<RuntimeNotification>),
    Lagged,
}

#[derive(Debug, Deserialize)]
pub(super) struct StreamQuery {
    cursor: Option<String>,
}

pub(in crate::http) async fn session_stream(
    State(http_state): State<HttpState>,
    Path(raw_session_id): Path<String>,
    Query(query): Query<StreamQuery>,
) -> Response {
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
    tracing::info!(session_id = %raw_session_id, cursor = ?query.cursor, "SSE stream connected");
    let session_id = SessionId::from(raw_session_id);

    let event_bus = Arc::clone(http_state.app.event_bus());
    // Subscribe BEFORE reading snapshot/replay so events or child spawns occurring
    // between snapshot and subscribe are buffered in `event_rx` rather than lost.
    let event_rx = event_bus.subscribe_conversation_events(&session_id);
    let notification_rx = event_bus.subscribe_global_notifications();

    let snapshot = match http_state
        .app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return session_read_error_response(error),
    };
    let snapshot_seq = snapshot.stats.last_seq;
    let has_messages = snapshot.has_messages();
    let child_sessions: Vec<SessionId> = snapshot
        .agent_sessions
        .iter()
        .filter(|link| link.status == AgentSessionStatus::Running)
        .map(|link| link.child_session_id.clone())
        .collect();
    let last_child_phase = child_sessions
        .iter()
        .map(|id| (id.clone(), Phase::Thinking))
        .collect();
    drop(snapshot);

    let requested_cursor = query.cursor.as_deref().map(parse_replay_cursor).transpose();
    let replay_result = match requested_cursor {
        Ok(Some(cursor)) => replay_after_cursor(http_state.app.runtime(), &session_id, cursor)
            .await
            .map(|events| (events, Some(cursor))),
        Ok(None) => Ok((Vec::new(), None)),
        Err(error) => Err(error),
    };
    let (mut missed_events, requested_seq) = match replay_result {
        Ok((events, cursor)) => (events, cursor),
        Err(error) => {
            if error.is_cursor_unavailable() {
                tracing::info!(%session_id, %error, "SSE cursor requires rehydrate");
            } else {
                tracing::warn!(%session_id, %error, "failed to replay SSE cursor");
            }
            // Rehydrate switches the client to a new snapshot/stream generation; emit only
            // the marker and close immediately without setting up live state or holding a lease.
            drop(lease);
            let connected = Ok(SseEvent::default().comment("connected"));
            let rehydrate =
                conversation_sse_item(&session_id, "0", &ConversationDeltaDto::RehydrateRequired);
            return Sse::new(stream::iter([connected, rehydrate]))
                .keep_alive(KeepAlive::default())
                .into_response();
        },
    };

    let mut child_session_tracker = ChildSessionTracker::new(&child_sessions, last_child_phase);
    for event in &missed_events {
        child_session_tracker.update_from_parent_event(event);
    }
    let active_children = child_session_tracker.active_child_ids();
    event_bus.register_conversation_children(&session_id, &active_children);

    let event_store = Arc::clone(http_state.app.runtime().event_store());
    let blob_store: Arc<dyn SessionBlobStore> = event_store;
    for event in &mut missed_events {
        if let Some(hydrated) =
            hydrate_event_for_http(&session_id, blob_store.as_ref(), event).await
        {
            *event = hydrated;
        }
    }
    let replay_max_seq = missed_events
        .iter()
        .filter_map(|event| event.seq)
        .max()
        .or(requested_seq);
    let initial_cursor_seq = replay_max_seq.unwrap_or(snapshot_seq);
    let replayed_settlements = ReplayedSettlements::new(&missed_events);
    let replay_session_id = session_id.clone();
    let mut replay_cursor = CachedCursor::new(requested_seq.unwrap_or(snapshot_seq));
    let replay_stream = stream::iter(missed_events)
        .map(move |event| {
            let mut items = std::collections::VecDeque::new();
            push_conversation_event_items(
                &mut items,
                &replay_session_id,
                &mut replay_cursor,
                event.seq,
                event_to_replay_deltas(&event, has_messages),
            );
            items
        })
        .flat_map(stream::iter);

    let live_stream = stream::unfold(
        LiveStreamState {
            _event_bus: event_bus,
            _lease: Some(lease),
            shutdown_token: Some(shutdown_token),
            blob_store: Some(blob_store),
            event_rx,
            notification_rx,
            session_id,
            replay_max_seq,
            replayed_settlements,
            closing: false,
            pending: std::collections::VecDeque::new(),
            has_messages,
            drained: false,
            cursor: CachedCursor::new(initial_cursor_seq),
            child_sessions: child_session_tracker,
        },
        |mut state| async move {
            if state.closing {
                return None;
            }

            if !state.drained {
                state.drained = true;
                drain_stale_live_events(&mut state).await;
            }
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.closing {
                return None;
            }

            loop {
                match recv_live_input(&mut state).await {
                    Some(input) => {
                        push_live_input_sse_items(&mut state, input).await;
                        if let Some(first) = state.pending.pop_front() {
                            return Some((first, state));
                        }
                    },
                    None => return None,
                }
            }
        },
    );
    let connected_stream = stream::iter([Ok(SseEvent::default().comment("connected"))]);
    let stream = connected_stream.chain(replay_stream).chain(live_stream);
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn recv_live_input(state: &mut LiveStreamState) -> Option<LiveInput> {
    // Conversation events and global notifications are intentionally separate
    // channels. We preserve ordering inside each channel, but do not promise a
    // total order across them.
    let shutdown_fut = async {
        match state.shutdown_token.as_ref() {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        () = shutdown_fut => None,
        event = state.event_rx.recv() => match event {
            Ok(event) => Some(LiveInput::Event(event)),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    session_id = %state.session_id,
                    skipped,
                    channel = "conversation_events",
                    "SSE live stream lagged; requiring client rehydrate"
                );
                Some(LiveInput::Lagged)
            },
            Err(broadcast::error::RecvError::Closed) => {
                // `detach()` closes `event_rx` right after `notify_session_deleted()`, so drain
                // any queued `SessionDeleted` for this session before ending the SSE stream.
                while let Ok(notification) = state.notification_rx.try_recv() {
                    if is_session_deleted_for(notification.as_ref(), &state.session_id) {
                        return Some(LiveInput::Notification(notification));
                    }
                }
                None
            },
        },
        notification = state.notification_rx.recv() => match notification {
            Ok(notification) => Some(LiveInput::Notification(notification)),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    session_id = %state.session_id,
                    skipped,
                    channel = "global_notifications",
                    "SSE live stream lagged; requiring client rehydrate"
                );
                Some(LiveInput::Lagged)
            },
            Err(broadcast::error::RecvError::Closed) => None,
        },
    }
}

/// 首次切到实时流时过滤已回放的事件，以及这些事件已结算的临时输出。
async fn drain_stale_live_events(state: &mut LiveStreamState) {
    let Some(replay_max) = state.replay_max_seq else {
        return;
    };
    let mut buffered = Vec::new();
    let mut channel_closed = false;
    loop {
        match state.event_rx.try_recv() {
            Ok(event) => {
                if event.session_id == state.session_id {
                    let Some(seq) = event.seq else {
                        if !state.replayed_settlements.contains(&event) {
                            buffered.push(LiveInput::Event(event));
                        }
                        continue;
                    };
                    // 已被 replay 覆盖的 durable 事件也丢弃。
                    if seq <= replay_max {
                        continue;
                    }
                    buffered.push(LiveInput::Event(event));
                } else if state.child_sessions.is_tracked_event(&event) {
                    buffered.push(LiveInput::Event(event));
                }
            },
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Closed) => {
                channel_closed = true;
                break;
            },
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(
                    session_id = %state.session_id,
                    skipped,
                    channel = "conversation_events",
                    "SSE stale event drain lagged; requiring client rehydrate"
                );
                queue_lagged_rehydrate_and_close(state);
                return;
            },
        }
    }
    loop {
        match state.notification_rx.try_recv() {
            Ok(notification) => match notification.as_ref() {
                RuntimeNotification::ExtensionRegistryChanged
                | RuntimeNotification::ExtensionCommandResult { .. } => {
                    buffered.push(LiveInput::Notification(notification));
                },
                other if is_session_deleted_for(other, &state.session_id) => {
                    buffered.push(LiveInput::Notification(notification));
                },
                _ => {},
            },
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Closed) => {
                channel_closed = true;
                break;
            },
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(
                    session_id = %state.session_id,
                    skipped,
                    channel = "global_notifications",
                    "SSE stale notification drain lagged; requiring client rehydrate"
                );
                queue_lagged_rehydrate_and_close(state);
                return;
            },
        }
    }
    for input in buffered {
        push_live_input_sse_items(state, input).await;
    }
    if channel_closed {
        state.closing = true;
    }
}

fn is_session_deleted_for(notification: &RuntimeNotification, target: &SessionId) -> bool {
    matches!(
        notification,
        RuntimeNotification::SessionDeleted { session_id } if session_id == target
    )
}

fn queue_lagged_rehydrate_and_close(state: &mut LiveStreamState) {
    state.pending.clear();
    state.pending.push_back(conversation_sse_item(
        &state.session_id,
        state.cursor.as_str(),
        &ConversationDeltaDto::RehydrateRequired,
    ));
    state.closing = true;
}

async fn push_live_input_sse_items(state: &mut LiveStreamState, input: LiveInput) {
    match input {
        LiveInput::Event(event) => push_event_sse_items(state, event).await,
        LiveInput::Notification(notification) => {
            push_notification_sse_items(state, notification.as_ref());
        },
        LiveInput::Lagged => {
            queue_lagged_rehydrate_and_close(state);
        },
    }
}

async fn push_event_sse_items(state: &mut LiveStreamState, event: Arc<Event>) {
    match event.as_ref() {
        event if event.session_id == state.session_id => {
            if already_replayed(state.replay_max_seq, event.seq)
                || state.replayed_settlements.contains(event)
            {
                return;
            }
            if event_adds_message(event) {
                state.has_messages = true;
            }
            state.child_sessions.update_from_parent_event(event);

            let hydrated = match &state.blob_store {
                Some(store) => {
                    hydrate_event_for_http(&state.session_id, store.as_ref(), event).await
                },
                None => None,
            };
            let effective_event = hydrated.as_ref().unwrap_or(event);
            push_conversation_event_items(
                &mut state.pending,
                &state.session_id,
                &mut state.cursor,
                effective_event.seq,
                event_to_deltas(effective_event, state.has_messages),
            );
        },
        event => {
            let Some(delta) = state.child_sessions.project_event(event) else {
                return;
            };
            // 子事件的 seq 属于子会话，不能用来更新父会话的 cursor
            state.pending.push_back(conversation_sse_item(
                &state.session_id,
                state.cursor.as_str(),
                &delta,
            ));
        },
    }
}

fn push_notification_sse_items(state: &mut LiveStreamState, notification: &RuntimeNotification) {
    let delta = match notification {
        RuntimeNotification::Event(_)
        | RuntimeNotification::SessionResumed { .. }
        | RuntimeNotification::SessionCreated { .. }
        | RuntimeNotification::SessionUpdated { .. }
        | RuntimeNotification::ConfigChanged => {
            return;
        },
        RuntimeNotification::SessionDeleted { session_id } => {
            if *session_id != state.session_id {
                return;
            }
            state.pending.clear();
            state.pending.push_back(conversation_sse_item(
                &state.session_id,
                state.cursor.as_str(),
                &ConversationDeltaDto::SessionDeleted,
            ));
            state.closing = true;
            return;
        },
        RuntimeNotification::ExtensionRegistryChanged => {
            ConversationDeltaDto::ExtensionRegistryChanged
        },
        RuntimeNotification::ExtensionCommandResult {
            command_name,
            content,
            is_error,
        } => {
            let block_id = format!("cmd-{}", Uuid::new_v4());
            let block = if *is_error {
                ConversationBlockDto::Error {
                    id: block_id,
                    message: if content.trim().is_empty() {
                        format!("/{command_name} failed")
                    } else {
                        content.clone()
                    },
                }
            } else {
                ConversationBlockDto::SystemNote {
                    id: block_id,
                    text: content.clone(),
                }
            };
            ConversationDeltaDto::AppendBlock { block }
        },
    };

    state.pending.push_back(conversation_sse_item(
        &state.session_id,
        state.cursor.as_str(),
        &delta,
    ));
}

/// 事件是否已被 replay 阶段覆盖(durable 事件 seq 不超过 replay 已发送的最大 seq)。
fn already_replayed(replay_max_seq: Option<u64>, event_seq: Option<u64>) -> bool {
    replay_max_seq
        .zip(event_seq)
        .is_some_and(|(max, seq)| seq <= max)
}

fn event_adds_message(event: &Event) -> bool {
    matches!(
        event.payload,
        EventPayload::Durable(
            DurableEventPayload::UserMessage { .. } | DurableEventPayload::AssistantMessage { .. }
        )
    )
}

fn push_conversation_event_items(
    out: &mut std::collections::VecDeque<SseItem>,
    session_id: &SessionId,
    cursor: &mut CachedCursor,
    seq: Option<u64>,
    deltas: Vec<ConversationDeltaDto>,
) {
    // A reconnect between deltas must replay the whole durable event, so only
    // the final delta advances the cursor when a durable event fans out.
    if deltas.len() > 1 && seq.is_some_and(|next| next != cursor.value) {
        let mut iter = deltas.into_iter().peekable();
        while let Some(delta) = iter.next() {
            if iter.peek().is_none() {
                cursor.update(seq);
            }
            out.push_back(conversation_sse_item(session_id, cursor.as_str(), &delta));
        }
        return;
    }

    cursor.update(seq);
    for delta in &deltas {
        out.push_back(conversation_sse_item(session_id, cursor.as_str(), delta));
    }
}

fn conversation_sse_item(
    session_id: &SessionId,
    cursor: &str,
    delta: &ConversationDeltaDto,
) -> SseItem {
    Ok(sse_event(&ConversationStreamEnvelopeRef {
        session_id: session_id.as_str(),
        cursor: ConversationCursorRef { value: cursor },
        delta,
    }))
}

fn sse_event<T: serde::Serialize>(value: &T) -> SseEvent {
    let data = match serde_json::to_string(value) {
        Ok(data) => data,
        Err(error) => {
            tracing::error!(%error, "failed to serialize SSE conversation envelope");
            r#"{"error":"serialization_failed"}"#.to_string()
        },
    };
    SseEvent::default().event("conversation").data(data)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use astrcode_core::event::{LiveEvent, LiveEventPayload};
    use axum::body::to_bytes;

    use super::*;

    fn test_live_state(
        session_id: SessionId,
        event_rx: broadcast::Receiver<Arc<Event>>,
        notification_rx: broadcast::Receiver<Arc<RuntimeNotification>>,
        replay_max_seq: Option<u64>,
    ) -> LiveStreamState {
        LiveStreamState {
            _event_bus: Arc::new(RuntimeEventBus::new()),
            _lease: None,
            shutdown_token: None,
            blob_store: None,
            event_rx,
            notification_rx,
            session_id,
            replay_max_seq,
            replayed_settlements: ReplayedSettlements::new(&[]),
            closing: false,
            pending: VecDeque::new(),
            has_messages: false,
            drained: replay_max_seq.is_none(),
            child_sessions: ChildSessionTracker::new(&[], std::collections::HashMap::new()),
            cursor: CachedCursor::new(replay_max_seq.unwrap_or(0)),
        }
    }

    async fn render_sse_items(items: impl IntoIterator<Item = SseItem>) -> String {
        let items: Vec<SseItem> = items.into_iter().collect();
        let response = Sse::new(stream::iter(items)).into_response();
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn recv_live_input_lagged_emits_rehydrate_required_and_closes() {
        let session_id = SessionId::new("session-lagged-live");
        let (event_tx, event_rx) = broadcast::channel(2);
        let (_notif_tx, notification_rx) = broadcast::channel(2);
        for _ in 0..3 {
            let _ = event_tx.send(Arc::new(
                LiveEvent::session(session_id.clone(), LiveEventPayload::AgentRunStarted).into(),
            ));
        }

        let mut state = test_live_state(session_id, event_rx, notification_rx, None);
        let input = recv_live_input(&mut state).await.expect("lagged signal");
        push_live_input_sse_items(&mut state, input).await;

        assert!(state.closing);
        assert_eq!(state.pending.len(), 1);
        let rendered = render_sse_items(std::mem::take(&mut state.pending)).await;
        assert!(rendered.contains("rehydrateRequired"), "{rendered}");
    }

    #[tokio::test]
    async fn drain_stale_live_events_lagged_queues_rehydrate_required_and_closes() {
        let session_id = SessionId::new("session-lagged-drain");
        let (event_tx, event_rx) = broadcast::channel(2);
        let (_notif_tx, notification_rx) = broadcast::channel(2);
        for _ in 0..3 {
            let _ = event_tx.send(Arc::new(
                LiveEvent::session(session_id.clone(), LiveEventPayload::AgentRunStarted).into(),
            ));
        }

        let mut state = test_live_state(session_id, event_rx, notification_rx, Some(5));
        drain_stale_live_events(&mut state).await;

        assert!(state.closing);
        assert_eq!(state.pending.len(), 1);
        let rendered = render_sse_items(std::mem::take(&mut state.pending)).await;
        assert!(rendered.contains("rehydrateRequired"), "{rendered}");
    }
}
