//! Wire contracts for the LLM host capability.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Session prefix anchor allowing a host LLM call to reuse a session's KV cache prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostLlmSessionPrefix {
    pub session_id: String,
    /// Optional decimal event sequence cursor; defaults to the session's latest completed prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Typed request shared by bundled and worker model clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostLlmChatRequest {
    pub messages: Vec<HostLlmMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    /// Optional explicit provider profile override; defaults to current session/global model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// Optional explicit model identifier (or `"profile/model"` / unique model id when
    /// `profile_name` is omitted); defaults to current session/global model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Optional session prefix to prepend verbatim (tools + system prompt + completed history
    /// up to `cursor`) so the provider KV cache can be reused without mutating the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_prefix: Option<HostLlmSessionPrefix>,
}

impl HostLlmChatRequest {
    pub fn new(messages: Vec<HostLlmMessage>) -> Self {
        Self {
            messages,
            max_output_tokens: None,
            profile_name: None,
            model_id: None,
            session_prefix: None,
        }
    }

    /// Caps this request's generated output without changing the configured model limit.
    pub fn with_max_output_tokens(mut self, max_output_tokens: usize) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    /// Targets an explicit `(profile_name, model_id)` pair for this request.
    pub fn with_model(
        mut self,
        profile_name: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        self.profile_name = Some(profile_name.into());
        self.model_id = Some(model_id.into());
        self
    }

    /// Targets a specific model preference (`"profile/model"` or unambiguous `"model_id"`).
    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.profile_name = None;
        self.model_id = Some(model_id.into());
        self
    }

    /// Prepends the given session's completed prefix up to `cursor` (or current head) for cache
    /// reuse using that session's own model and tool catalog.
    pub fn with_session_prefix(
        mut self,
        session_id: impl Into<String>,
        cursor: Option<String>,
    ) -> Self {
        self.session_prefix = Some(HostLlmSessionPrefix {
            session_id: session_id.into(),
            cursor,
        });
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostAvailableModel {
    pub profile_name: String,
    pub model_id: String,
    pub provider_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostListModelsOutput {
    pub models: Vec<HostAvailableModel>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostLlmRole {
    System,
    User,
    Assistant,
    Tool,
}

impl HostLlmRole {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostLlmContent {
    Text {
        text: String,
    },
    Image {
        base64: String,
        media_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    ToolCall {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_call_id: Option<String>,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_arguments: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostLlmMessage {
    pub role: HostLlmRole,
    pub content: Vec<HostLlmContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// Token usage reported by a completed host model call.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostLlmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

/// Completed non-streaming model response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostLlmChatOutput {
    pub content: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<HostLlmUsage>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_tool_calls: bool,
}
