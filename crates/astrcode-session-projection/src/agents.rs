//! 父 session 可见的 child-agent 链接与终态投影。

use astrcode_core::{
    event::{AgentSessionOutcome, DurableEventPayload, StoredEvent},
    types::{SessionId, ToolCallId},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSessionStatus {
    Running,
    Completed,
    Failed,
}

/// 父会话派生的子 Agent 会话链接。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionLinkView {
    pub child_session_id: SessionId,
    pub tool_call_id: Option<ToolCallId>,
    pub agent_name: String,
    pub task: String,
    pub status: AgentSessionStatus,
    pub summary: Option<String>,
    pub error: Option<String>,
}

pub(crate) fn apply_event(event: &StoredEvent, links: &mut Vec<AgentSessionLinkView>) {
    match &event.payload {
        DurableEventPayload::AgentSessionSpawned {
            child_session_id,
            agent_name,
            task,
            tool_call_id,
            ..
        } => links.push(AgentSessionLinkView {
            child_session_id: child_session_id.clone(),
            tool_call_id: tool_call_id.clone(),
            agent_name: agent_name.clone(),
            task: task.clone(),
            status: AgentSessionStatus::Running,
            summary: None,
            error: None,
        }),
        DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome: AgentSessionOutcome::Completed { summary },
        } => {
            if let Some(link) = find_link(links, child_session_id) {
                link.status = AgentSessionStatus::Completed;
                link.summary = Some(summary.clone());
                link.error = None;
            }
        },
        DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome: AgentSessionOutcome::Failed { error },
        } => {
            if let Some(link) = find_link(links, child_session_id) {
                link.status = AgentSessionStatus::Failed;
                link.error = Some(error.clone());
                link.summary = None;
            }
        },
        DurableEventPayload::AgentSessionRecycled { child_session_id } => {
            links.retain(|link| link.child_session_id != *child_session_id);
        },
        _ => {},
    }
}

fn find_link<'a>(
    links: &'a mut [AgentSessionLinkView],
    child_session_id: &SessionId,
) -> Option<&'a mut AgentSessionLinkView> {
    links
        .iter_mut()
        .rfind(|link| link.child_session_id == *child_session_id)
}

#[cfg(test)]
mod tests {
    use astrcode_core::event::{DurableEvent, StoredEvent};

    use super::*;

    #[test]
    fn settled_event_updates_latest_entry_when_child_session_is_relinked() {
        let child = SessionId::from("child-1");
        let parent = SessionId::from("parent-1");
        let mut links = Vec::new();
        let make = |seq, payload| StoredEvent {
            seq,
            event: DurableEvent::session(parent.clone(), payload),
        };

        apply_event(
            &make(
                1,
                DurableEventPayload::AgentSessionSpawned {
                    child_session_id: child.clone(),
                    agent_name: "explore".into(),
                    task: "first".into(),
                    tool_selection: Default::default(),
                    tool_call_id: None,
                },
            ),
            &mut links,
        );
        apply_event(
            &make(
                2,
                DurableEventPayload::AgentSessionSettled {
                    child_session_id: child.clone(),
                    outcome: AgentSessionOutcome::Completed {
                        summary: "first done".into(),
                    },
                },
            ),
            &mut links,
        );
        apply_event(
            &make(
                3,
                DurableEventPayload::AgentSessionSpawned {
                    child_session_id: child.clone(),
                    agent_name: "explore".into(),
                    task: "second".into(),
                    tool_selection: Default::default(),
                    tool_call_id: None,
                },
            ),
            &mut links,
        );
        apply_event(
            &make(
                4,
                DurableEventPayload::AgentSessionSettled {
                    child_session_id: child.clone(),
                    outcome: AgentSessionOutcome::Completed {
                        summary: "second done".into(),
                    },
                },
            ),
            &mut links,
        );

        assert_eq!(links.len(), 2);
        assert_eq!(links[0].status, AgentSessionStatus::Completed);
        assert_eq!(links[0].summary.as_deref(), Some("first done"));
        assert_eq!(links[1].status, AgentSessionStatus::Completed);
        assert_eq!(links[1].summary.as_deref(), Some("second done"));
    }
}
