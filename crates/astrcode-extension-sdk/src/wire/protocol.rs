//! Shared wire error and model-stream event payloads.
//!
//! S5R subprocess framing, handshake messages, and peer codec helpers live in
//! `astrcode_s5r_runtime::wire`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire::WireErrorCode;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelStreamEvent {
    Started,
    Retrying {
        attempt: u32,
        delay_ms: u64,
    },
    Recovered {
        attempt: u32,
    },
    ContentDelta {
        content: String,
    },
    ThinkingDelta {
        content: String,
    },
    ToolCallStart {
        tool_call_id: String,
        name: String,
        arguments: String,
    },
    ToolCallDelta {
        tool_call_id: String,
        delta: String,
    },
    /// The model has finished streaming this call’s arguments.
    ToolCallCompleted {
        tool_call_id: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Completed {
        output: Value,
    },
    Failed {
        error: ErrorPayload,
    },
}

impl ModelStreamEvent {
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed { .. } | Self::Failed { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<Value>>,
}

impl ErrorPayload {
    pub fn new(code: WireErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code.as_str().into(),
            message: message.into(),
            hint: None,
            retryable: false,
            details: None,
        }
    }

    pub fn code_enum(&self) -> Option<WireErrorCode> {
        WireErrorCode::parse(&self.code)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub const fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }
}

impl fmt::Display for ErrorPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_error_codes_are_preserved_losslessly() {
        let error: ErrorPayload = serde_json::from_value(serde_json::json!({
            "code": "future_remote_failure",
            "message": "new peer error"
        }))
        .unwrap();
        assert_eq!(error.code, "future_remote_failure");
        assert_eq!(error.code_enum(), None);
    }

    #[test]
    fn model_stream_events_and_errors_reject_unknown_fields() {
        assert!(
            serde_json::from_value::<ModelStreamEvent>(serde_json::json!({
                "type": "content_delta",
                "content": "delta",
                "unknown": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ErrorPayload>(serde_json::json!({
                "code": "invalid_input",
                "message": "bad",
                "unknown": true
            }))
            .is_err()
        );
    }
}
