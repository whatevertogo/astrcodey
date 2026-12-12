//! Wire contracts for the session host capability.

use serde::{Deserialize, Serialize};

use super::llm::HostLlmMessage;
use crate::wire::{
    operation::ValidateHostRequest,
    session::{SessionMessageOriginDto, SessionPhaseDto, SessionToolSelectionDto},
};

/// Stable summary returned by the narrow session-history domain.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionSummary {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub source_extension: Option<String>,
    pub working_dir: String,
    pub model_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub latest_cursor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionSummariesOutput {
    pub sessions: Vec<HostSessionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionTranscriptMessage {
    pub message: HostLlmMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub origin: Option<SessionMessageOriginDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionTranscript {
    pub session_id: String,
    pub messages: Vec<HostSessionTranscriptMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionProviderMessagesOutput {
    pub session_id: String,
    pub messages: Vec<HostLlmMessage>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionTokenUsage {
    pub total_tokens: u64,
    pub model_context_window: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionTokenUsageOutput {
    pub usage: Option<HostSessionTokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionInputRequest {
    pub target_session_id: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostSessionDeliveryOutput {
    Started { turn_id: String },
    Injected { turn_id: String },
    Queued { queue_len: usize },
}

/// Result of idempotently requesting cancellation of the active turn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionCancelOutput {
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionExecutionView {
    pub phase: SessionPhaseDto,
    pub active_turn_id: Option<String>,
    pub queued_inputs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostConfigureSessionToolsRequest {
    pub session_id: String,
    pub selection: SessionToolSelectionDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostConfigureSessionToolsOutput {
    pub selection: SessionToolSelectionDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostConfigureSessionModelRequest {
    pub target_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preference: Option<String>,
    #[serde(default)]
    pub inherit_default: bool,
}

impl HostConfigureSessionModelRequest {
    pub fn for_model(
        target_session_id: impl Into<String>,
        profile_name: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            target_session_id: target_session_id.into(),
            profile_name: Some(profile_name.into()),
            model_id: Some(model_id.into()),
            model_preference: None,
            inherit_default: false,
        }
    }

    pub fn for_preference(
        target_session_id: impl Into<String>,
        model_preference: impl Into<String>,
    ) -> Self {
        Self {
            target_session_id: target_session_id.into(),
            profile_name: None,
            model_id: None,
            model_preference: Some(model_preference.into()),
            inherit_default: false,
        }
    }

    pub fn inherit_default(target_session_id: impl Into<String>) -> Self {
        Self {
            target_session_id: target_session_id.into(),
            profile_name: None,
            model_id: None,
            model_preference: None,
            inherit_default: true,
        }
    }
}

impl ValidateHostRequest for HostConfigureSessionModelRequest {
    fn validate(&self) -> Result<(), String> {
        if self.target_session_id.trim().is_empty() {
            return Err("target_session_id must not be empty".to_owned());
        }
        astrcode_core::config::SessionModelTarget::from_fields(
            self.inherit_default,
            self.profile_name.as_deref(),
            self.model_id.as_deref(),
            self.model_preference.as_deref(),
        )
        .map(|_| ())
        .map_err(str::to_owned)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostConfigureSessionModelOutput {
    pub profile_name: String,
    pub model_id: String,
    pub provider_kind: String,
    pub is_override: bool,
}
