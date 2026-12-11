use std::collections::{HashMap, HashSet};

use astrcode_core::{
    event::{DurableEventPayload, Event, Phase},
    types::SessionId,
};
use astrcode_protocol::http::ConversationDeltaDto;
use astrcode_runtime::runtime_event_bus::{AgentSessionProgressView, agent_session_progress};

use crate::protocol_mapping::agent_session_progress_to_dto;

/// Tracks active child sessions for the parent conversation and deduplicates progress deltas.
pub(super) struct ChildSessionTracker {
    active_children: HashSet<SessionId>,
    last_progress: HashMap<SessionId, AgentSessionProgressView>,
}

impl ChildSessionTracker {
    pub(super) fn new(children: &[SessionId], last_phase: HashMap<SessionId, Phase>) -> Self {
        Self {
            active_children: children.iter().cloned().collect(),
            last_progress: last_phase
                .into_iter()
                .map(|(session_id, phase)| {
                    (
                        session_id,
                        AgentSessionProgressView {
                            phase,
                            current_tool: None,
                        },
                    )
                })
                .collect(),
        }
    }

    pub(super) fn update_from_parent_event(&mut self, event: &Event) {
        let Some(payload) = event.payload.as_durable() else {
            return;
        };
        match payload {
            DurableEventPayload::AgentSessionSpawned {
                child_session_id, ..
            } => {
                self.active_children.insert(child_session_id.clone());
                self.last_progress.insert(
                    child_session_id.clone(),
                    AgentSessionProgressView {
                        phase: Phase::Thinking,
                        current_tool: None,
                    },
                );
            },
            DurableEventPayload::AgentSessionSettled {
                child_session_id, ..
            }
            | DurableEventPayload::AgentSessionRecycled { child_session_id } => {
                self.active_children.remove(child_session_id);
                self.last_progress.remove(child_session_id);
            },
            _ => {},
        }
    }

    pub(super) fn is_tracked_event(&self, event: &Event) -> bool {
        self.active_children.contains(&event.session_id)
    }

    pub(super) fn active_child_ids(&self) -> Vec<SessionId> {
        self.active_children.iter().cloned().collect()
    }

    pub(super) fn project_event(&mut self, event: &Event) -> Option<ConversationDeltaDto> {
        if !self.active_children.contains(&event.session_id) {
            return None;
        }
        let progress = agent_session_progress(&event.payload)?;
        if self.last_progress.get(&event.session_id) == Some(&progress) {
            return None;
        }
        self.last_progress
            .insert(event.session_id.clone(), progress.clone());

        Some(ConversationDeltaDto::AgentSessionUpdated {
            agent_session: agent_session_progress_to_dto(&event.session_id, progress),
        })
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::event::{DurableEvent, LiveEvent, LiveEventPayload, StoredEvent};

    use super::*;

    fn durable(session_id: SessionId, payload: DurableEventPayload) -> Event {
        StoredEvent::new(1, DurableEvent::session(session_id, payload)).into()
    }

    fn live(session_id: SessionId, payload: LiveEventPayload) -> Event {
        LiveEvent::session(session_id, payload).into()
    }

    #[test]
    fn tracks_phase_and_deduplicates_progress() {
        let initial = SessionId::from("child-initial");
        let mut tracker = ChildSessionTracker::new(
            std::slice::from_ref(&initial),
            HashMap::from([(initial.clone(), Phase::Thinking)]),
        );

        let duplicate = durable(initial.clone(), DurableEventPayload::TurnStarted);
        assert!(tracker.project_event(&duplicate).is_none());

        let tool = live(
            initial.clone(),
            LiveEventPayload::ToolCallPreviewStarted {
                message_id: "message".into(),
                call_id: "call-1".into(),
                tool_name: "read".into(),
            },
        );
        assert!(matches!(
            tracker.project_event(&tool),
            Some(ConversationDeltaDto::AgentSessionUpdated { .. })
        ));

        let repeated_tool = durable(
            initial.clone(),
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "call-1".to_owned(),
                call_id: "call-1".into(),
                tool_name: "read".into(),
                arguments: (serde_json::json!({})).to_string(),
            },
        );
        assert!(tracker.project_event(&repeated_tool).is_some());

        let text_delta = live(
            initial.clone(),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "message-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("token".into()),
            },
        );
        assert!(tracker.project_event(&text_delta).is_none());

        let streaming = live(
            initial,
            LiveEventPayload::AssistantMessageStarted {
                message_id: "message-1".into(),
            },
        );
        assert!(matches!(
            tracker.project_event(&streaming),
            Some(ConversationDeltaDto::AgentSessionUpdated { .. })
        ));
    }
}
