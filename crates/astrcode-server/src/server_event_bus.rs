//! 客户端协议事件 fan-out。
//!
//! 桥接无协议内核 [`RuntimeEventBus`]，将领域通知同步投影为 [`ClientNotification`]。

use std::{collections::HashMap, sync::Arc};

use astrcode_core::{event::Event, types::SessionId};
use astrcode_protocol::events::ClientNotification;
use astrcode_runtime::{RuntimeEventBus, RuntimeNotification, StreamingSnapshot};
use astrcode_session_projection::SessionReadModel;
use tokio::sync::broadcast;

use crate::protocol_mapping::runtime_notification_to_client_notification;

struct NotificationChannels {
    all_notifications: broadcast::Sender<ClientNotification>,
    global_notifications: broadcast::Sender<ClientNotification>,
}

pub struct ServerEventBus {
    runtime: Arc<RuntimeEventBus>,
    channels: Arc<NotificationChannels>,
}

impl ServerEventBus {
    const EVENT_CHANNEL_CAPACITY: usize = RuntimeEventBus::EVENT_CHANNEL_CAPACITY;

    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::from_runtime(Arc::new(RuntimeEventBus::new()))
    }

    pub(crate) fn from_runtime(runtime: Arc<RuntimeEventBus>) -> Self {
        let (all_notifications, _) = broadcast::channel(Self::EVENT_CHANNEL_CAPACITY);
        let (global_notifications, _) = broadcast::channel(Self::EVENT_CHANNEL_CAPACITY);
        let channels = Arc::new(NotificationChannels {
            all_notifications,
            global_notifications,
        });
        let weak_channels = Arc::downgrade(&channels);
        runtime.add_notification_listener(move |notification| {
            if let Some(channels) = weak_channels.upgrade() {
                forward_runtime_notification(&channels, notification);
            }
        });
        Self { runtime, channels }
    }

    #[cfg(test)]
    fn runtime_bus(&self) -> &Arc<RuntimeEventBus> {
        &self.runtime
    }

    /// Subscribe to the complete transport-facing notification stream.
    ///
    /// Unlike `subscribe_global_notifications`, this includes session
    /// events and is intended for transports such as stdio/TUI that expose one
    /// process-wide notification channel.
    pub fn subscribe_all_notifications(&self) -> broadcast::Receiver<ClientNotification> {
        self.channels.all_notifications.subscribe()
    }

    pub(crate) fn subscribe_global_notifications(&self) -> broadcast::Receiver<ClientNotification> {
        self.channels.global_notifications.subscribe()
    }

    pub(crate) fn subscribe_conversation_events(
        &self,
        session_id: &SessionId,
    ) -> broadcast::Receiver<Arc<Event>> {
        self.runtime.subscribe_conversation_events(session_id)
    }

    pub(crate) fn register_conversation_children(
        &self,
        conversation_session_id: &SessionId,
        child_sessions: &HashMap<SessionId, SessionId>,
    ) {
        self.runtime
            .register_conversation_children(conversation_session_id, child_sessions);
    }

    pub(crate) fn send_session_resumed(&self, state: &SessionReadModel) {
        self.runtime.send_session_resumed(state);
    }

    pub fn send_notification(&self, notification: ClientNotification) {
        match notification {
            ClientNotification::Event(event) => self.publish_event(Arc::new(event)),
            notification => {
                let send_global = self.channels.global_notifications.receiver_count() > 0;
                let send_all = self.channels.all_notifications.receiver_count() > 0;
                send_to_channels(&self.channels, notification, send_global, send_all);
            },
        }
    }

    fn publish_event(&self, event: Arc<Event>) {
        self.runtime.publish_event(event);
    }

    pub(crate) fn streaming_snapshot(&self, session_id: &SessionId) -> Option<StreamingSnapshot> {
        self.runtime.streaming_snapshot(session_id)
    }
}

fn forward_runtime_notification(
    channels: &NotificationChannels,
    notification: &RuntimeNotification,
) {
    match notification {
        RuntimeNotification::Event(_) => {
            if channels.all_notifications.receiver_count() > 0 {
                let _ = channels
                    .all_notifications
                    .send(runtime_notification_to_client_notification(notification));
            }
        },
        RuntimeNotification::GlobalCustomEvent { .. } => {
            if channels.global_notifications.receiver_count() > 0 {
                let _ = channels
                    .global_notifications
                    .send(runtime_notification_to_client_notification(notification));
            }
        },
        RuntimeNotification::SessionResumed { .. }
        | RuntimeNotification::ExtensionCommandResult { .. }
        | RuntimeNotification::StatusItemUpdate { .. }
        | RuntimeNotification::ExtensionRegistryChanged => {
            let send_global = channels.global_notifications.receiver_count() > 0;
            let send_all = channels.all_notifications.receiver_count() > 0;
            if !send_global && !send_all {
                return;
            }
            let mapped = runtime_notification_to_client_notification(notification);
            send_to_channels(channels, mapped, send_global, send_all);
        },
    }
}

fn send_to_channels(
    channels: &NotificationChannels,
    notification: ClientNotification,
    send_global: bool,
    send_all: bool,
) {
    if send_global && send_all {
        let _ = channels.global_notifications.send(notification.clone());
        let _ = channels.all_notifications.send(notification);
    } else if send_global {
        let _ = channels.global_notifications.send(notification);
    } else if send_all {
        let _ = channels.all_notifications.send(notification);
    }
}

#[cfg(test)]
impl Default for ServerEventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{
            AssistantDelta, CustomEventAudience, CustomEventData, DurableEvent,
            DurableEventPayload, LiveEvent, LiveEventPayload, PersistedSystemPrompt,
            SessionStarted, StoredEvent, SystemPromptSource,
        },
        tool::SessionToolSelection,
        types::SessionId,
    };
    use astrcode_session_projection::replay;
    use tokio::sync::broadcast::error::TryRecvError;

    use super::*;

    fn durable(session_id: SessionId, payload: DurableEventPayload) -> Arc<Event> {
        Arc::new(StoredEvent::new(1, DurableEvent::session(session_id, payload)).into())
    }

    fn live(session_id: SessionId, payload: LiveEventPayload) -> Arc<Event> {
        Arc::new(LiveEvent::session(session_id, payload).into())
    }

    fn turn_started(session_id: &SessionId) -> Arc<Event> {
        durable(session_id.clone(), DurableEventPayload::TurnStarted)
    }

    fn session_read_model(session_id: &str) -> SessionReadModel {
        let session_id = SessionId::new(session_id);
        replay(
            session_id.clone(),
            &[StoredEvent::new(
                0,
                DurableEvent::session(
                    session_id,
                    DurableEventPayload::SessionStarted(SessionStarted {
                        working_dir: "/workspace".into(),
                        model_id: "model".into(),
                        model_override: None,
                        parent: None,
                        tool_selection: SessionToolSelection::default(),
                        source_extension: None,
                        initial_system_prompt: PersistedSystemPrompt {
                            text: "system".into(),
                            fingerprint: "fingerprint".into(),
                            extra_system_prompt: None,
                            source: SystemPromptSource::Native,
                        },
                    }),
                ),
            )],
        )
        .expect("session read model")
    }

    #[test]
    fn streaming_state_is_forwarded_from_runtime_event_bus() {
        let bus = ServerEventBus::new();
        let session_id = SessionId::new("session-1");
        let start = || LiveEventPayload::AssistantMessageStarted {
            message_id: "message-1".into(),
        };
        let delta = |delta| LiveEventPayload::AssistantMessageDelta {
            message_id: "message-1".into(),
            delta,
        };
        let publish = |payload| bus.publish_event(live(session_id.clone(), payload));

        publish(start());
        publish(delta(AssistantDelta::Text("answer".into())));
        publish(delta(AssistantDelta::Reasoning("thought".into())));
        let snapshot = bus.streaming_snapshot(&session_id).unwrap();
        assert_eq!(snapshot.message_id, "message-1");
        assert_eq!(snapshot.text, "answer");
        assert_eq!(snapshot.reasoning_content.as_deref(), Some("thought"));
    }

    #[test]
    fn all_notifications_receive_runtime_events_synchronously() {
        let bus = ServerEventBus::new();
        let session_id = SessionId::new("session-1");
        let mut all_rx = bus.subscribe_all_notifications();

        bus.publish_event(turn_started(&session_id));
        bus.runtime_bus()
            .send_notification(RuntimeNotification::ExtensionRegistryChanged);

        let notification = all_rx.try_recv().expect("event notification");
        match notification {
            ClientNotification::Event(event) => assert_eq!(event.session_id, session_id),
            other => panic!("expected event notification, got {other:?}"),
        }
        assert!(matches!(
            all_rx.try_recv(),
            Ok(ClientNotification::ExtensionRegistryChanged)
        ));
    }

    #[test]
    fn semantic_notifications_preserve_transport_wire_shape_synchronously() {
        let bus = ServerEventBus::new();
        let mut rx = bus.subscribe_global_notifications();

        bus.send_session_resumed(&session_read_model("session-1"));
        bus.runtime_bus()
            .send_notification(RuntimeNotification::StatusItemUpdate {
                id: "mode".into(),
                text: "plan".into(),
            });
        bus.runtime_bus()
            .send_notification(RuntimeNotification::ExtensionCommandResult {
                command_name: "review".into(),
                content: "done".into(),
                is_error: false,
            });

        let resumed = serde_json::to_value(rx.try_recv().expect("session resumed")).unwrap();
        assert_eq!(resumed["event"], "session_resumed");
        assert_eq!(resumed["data"]["session_id"], "session-1");
        assert_eq!(resumed["data"]["snapshot"]["session_id"], "session-1");
        assert_eq!(resumed["data"]["snapshot"]["working_dir"], "/workspace");

        let status = serde_json::to_value(rx.try_recv().expect("status update")).unwrap();
        assert_eq!(
            status,
            serde_json::json!({
                "event": "status_item_update",
                "data": {
                    "id": "mode",
                    "text": "plan"
                }
            })
        );

        let result = serde_json::to_value(rx.try_recv().expect("command result")).unwrap();
        assert_eq!(
            result,
            serde_json::json!({
                "event": "extension_command_result",
                "data": {
                    "command_name": "review",
                    "content": "done",
                    "is_error": false
                }
            })
        );
    }

    #[test]
    fn global_custom_event_forwards_to_global_notifications() {
        let bus = ServerEventBus::new();
        let session_id = SessionId::new("session-1");
        let mut global_rx = bus.subscribe_global_notifications();

        bus.publish_event(live(
            session_id.clone(),
            LiveEventPayload::CustomEvent(CustomEventData {
                extension_id: "progress".into(),
                event_type: "progress.changed".into(),
                schema_version: 1,
                audience: CustomEventAudience::Session,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({}),
            }),
        ));
        assert!(matches!(global_rx.try_recv(), Err(TryRecvError::Empty)));

        bus.publish_event(live(
            session_id.clone(),
            LiveEventPayload::CustomEvent(CustomEventData {
                extension_id: "questions".into(),
                event_type: "question.pending".into(),
                schema_version: 1,
                audience: CustomEventAudience::Global,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({ "callId": "call-1" }),
            }),
        ));
        assert!(matches!(
            global_rx.try_recv(),
            Ok(ClientNotification::GlobalCustomEvent {
                session_id: broadcast_session,
                extension_id,
                event_type,
                schema_version: 1,
                ..
            }) if broadcast_session == session_id.to_string()
                && extension_id == "questions"
                && event_type == "question.pending"
        ));
    }
}
