//! 内核领域事件总线。
//!
//! Session 事件按 conversation 分发，全局领域通知走无协议广播通道与同步监听器。

use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use astrcode_core::{
    event::{
        AssistantDelta, CustomEventAudience, DurableEventPayload, Event, EventPayload,
        LiveEventPayload, Phase,
    },
    types::{MessageId, SessionId},
};
use astrcode_session::SessionEventObserver;
use astrcode_session_projection::SessionReadModel;
use parking_lot::Mutex;
use tokio::sync::broadcast;

type NotificationListener = Arc<dyn Fn(&RuntimeNotification) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct StreamingSnapshot {
    pub message_id: String,
    pub text: String,
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionProgressView {
    pub phase: Phase,
    pub current_tool: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RuntimeNotification {
    Event(Arc<Event>),
    SessionResumed {
        session_id: SessionId,
        state: Arc<SessionReadModel>,
    },
    ExtensionCommandResult {
        command_name: String,
        content: String,
        is_error: bool,
    },
    StatusItemUpdate {
        id: String,
        text: String,
    },
    GlobalCustomEvent {
        session_id: SessionId,
        extension_id: String,
        event_type: String,
        schema_version: u32,
        payload: serde_json::Value,
    },
    ExtensionRegistryChanged,
}

struct StreamingState {
    message_id: MessageId,
    text: String,
    reasoning: String,
}

#[derive(Clone)]
enum SessionRoute {
    Conversation(SessionId),
    AgentChild(SessionId),
}

impl SessionRoute {
    fn root_session_id(&self) -> &SessionId {
        match self {
            Self::Conversation(session_id) | Self::AgentChild(session_id) => session_id,
        }
    }

    fn forwards_to_root(&self, payload: &EventPayload) -> bool {
        match self {
            Self::Conversation(_) => true,
            Self::AgentChild(_) => agent_session_progress(payload).is_some(),
        }
    }
}

pub struct RuntimeEventBus {
    conversation_events: Mutex<HashMap<SessionId, broadcast::Sender<Arc<Event>>>>,
    session_routes: Mutex<HashMap<SessionId, SessionRoute>>,
    streaming: Mutex<HashMap<SessionId, Arc<Mutex<StreamingState>>>>,
    downstream_observers: ArcSwap<Vec<Arc<dyn SessionEventObserver>>>,
    notification_listeners: ArcSwap<Vec<NotificationListener>>,
    all_notifications: broadcast::Sender<Arc<RuntimeNotification>>,
    global_notifications: broadcast::Sender<Arc<RuntimeNotification>>,
}

impl RuntimeEventBus {
    pub const EVENT_CHANNEL_CAPACITY: usize = 1024;

    pub fn new() -> Self {
        let (all_notifications, _) = broadcast::channel(Self::EVENT_CHANNEL_CAPACITY);
        let (global_notifications, _) = broadcast::channel(Self::EVENT_CHANNEL_CAPACITY);
        Self {
            conversation_events: Mutex::new(HashMap::new()),
            session_routes: Mutex::new(HashMap::new()),
            streaming: Mutex::new(HashMap::new()),
            downstream_observers: ArcSwap::from_pointee(Vec::new()),
            notification_listeners: ArcSwap::from_pointee(Vec::new()),
            all_notifications,
            global_notifications,
        }
    }

    /// Subscribe to the complete process-wide notification stream (including session events).
    pub fn subscribe_all_notifications(&self) -> broadcast::Receiver<Arc<RuntimeNotification>> {
        self.all_notifications.subscribe()
    }

    /// Subscribe only to global notifications (status updates, registry changes, global custom
    /// events).
    pub fn subscribe_global_notifications(&self) -> broadcast::Receiver<Arc<RuntimeNotification>> {
        self.global_notifications.subscribe()
    }

    pub(crate) fn add_observer(&self, observer: Arc<dyn SessionEventObserver>) {
        self.downstream_observers.rcu(|current| {
            let mut next = (**current).clone();
            next.push(Arc::clone(&observer));
            next
        });
    }

    /// Registers a synchronous callback invoked inline whenever a [`RuntimeNotification`] is
    /// emitted, allowing protocol gateways to project into wire channels without async lag.
    pub fn add_notification_listener(
        &self,
        listener: impl Fn(&RuntimeNotification) + Send + Sync + 'static,
    ) {
        let listener: NotificationListener = Arc::new(listener);
        self.notification_listeners.rcu(|current| {
            let mut next = (**current).clone();
            next.push(Arc::clone(&listener));
            next
        });
    }

    pub fn subscribe_conversation_events(
        &self,
        session_id: &SessionId,
    ) -> broadcast::Receiver<Arc<Event>> {
        let mut fanouts = self.conversation_events.lock();
        fanouts
            .entry(session_id.clone())
            .or_insert_with(|| broadcast::channel(Self::EVENT_CHANNEL_CAPACITY).0)
            .subscribe()
    }

    pub fn register_conversation_children(
        &self,
        conversation_session_id: &SessionId,
        child_sessions: &HashMap<SessionId, SessionId>,
    ) {
        if child_sessions.is_empty() {
            return;
        }

        let mut routes = self.session_routes.lock();
        routes
            .entry(conversation_session_id.clone())
            .or_insert_with(|| SessionRoute::Conversation(conversation_session_id.clone()));
        for (initial_child_id, leaf_child_id) in child_sessions {
            let route = SessionRoute::AgentChild(conversation_session_id.clone());
            routes.insert(initial_child_id.clone(), route.clone());
            routes.insert(leaf_child_id.clone(), route);
        }
    }

    pub fn send_session_resumed(&self, state: Arc<SessionReadModel>) {
        let listeners = self.notification_listeners.load();
        let has_channels = self.global_notifications.receiver_count() > 0
            || self.all_notifications.receiver_count() > 0;
        if listeners.is_empty() && !has_channels {
            return;
        }
        let notification = Arc::new(RuntimeNotification::SessionResumed {
            session_id: state.identity.session_id.clone(),
            state,
        });
        notify_listeners(&listeners, &notification);
        self.broadcast_notification(notification);
    }

    pub(crate) fn send_status_item_update(&self, id: String, text: String) {
        self.send_notification(RuntimeNotification::StatusItemUpdate { id, text });
    }

    pub(crate) fn send_extension_command_result(
        &self,
        command_name: String,
        content: String,
        is_error: bool,
    ) {
        self.send_notification(RuntimeNotification::ExtensionCommandResult {
            command_name,
            content,
            is_error,
        });
    }

    pub(crate) fn notify_extension_registry_changed(&self) {
        self.send_notification(RuntimeNotification::ExtensionRegistryChanged);
    }

    pub fn send_notification(&self, notification: RuntimeNotification) {
        match notification {
            RuntimeNotification::Event(event) => self.publish_event(event),
            notification => {
                let listeners = self.notification_listeners.load();
                let notification = Arc::new(notification);
                notify_listeners(&listeners, &notification);
                self.broadcast_notification(notification);
            },
        }
    }

    pub fn publish_event(&self, event: Arc<Event>) {
        let forward_root = self.resolve_and_remember_event_route(&event);
        self.update_streaming_snapshot(&event);
        self.send_to_existing_conversation_fanout(&event.session_id, Arc::clone(&event));
        if let Some(root_session_id) = forward_root {
            self.send_to_existing_conversation_fanout(&root_session_id, Arc::clone(&event));
        }

        let listeners = self.notification_listeners.load();
        let send_global = self.global_notifications.receiver_count() > 0;
        let send_all = self.all_notifications.receiver_count() > 0;
        if (!listeners.is_empty() || send_global)
            && let Some(global) = extract_global_custom_event(&event)
        {
            notify_listeners(&listeners, &global);
            if send_global {
                let _ = self.global_notifications.send(Arc::new(global));
            }
        }
        if !listeners.is_empty() || send_all {
            if send_all {
                let event_notification = Arc::new(RuntimeNotification::Event(Arc::clone(&event)));
                notify_listeners(&listeners, &event_notification);
                let _ = self.all_notifications.send(event_notification);
            } else {
                let event_notification = RuntimeNotification::Event(Arc::clone(&event));
                notify_listeners(&listeners, &event_notification);
            }
        }

        let observers = self.downstream_observers.load();
        for observer in observers.iter() {
            observer.publish(Arc::clone(&event));
        }
    }

    fn broadcast_notification(&self, notification: Arc<RuntimeNotification>) {
        match notification.as_ref() {
            RuntimeNotification::Event(_) => {
                if self.all_notifications.receiver_count() > 0 {
                    let _ = self.all_notifications.send(notification);
                }
            },
            RuntimeNotification::GlobalCustomEvent { .. } => {
                if self.global_notifications.receiver_count() > 0 {
                    let _ = self.global_notifications.send(notification);
                }
            },
            RuntimeNotification::SessionResumed { .. }
            | RuntimeNotification::ExtensionCommandResult { .. }
            | RuntimeNotification::StatusItemUpdate { .. }
            | RuntimeNotification::ExtensionRegistryChanged => {
                let send_global = self.global_notifications.receiver_count() > 0;
                let send_all = self.all_notifications.receiver_count() > 0;
                if send_global && send_all {
                    let _ = self.global_notifications.send(Arc::clone(&notification));
                    let _ = self.all_notifications.send(notification);
                } else if send_global {
                    let _ = self.global_notifications.send(notification);
                } else if send_all {
                    let _ = self.all_notifications.send(notification);
                }
            },
        }
    }

    pub(crate) fn detach(&self, session_id: &SessionId) {
        self.forget_session_routes(session_id);
    }

    fn forget_session_routes(&self, session_id: &SessionId) {
        self.streaming.lock().remove(session_id);
        self.conversation_events.lock().remove(session_id);
        self.session_routes.lock().retain(|session, route| {
            session != session_id && route.root_session_id() != session_id
        });
    }

    pub fn streaming_snapshot(&self, session_id: &SessionId) -> Option<StreamingSnapshot> {
        let active = self.streaming.lock().get(session_id).cloned()?;
        let snapshot = {
            let state = active.lock();
            StreamingSnapshot {
                message_id: state.message_id.to_string(),
                text: state.text.clone(),
                reasoning_content: (!state.reasoning.is_empty()).then(|| state.reasoning.clone()),
            }
        };
        // The message can settle or be replaced while the snapshot text is copied.
        self.streaming
            .lock()
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &active))
            .then_some(snapshot)
    }

    fn existing_conversation_fanout(
        &self,
        session_id: &SessionId,
    ) -> Option<broadcast::Sender<Arc<Event>>> {
        self.conversation_events.lock().get(session_id).cloned()
    }

    fn send_to_existing_conversation_fanout(&self, session_id: &SessionId, event: Arc<Event>) {
        if let Some(fanout) = self.existing_conversation_fanout(session_id) {
            let _ = fanout.send(event);
        }
    }

    fn resolve_and_remember_event_route(&self, event: &Event) -> Option<SessionId> {
        let mut routes = self.session_routes.lock();
        match &event.payload {
            EventPayload::Durable(DurableEventPayload::SessionStarted(started)) => {
                let route = match &started.parent {
                    None => SessionRoute::Conversation(event.session_id.clone()),
                    Some(parent) => {
                        let root_id = match routes.get(&parent.session_id) {
                            Some(parent_route) => parent_route.root_session_id().clone(),
                            None => parent.session_id.clone(),
                        };
                        SessionRoute::AgentChild(root_id)
                    },
                };
                let forward_root = (route.root_session_id() != &event.session_id
                    && route.forwards_to_root(&event.payload))
                .then(|| route.root_session_id().clone());
                routes.insert(event.session_id.clone(), route);
                forward_root
            },
            EventPayload::Durable(DurableEventPayload::AgentSessionSpawned {
                child_session_id,
                ..
            }) => {
                let root_id = if let Some(existing) = routes.get(&event.session_id) {
                    existing.root_session_id().clone()
                } else {
                    let route = SessionRoute::Conversation(event.session_id.clone());
                    routes.insert(event.session_id.clone(), route);
                    event.session_id.clone()
                };
                routes.insert(child_session_id.clone(), SessionRoute::AgentChild(root_id));
                None
            },
            _ => {
                if let Some(existing) = routes.get(&event.session_id) {
                    return match existing {
                        SessionRoute::Conversation(_) => None,
                        SessionRoute::AgentChild(root_id)
                            if root_id != &event.session_id
                                && existing.forwards_to_root(&event.payload) =>
                        {
                            Some(root_id.clone())
                        },
                        SessionRoute::AgentChild(_) => None,
                    };
                }
                routes.insert(
                    event.session_id.clone(),
                    SessionRoute::Conversation(event.session_id.clone()),
                );
                None
            },
        }
    }

    fn update_streaming_snapshot(&self, event: &Event) {
        match &event.payload {
            EventPayload::Live(LiveEventPayload::AssistantMessageStarted { message_id }) => {
                self.streaming.lock().insert(
                    event.session_id.clone(),
                    Arc::new(Mutex::new(StreamingState {
                        message_id: message_id.clone(),
                        text: String::new(),
                        reasoning: String::new(),
                    })),
                );
            },
            EventPayload::Live(LiveEventPayload::AssistantMessageDelta { delta, .. }) => {
                let state = self.streaming.lock().get(&event.session_id).cloned();
                if let Some(state) = state {
                    let mut state = state.lock();
                    match delta {
                        AssistantDelta::Text(delta) => state.text.push_str(delta),
                        AssistantDelta::Reasoning(delta) => state.reasoning.push_str(delta),
                    }
                }
            },
            EventPayload::Durable(
                DurableEventPayload::AssistantMessage { .. }
                | DurableEventPayload::AssistantAttemptSettled { .. }
                | DurableEventPayload::TurnEnded { .. },
            ) => {
                self.streaming.lock().remove(&event.session_id);
            },
            _ => {},
        }
    }
}

impl SessionEventObserver for RuntimeEventBus {
    fn publish(&self, event: Arc<Event>) {
        self.publish_event(event);
    }
}

fn notify_listeners(listeners: &[NotificationListener], notification: &RuntimeNotification) {
    for listener in listeners {
        listener(notification);
    }
}

fn extract_global_custom_event(event: &Event) -> Option<RuntimeNotification> {
    let LiveEventPayload::CustomEvent(custom_event) = event.payload.as_live()? else {
        return None;
    };
    if custom_event.audience != CustomEventAudience::Global {
        return None;
    }
    Some(RuntimeNotification::GlobalCustomEvent {
        session_id: event.session_id.clone(),
        extension_id: custom_event.extension_id.clone(),
        event_type: custom_event.event_type.clone(),
        schema_version: custom_event.schema_version,
        payload: custom_event.payload.clone(),
    })
}

pub fn agent_session_progress(payload: &EventPayload) -> Option<AgentSessionProgressView> {
    match payload {
        EventPayload::Durable(payload) => match payload {
            DurableEventPayload::TurnStarted => Some(AgentSessionProgressView {
                phase: Phase::Thinking,
                current_tool: None,
            }),
            DurableEventPayload::ToolCallRequested { tool_name, .. } => {
                Some(AgentSessionProgressView {
                    phase: Phase::CallingTool,
                    current_tool: Some(tool_name.clone()),
                })
            },
            DurableEventPayload::ToolCallSettled { .. } => Some(AgentSessionProgressView {
                phase: Phase::Thinking,
                current_tool: None,
            }),
            DurableEventPayload::TurnEnded { .. } => Some(AgentSessionProgressView {
                phase: Phase::Idle,
                current_tool: None,
            }),
            DurableEventPayload::ErrorOccurred { .. } => Some(AgentSessionProgressView {
                phase: Phase::Error,
                current_tool: None,
            }),
            _ => None,
        },
        EventPayload::Live(payload) => match payload {
            LiveEventPayload::AgentRunStarted => Some(AgentSessionProgressView {
                phase: Phase::Thinking,
                current_tool: None,
            }),
            LiveEventPayload::AssistantMessageStarted { .. } => Some(AgentSessionProgressView {
                phase: Phase::Streaming,
                current_tool: None,
            }),
            LiveEventPayload::ToolCallPreviewStarted { .. } => Some(AgentSessionProgressView {
                phase: Phase::Streaming,
                current_tool: None,
            }),
            LiveEventPayload::ToolExecutionStarted { tool_name, .. } => {
                Some(AgentSessionProgressView {
                    phase: Phase::CallingTool,
                    current_tool: Some(tool_name.clone()),
                })
            },
            LiveEventPayload::AgentRunEnded { .. } => Some(AgentSessionProgressView {
                phase: Phase::Idle,
                current_tool: None,
            }),
            LiveEventPayload::ErrorOccurred { .. } => Some(AgentSessionProgressView {
                phase: Phase::Error,
                current_tool: None,
            }),
            _ => None,
        },
    }
}

impl Default for RuntimeEventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{
            DurableEvent, LiveEvent, PersistedSystemPrompt, SessionStarted, StoredEvent,
            SystemPromptSource,
        },
        tool::SessionToolSelection,
        types::{SessionId, ToolCallId},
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
    fn publish_without_subscriber_does_not_create_conversation_fanout() {
        let bus = RuntimeEventBus::new();
        let session_id = SessionId::new("session-1");

        bus.publish_event(turn_started(&session_id));

        assert!(bus.existing_conversation_fanout(&session_id).is_none());
    }

    #[test]
    fn streaming_state_is_retained_only_while_an_assistant_message_is_active() {
        let bus = RuntimeEventBus::new();
        let session_id = SessionId::new("session-1");
        let start = || LiveEventPayload::AssistantMessageStarted {
            message_id: "message-1".into(),
        };
        let delta = |delta| LiveEventPayload::AssistantMessageDelta {
            message_id: "message-1".into(),
            delta,
        };
        let tool_delta = || LiveEventPayload::ToolCallArgumentsDelta {
            message_id: "message-1".into(),
            call_id: "call-1".into(),
            delta: "{}".into(),
        };
        let publish = |payload| bus.publish_event(live(session_id.clone(), payload));

        publish(tool_delta());
        publish(delta(AssistantDelta::Text("stray text".into())));
        assert!(bus.streaming.lock().is_empty());

        publish(start());
        publish(delta(AssistantDelta::Text("answer".into())));
        publish(tool_delta());
        publish(delta(AssistantDelta::Reasoning("thought".into())));
        let snapshot = bus.streaming_snapshot(&session_id).unwrap();
        assert_eq!(snapshot.message_id, "message-1");
        assert_eq!(snapshot.text, "answer");
        assert_eq!(snapshot.reasoning_content.as_deref(), Some("thought"));

        bus.publish_event(durable(
            session_id.clone(),
            DurableEventPayload::AssistantAttemptSettled {
                message_id: "message-1".into(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Cancelled,
            },
        ));
        publish(tool_delta());
        assert!(bus.streaming_snapshot(&session_id).is_none());
        assert!(bus.streaming.lock().is_empty());

        publish(start());
        bus.detach(&session_id);
        publish(delta(AssistantDelta::Text("late text".into())));
        assert!(bus.streaming.lock().is_empty());
    }

    #[test]
    fn synchronous_listener_receives_domain_notifications_inline() {
        let bus = RuntimeEventBus::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        bus.add_notification_listener(move |notification| {
            seen_clone.lock().push(notification.clone());
        });

        bus.send_session_resumed(Arc::new(session_read_model("session-1")));
        bus.send_status_item_update("mode".into(), "plan".into());
        bus.send_extension_command_result("review".into(), "done".into(), false);
        bus.notify_extension_registry_changed();

        let captured = seen.lock();
        assert_eq!(captured.len(), 4);
        assert!(matches!(
            &captured[0],
            RuntimeNotification::SessionResumed { session_id, state }
                if session_id.as_str() == "session-1"
                    && state.identity.working_dir == "/workspace"
        ));
        assert!(matches!(
            &captured[1],
            RuntimeNotification::StatusItemUpdate { id, text }
                if id == "mode" && text == "plan"
        ));
        assert!(matches!(
            &captured[2],
            RuntimeNotification::ExtensionCommandResult {
                command_name,
                content,
                is_error: false,
            } if command_name == "review" && content == "done"
        ));
        assert!(matches!(
            &captured[3],
            RuntimeNotification::ExtensionRegistryChanged
        ));
    }

    #[tokio::test]
    async fn conversation_routes_filter_agent_noise_and_forward_progress() {
        let bus = RuntimeEventBus::new();
        let parent = SessionId::new("parent");
        let child = SessionId::new("child");
        let mut parent_rx = bus.subscribe_conversation_events(&parent);

        bus.publish_event(durable(
            parent.clone(),
            DurableEventPayload::AgentSessionSpawned {
                child_session_id: child.clone(),
                agent_name: "explore".into(),
                task: "inspect".into(),
                tool_selection: None,
                tool_call_id: Some(ToolCallId::new("agent-call")),
            },
        ));
        assert!(matches!(
            parent_rx.recv().await,
            Ok(event) if event.session_id == parent
        ));

        for _ in 0..=RuntimeEventBus::EVENT_CHANNEL_CAPACITY {
            bus.publish_event(live(
                child.clone(),
                LiveEventPayload::AssistantMessageDelta {
                    message_id: "message-1".into(),
                    delta: AssistantDelta::Text("token".into()),
                },
            ));
        }
        assert!(matches!(parent_rx.try_recv(), Err(TryRecvError::Empty)));

        bus.publish_event(live(
            child.clone(),
            LiveEventPayload::ToolCallPreviewStarted {
                message_id: "message".into(),
                call_id: "tool-1".into(),
                tool_name: "read".into(),
            },
        ));
        assert!(matches!(
            parent_rx.recv().await,
            Ok(event) if event.session_id == child
        ));
    }

    #[tokio::test]
    async fn custom_event_audience_routes_session_and_global_delivery() {
        use astrcode_core::event::CustomEventData;

        let bus = RuntimeEventBus::new();
        let session_id = SessionId::new("session-1");
        let mut conversation_rx = bus.subscribe_conversation_events(&session_id);
        let (global_tx, mut global_rx) = tokio::sync::mpsc::unbounded_channel();
        bus.add_notification_listener(move |notification| {
            if matches!(notification, RuntimeNotification::GlobalCustomEvent { .. }) {
                let _ = global_tx.send(notification.clone());
            }
        });

        bus.publish_event(durable(
            session_id.clone(),
            DurableEventPayload::CustomEvent(CustomEventData {
                extension_id: "audit".into(),
                event_type: "audit.recorded".into(),
                schema_version: 1,
                audience: CustomEventAudience::Session,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({}),
            }),
        ));
        assert!(matches!(
            conversation_rx.recv().await,
            Ok(event) if matches!(&event.payload, EventPayload::Durable(
                DurableEventPayload::CustomEvent(_)
            ))
        ));
        assert!(matches!(
            global_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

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
        assert!(matches!(
            conversation_rx.recv().await,
            Ok(event) if matches!(&event.payload, EventPayload::Live(
                LiveEventPayload::CustomEvent(_)
            ))
        ));
        assert!(matches!(
            global_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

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
        assert!(conversation_rx.recv().await.is_ok());
        assert!(matches!(
            global_rx.recv().await,
            Some(RuntimeNotification::GlobalCustomEvent {
                session_id: broadcast_session,
                extension_id,
                event_type,
                schema_version: 1,
                ..
            }) if broadcast_session == session_id
                && extension_id == "questions"
                && event_type == "question.pending"
        ));
    }

    #[test]
    fn broadcast_channels_route_all_and_global_notifications() {
        use astrcode_core::event::CustomEventData;

        let bus = RuntimeEventBus::new();
        let session_id = SessionId::new("session-1");
        let mut all_rx = bus.subscribe_all_notifications();
        let mut global_rx = bus.subscribe_global_notifications();

        bus.publish_event(turn_started(&session_id));
        assert!(matches!(
            all_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::Event(ev)) if ev.session_id == session_id
        ));
        assert!(matches!(global_rx.try_recv(), Err(TryRecvError::Empty)));

        bus.send_status_item_update("mode".into(), "plan".into());
        assert!(matches!(
            all_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::StatusItemUpdate { id, text }) if id == "mode" && text == "plan"
        ));
        assert!(matches!(
            global_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::StatusItemUpdate { id, text }) if id == "mode" && text == "plan"
        ));

        bus.publish_event(live(
            session_id.clone(),
            LiveEventPayload::CustomEvent(CustomEventData {
                extension_id: "questions".into(),
                event_type: "question.pending".into(),
                schema_version: 1,
                audience: CustomEventAudience::Global,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({}),
            }),
        ));
        // `all_notifications` receives the raw event; `global_notifications` receives
        // GlobalCustomEvent.
        assert!(matches!(
            all_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::Event(ev)) if ev.session_id == session_id
        ));
        assert!(matches!(all_rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(
            global_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::GlobalCustomEvent {
                session_id: sid,
                extension_id,
                event_type,
                ..
            }) if *sid == session_id && extension_id == "questions" && event_type == "question.pending"
        ));
    }
}
