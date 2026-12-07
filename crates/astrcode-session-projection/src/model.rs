//! Session read model 的根组合、身份、统计与跨子投影查询。

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    config::SessionModelOverride,
    event::{ParentSessionRef, Phase, SessionStarted},
    time::format_rfc3339,
    tool::SessionToolSelection,
    types::{Cursor, SessionId},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    AgentSessionLinkView, AgentSessionStatus, SessionExecutionState, SessionModelContext,
    SessionPresentation, SessionSystemPrompt, UnansweredToolCall,
};

/// 会话事件流的内部读模型。
///
/// 这是 storage/domain 边界类型，不是 wire DTO。它只能由事件日志重建，并由上层映射
/// 到具体传输协议。
#[derive(Debug, Clone, PartialEq)]
pub struct SessionReadModel {
    pub identity: SessionIdentity,
    pub stats: SessionEventStats,
    pub system_prompt: Arc<SessionSystemPrompt>,
    pub model_context: SessionModelContext,
    pub presentation: SessionPresentation,
    pub execution: SessionExecutionState,
    pub agent_sessions: Vec<AgentSessionLinkView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub session_id: SessionId,
    pub working_dir: String,
    pub model_id: String,
    pub model_override: Option<SessionModelOverride>,
    pub parent: Option<ParentSessionRef>,
    pub tool_selection: SessionToolSelection,
    pub source_extension: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEventStats {
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub last_seq: u64,
    pub event_count: usize,
}

impl SessionReadModel {
    pub(super) fn from_started(
        session_id: SessionId,
        started: &SessionStarted,
        timestamp: Timestamp,
    ) -> Self {
        Self {
            identity: SessionIdentity {
                session_id,
                working_dir: started.working_dir.clone(),
                model_id: started.model_id.clone(),
                model_override: started.model_override.clone(),
                parent: started.parent.clone(),
                tool_selection: started.tool_selection.clone(),
                source_extension: started.source_extension.clone(),
            },
            stats: SessionEventStats {
                created_at: timestamp,
                updated_at: timestamp,
                last_seq: 0,
                event_count: 1,
            },
            system_prompt: Arc::new(SessionSystemPrompt {
                text: started.initial_system_prompt.text.clone(),
                extra: started.initial_system_prompt.extra_system_prompt.clone(),
                fingerprint: started.initial_system_prompt.fingerprint.clone(),
                source: started.initial_system_prompt.source,
            }),
            model_context: SessionModelContext::default(),
            presentation: SessionPresentation::default(),
            execution: SessionExecutionState::default(),
            agent_sessions: Vec::new(),
        }
    }

    pub fn has_messages(&self) -> bool {
        !self.model_context.messages.is_empty()
    }

    pub fn cursor(&self) -> Cursor {
        self.stats.last_seq.to_string()
    }

    pub fn first_user_message(&self) -> Option<&str> {
        self.presentation.first_user_message.as_deref()
    }

    pub fn to_summary(&self) -> SessionSummary {
        SessionSummary {
            session_id: self.identity.session_id.clone(),
            created_at: format_rfc3339(self.stats.created_at),
            updated_at: format_rfc3339(self.stats.updated_at),
            working_dir: self.identity.working_dir.clone(),
            model_id: self.identity.model_id.clone(),
            model_override: self.identity.model_override.clone(),
            parent_session_id: self
                .identity
                .parent
                .as_ref()
                .map(|parent| parent.session_id.clone()),
            phase: self.execution.phase,
            latest_cursor: self.cursor(),
            first_user_message: self.first_user_message().map(str::to_owned),
            source_extension: self.identity.source_extension.clone(),
        }
    }

    pub fn needs_startup_repair(&self) -> bool {
        !matches!(self.execution.phase, Phase::Idle | Phase::Error)
            || self.execution.active_step.is_some()
            || self
                .model_context
                .has_requested_tool_calls(&self.execution.pending_tool_calls)
            || self.model_context.has_tail_unanswered_tool_calls()
            || self
                .agent_sessions
                .iter()
                .any(|link| link.status == AgentSessionStatus::Running)
            || !self.execution.pending_inputs.is_empty()
    }

    /// 返回 abort / repair 时必须补齐的 tool call。
    pub fn tool_calls_needing_interruption(&self) -> Vec<UnansweredToolCall> {
        let mut calls = self
            .model_context
            .requested_tool_calls(&self.execution.pending_tool_calls);
        let mut seen = calls
            .iter()
            .map(|call| call.call_id.clone())
            .collect::<HashSet<_>>();

        for call in self.model_context.tail_unanswered_tool_calls() {
            if seen.insert(call.call_id.clone()) {
                calls.push(call);
            }
        }
        calls
    }
}

/// 会话列表摘要读模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub created_at: String,
    pub updated_at: String,
    pub working_dir: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<SessionModelOverride>,
    pub parent_session_id: Option<SessionId>,
    pub phase: Phase,
    pub latest_cursor: Cursor,
    pub first_user_message: Option<String>,
    pub source_extension: Option<String>,
}
