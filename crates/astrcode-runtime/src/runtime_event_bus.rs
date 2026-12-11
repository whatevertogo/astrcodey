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

pub struct RuntimeEventBus {
    /// Lock order invariant: when acquiring both, always lock `conversation_events`
    /// before `session_routes`.
    conversation_events: Mutex<HashMap<SessionId, broadcast::Sender<Arc<Event>>>>,
    /// Maps non-root child sessions to their root conversation session; root sessions
    /// are intentionally absent so idle root sessions never retain map entries.
    session_routes: Mutex<HashMap<SessionId, SessionId>>,
    streaming: Mutex<HashMap<SessionId, Arc<Mutex<StreamingState>>>>,
    downstream_observers: ArcSwap<Vec<Arc<dyn SessionEventObserver>>>,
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

    pub fn subscribe_conversation_events(
        &self,
        session_id: &SessionId,
    ) -> broadcast::Receiver<Arc<Event>> {
        let mut fanouts = self.conversation_events.lock();
        self.prune_dead_fanouts_locked(&mut fanouts, Some(session_id));
        fanouts
            .entry(session_id.clone())
            .or_insert_with(|| broadcast::channel(Self::EVENT_CHANNEL_CAPACITY).0)
            .subscribe()
    }

    pub fn register_conversation_children(
        &self,
        conversation_session_id: &SessionId,
        child_sessions: &[SessionId],
    ) {
        if child_sessions.is_empty() {
            return;
        }

        let mut routes = self.session_routes.lock();
        let root_id = routes
            .get(conversation_session_id)
            .cloned()
            .unwrap_or_else(|| conversation_session_id.clone());
        for child_id in child_sessions {
            if child_id != &root_id {
                routes.insert(child_id.clone(), root_id.clone());
            }
        }
    }

    pub fn send_session_resumed(&self, state: Arc<SessionReadModel>) {
        if self.global_notifications.receiver_count() == 0
            && self.all_notifications.receiver_count() == 0
        {
            return;
        }
        let notification = Arc::new(RuntimeNotification::SessionResumed {
            session_id: state.identity.session_id.clone(),
            state,
        });
        self.broadcast_notification(notification);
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
            notification => self.broadcast_notification(Arc::new(notification)),
        }
    }

    pub fn publish_event(&self, event: Arc<Event>) {
        let forward_root = self.resolve_and_remember_event_route(&event);
        self.update_streaming_snapshot(&event);
        self.send_to_existing_conversation_fanout(&event.session_id, Arc::clone(&event));
        if let Some(root_session_id) = forward_root {
            self.send_to_existing_conversation_fanout(&root_session_id, Arc::clone(&event));
        }

        if self.global_notifications.receiver_count() > 0
            && let Some(global) = extract_global_custom_event(&event)
        {
            let _ = self.global_notifications.send(Arc::new(global));
        }
        if self.all_notifications.receiver_count() > 0 {
            let _ = self
                .all_notifications
                .send(Arc::new(RuntimeNotification::Event(Arc::clone(&event))));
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
        let mut fanouts = self.conversation_events.lock();
        fanouts.remove(session_id);
        self.session_routes
            .lock()
            .retain(|child, root| child != session_id && root != session_id);
    }

    fn prune_dead_fanouts_locked(
        &self,
        fanouts: &mut HashMap<SessionId, broadcast::Sender<Arc<Event>>>,
        keep: Option<&SessionId>,
    ) {
        let mut pruned_roots = Vec::new();
        fanouts.retain(|session_id, sender| {
            if Some(session_id) != keep && sender.receiver_count() == 0 {
                pruned_roots.push(session_id.clone());
                false
            } else {
                true
            }
        });
        if !pruned_roots.is_empty() {
            self.session_routes.lock().retain(|child, root| {
                !pruned_roots.contains(child) && !pruned_roots.contains(root)
            });
        }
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

    #[cfg(test)]
    fn existing_conversation_fanout(
        &self,
        session_id: &SessionId,
    ) -> Option<broadcast::Sender<Arc<Event>>> {
        self.conversation_events
            .lock()
            .get(session_id)
            .filter(|sender| sender.receiver_count() > 0)
            .cloned()
    }

    fn send_to_existing_conversation_fanout(&self, session_id: &SessionId, event: Arc<Event>) {
        let fanout = {
            let mut fanouts = self.conversation_events.lock();
            match fanouts.get(session_id) {
                Some(sender) if sender.receiver_count() > 0 => Some(sender.clone()),
                Some(_) => {
                    fanouts.remove(session_id);
                    self.session_routes
                        .lock()
                        .retain(|child, root| child != session_id && root != session_id);
                    None
                },
                None => None,
            }
        };
        if let Some(fanout) = fanout
            && fanout.send(event).is_err()
        {
            let mut fanouts = self.conversation_events.lock();
            if fanouts
                .get(session_id)
                .is_some_and(|sender| sender.receiver_count() == 0)
            {
                fanouts.remove(session_id);
                self.session_routes
                    .lock()
                    .retain(|child, root| child != session_id && root != session_id);
            }
        }
    }

    fn resolve_and_remember_event_route(&self, event: &Event) -> Option<SessionId> {
        let mut routes = self.session_routes.lock();
        match &event.payload {
            EventPayload::Durable(DurableEventPayload::SessionStarted(started)) => {
                match &started.parent {
                    None => {
                        routes.remove(&event.session_id);
                        None
                    },
                    Some(parent) => {
                        let root_id = routes
                            .get(&parent.session_id)
                            .cloned()
                            .unwrap_or_else(|| parent.session_id.clone());
                        let forward_root = (root_id != event.session_id
                            && agent_session_progress(&event.payload).is_some())
                        .then(|| root_id.clone());
                        if root_id != event.session_id {
                            routes.insert(event.session_id.clone(), root_id);
                        }
                        forward_root
                    },
                }
            },
            EventPayload::Durable(DurableEventPayload::AgentSessionSpawned {
                child_session_id,
                ..
            }) => {
                let root_id = routes
                    .get(&event.session_id)
                    .cloned()
                    .unwrap_or_else(|| event.session_id.clone());
                if child_session_id != &root_id {
                    routes.insert(child_session_id.clone(), root_id);
                }
                None
            },
            EventPayload::Durable(DurableEventPayload::AgentSessionRecycled {
                child_session_id,
            }) => {
                routes.remove(child_session_id);
                None
            },
            _ => routes
                .get(&event.session_id)
                .filter(|root_id| {
                    *root_id != &event.session_id
                        && agent_session_progress(&event.payload).is_some()
                })
                .cloned(),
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
    fn broadcast_subscribers_receive_domain_notifications() {
        let bus = RuntimeEventBus::new();
        let mut rx = bus.subscribe_all_notifications();

        bus.send_session_resumed(Arc::new(session_read_model("session-1")));
        bus.send_extension_command_result("review".into(), "done".into(), false);
        bus.notify_extension_registry_changed();

        assert!(matches!(
            rx.try_recv().unwrap().as_ref(),
            RuntimeNotification::SessionResumed { session_id, state }
                if session_id.as_str() == "session-1"
                    && state.identity.working_dir == "/workspace"
        ));
        assert!(matches!(
            rx.try_recv().unwrap().as_ref(),
            RuntimeNotification::ExtensionCommandResult {
                command_name,
                content,
                is_error: false,
            } if command_name == "review" && content == "done"
        ));
        assert!(matches!(
            rx.try_recv().unwrap().as_ref(),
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
        let mut global_rx = bus.subscribe_global_notifications();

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
        assert!(matches!(global_rx.try_recv(), Err(TryRecvError::Empty)));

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
        assert!(conversation_rx.recv().await.is_ok());
        assert!(matches!(
            global_rx.recv().await.unwrap().as_ref(),
            RuntimeNotification::GlobalCustomEvent {
                session_id: broadcast_session,
                extension_id,
                event_type,
                schema_version: 1,
                ..
            } if *broadcast_session == session_id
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

        bus.notify_extension_registry_changed();
        assert!(matches!(
            all_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::ExtensionRegistryChanged)
        ));
        assert!(matches!(
            global_rx.try_recv().as_deref(),
            Ok(RuntimeNotification::ExtensionRegistryChanged)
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

    #[test]
    fn dead_conversation_fanouts_and_stale_routes_are_pruned() {
        let bus = RuntimeEventBus::new();
        let root_a = SessionId::new("root-a");
        let child_a = SessionId::new("child-a");
        let root_b = SessionId::new("root-b");
        let child_b = SessionId::new("child-b");
        let unsubscribed = SessionId::new("unsubscribed");

        // Publishing on an unsubscribed root session must not retain a route entry.
        bus.publish_event(turn_started(&unsubscribed));
        assert!(bus.conversation_events.lock().is_empty());
        assert!(bus.session_routes.lock().is_empty());

        // Dropping the last subscriber prunes both fanout and child routes on publish.
        bus.register_conversation_children(&root_a, std::slice::from_ref(&child_a));
        let rx_a = bus.subscribe_conversation_events(&root_a);
        assert_eq!(bus.conversation_events.lock().len(), 1);
        assert_eq!(bus.session_routes.lock().len(), 1);
        drop(rx_a);

        bus.publish_event(turn_started(&root_a));
        assert!(bus.conversation_events.lock().is_empty());
        assert!(bus.session_routes.lock().is_empty());

        // Subscribing to another session also prunes dead fanouts and their child routes.
        bus.register_conversation_children(&root_a, std::slice::from_ref(&child_a));
        let rx_a = bus.subscribe_conversation_events(&root_a);
        drop(rx_a);
        bus.register_conversation_children(&root_b, std::slice::from_ref(&child_b));
        let _rx_b = bus.subscribe_conversation_events(&root_b);
        assert!(!bus.conversation_events.lock().contains_key(&root_a));
        assert!(!bus.session_routes.lock().contains_key(&child_a));
        assert!(bus.conversation_events.lock().contains_key(&root_b));
        assert_eq!(bus.session_routes.lock().get(&child_b), Some(&root_b));

        // Re-registering children right before re-subscribing to the same dead session preserves
        // the newly registered child routes.
        drop(_rx_b);
        bus.register_conversation_children(&root_b, std::slice::from_ref(&child_b));
        let mut rx_b = bus.subscribe_conversation_events(&root_b);
        assert_eq!(bus.session_routes.lock().get(&child_b), Some(&root_b));
        bus.publish_event(turn_started(&child_b));
        assert!(matches!(
            rx_b.try_recv(),
            Ok(event) if event.session_id == child_b
        ));
    }
}
