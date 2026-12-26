//! Core types used across the hook system: enums, registration structs, and utility types.
//!
//! Pure hook payloads, events, and shared option types live in `astrcode_core::hooks` and are
//! re-exported here so extension authors have a single stable import surface.

use std::sync::Arc;

pub use astrcode_core::hooks::{
    CompactContributions, CompactEvent, CompactRetainedContext, ContinueAfterStopLimit,
    ContinueAfterStopOptions, ExchangeSummary, HookMode, LlmErrorSummary, PromptCacheTier,
    PromptContributions, PromptSection, PromptSectionMerge, ProviderContributionId,
    ProviderRequestErrorOptions, ProviderRequestId, ToolHookTarget, prompt_anchors,
};
use astrcode_core::{event::EventSendError, runtime_ports::RuntimePortError};

use crate::WireErrorCode;

// ─── Registration structs ──────────────────────────────────────────────

#[derive(Clone)]
pub struct ToolHookRegistration<H: ?Sized> {
    pub mode: HookMode,
    pub priority: i32,
    pub target: ToolHookTarget,
    pub handler: Arc<H>,
}

/// Registration declaration for one synchronous tool input transform or admission handler.
#[derive(Clone)]
pub struct ToolUseRegistration<H: ?Sized> {
    pub priority: i32,
    pub target: ToolHookTarget,
    pub handler: Arc<H>,
}

#[derive(Clone)]
pub struct ContinueAfterStopRegistration<H: ?Sized> {
    pub priority: i32,
    pub options: ContinueAfterStopOptions,
    pub handler: Arc<H>,
}

#[derive(Clone)]
pub struct UserMessageEnvelopeRegistration<H: ?Sized> {
    pub priority: i32,
    pub handler: Arc<H>,
}

#[derive(Clone)]
pub struct ProviderRequestErrorRegistration<H: ?Sized> {
    pub priority: i32,
    pub options: ProviderRequestErrorOptions,
    pub handler: Arc<H>,
}

// ─── Extension error ───────────────────────────────────────────────────

/// Error produced by an extension operation.
#[derive(Debug, thiserror::Error)]
pub enum ExtensionError {
    #[error(transparent)]
    Config(#[from] crate::extension::ExtensionConfigError),
    #[error(transparent)]
    Path(#[from] crate::extension::ExtensionPathError),
    #[error(transparent)]
    Host(#[from] crate::host::HostError),
    #[error(transparent)]
    EventSend(#[from] EventSendError),
    #[error("invalid extension input `{code}`: {message}")]
    InvalidInput {
        code: String,
        message: String,
        hint: Option<String>,
    },
    #[error("Extension not found: {0}")]
    NotFound(String),
    #[error("Hook timed out after {0}ms")]
    Timeout(u64),
    #[error("operation cancelled")]
    Cancelled,
    #[error("extension {extension_id} is draining")]
    Draining { extension_id: String },
    #[error("blocked by hook: {reason}")]
    Blocked { reason: String },
    #[error("extension {extension_id} registered {hook} without declaring {capability:?}")]
    MissingCapability {
        extension_id: String,
        hook: &'static str,
        capability: crate::extension::ExtensionCapability,
    },
    #[error(
        "extension {extension_id} registered lifecycle {event:?} with blocking mode, but this \
         event is observe-only"
    )]
    InvalidLifecycleMode {
        extension_id: String,
        event: crate::extension::LifecycleEvent,
    },
    #[error(
        "extension {extension_id} tool `{tool_name}` conflicts with extension \
         {conflicting_extension_id}"
    )]
    ToolConflict {
        extension_id: String,
        tool_name: String,
        conflicting_extension_id: String,
    },
    #[error("extension {extension_id} has an invalid registration: {reason}")]
    InvalidRegistration {
        extension_id: String,
        reason: String,
    },
    #[error("extension error: {0}")]
    Internal(String),
}

impl ExtensionError {
    /// Construct an [`InvalidInput`](Self::InvalidInput) error; the wire code is fixed to
    /// `invalid_input`.
    pub fn invalid_input(message: impl Into<String>, hint: impl Into<Option<String>>) -> Self {
        Self::InvalidInput {
            code: WireErrorCode::InvalidInput.as_str().into(),
            message: message.into(),
            hint: hint.into(),
        }
    }
}

impl From<ExtensionError> for RuntimePortError {
    fn from(error: ExtensionError) -> Self {
        match error {
            ExtensionError::Blocked { reason } => Self::Blocked { reason },
            ExtensionError::Timeout(ms) => Self::Timeout(ms),
            ExtensionError::Cancelled => Self::Cancelled,
            other => Self::Internal(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_extension_errors_to_runtime_port_errors() {
        assert_eq!(
            RuntimePortError::from(ExtensionError::Blocked {
                reason: "denied".into(),
            }),
            RuntimePortError::Blocked {
                reason: "denied".into(),
            }
        );
        assert_eq!(
            RuntimePortError::from(ExtensionError::Timeout(250)),
            RuntimePortError::Timeout(250)
        );
        assert_eq!(
            RuntimePortError::from(ExtensionError::Cancelled),
            RuntimePortError::Cancelled
        );
        assert_eq!(
            RuntimePortError::from(ExtensionError::NotFound("missing".into())),
            RuntimePortError::Internal("Extension not found: missing".into())
        );
    }
}
