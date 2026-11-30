//! Public authoring surface for AstrCode extensions.
//!
//! Bundled and external Rust extensions depend on this crate instead of the
//! host's internal crates. The runtime remains responsible for adapting these
//! contracts to session, storage, and provider implementations.

pub mod extension;

// Shared primitives moved to astrcode-core (both the host runtime and
// bundled extensions consume them); re-exported here to keep the SDK path stable.
pub use astrcode_core::{discovery, frontmatter, hostpaths, shell, time};

pub mod config {
    pub use astrcode_core::config::ModelSelection;

    /// Resolve a secret string from an inline config value or an environment variable reference.
    ///
    /// - Non-empty `inline` values take precedence; an `"env:<VAR>"` prefix reads `<VAR>` from the
    ///   process environment instead of treating the string as a literal secret.
    /// - When `inline` is absent, blank, or points to an unset/blank environment variable,
    ///   `env_var` is consulted (tolerating an optional `"env:"` prefix).
    pub fn resolve_secret_value(inline: Option<&str>, env_var: Option<&str>) -> Option<String> {
        inline
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(|value| {
                if let Some(env_name) = value.strip_prefix("env:") {
                    read_secret_env(env_name)
                } else {
                    Some(value.to_owned())
                }
            })
            .or_else(|| env_var.and_then(read_secret_env))
    }

    fn read_secret_env(raw_name: &str) -> Option<String> {
        let trimmed = raw_name.trim();
        let name = trimmed
            .strip_prefix("env:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if name.is_empty() {
            return None;
        }
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    #[cfg(test)]
    mod tests {
        use std::sync::{Mutex, OnceLock};

        use super::resolve_secret_value;

        fn secret_env_lock() -> &'static Mutex<()> {
            static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
            LOCK.get_or_init(|| Mutex::new(()))
        }

        #[test]
        fn resolve_secret_value_supports_inline_and_env_sources() {
            let _guard = secret_env_lock().lock().unwrap();
            let inline_var = "ASTRCODE_SDK_TEST_INLINE_SECRET";
            let fallback_var = "ASTRCODE_SDK_TEST_FALLBACK_SECRET";
            let blank_var = "ASTRCODE_SDK_TEST_BLANK_SECRET";

            // SAFETY: tests touching these unique env vars serialize on `secret_env_lock`.
            unsafe {
                std::env::set_var(inline_var, "  from-inline-env  ");
                std::env::set_var(fallback_var, "  from-fallback-env  ");
                std::env::set_var(blank_var, "   ");
            }

            assert_eq!(
                resolve_secret_value(Some("  literal-secret  "), Some(fallback_var)),
                Some("literal-secret".into())
            );
            assert_eq!(
                resolve_secret_value(Some(&format!("env:{inline_var}")), Some(fallback_var)),
                Some("from-inline-env".into())
            );
            assert_eq!(
                resolve_secret_value(Some("   "), Some(fallback_var)),
                Some("from-fallback-env".into())
            );
            assert_eq!(
                resolve_secret_value(None, Some(&format!("env:{fallback_var}"))),
                Some("from-fallback-env".into())
            );
            assert_eq!(
                resolve_secret_value(Some(&format!("env:{blank_var}")), Some(fallback_var)),
                Some("from-fallback-env".into())
            );
            assert_eq!(resolve_secret_value(None, Some(blank_var)), None);
            assert_eq!(resolve_secret_value(Some("env:   "), None), None);

            // SAFETY: tests touching these unique env vars serialize on `secret_env_lock`.
            unsafe {
                std::env::remove_var(inline_var);
                std::env::remove_var(fallback_var);
                std::env::remove_var(blank_var);
            }
        }
    }
}

pub mod llm {
    pub use astrcode_core::llm::{
        LlmContent, LlmEvent, LlmMessage, LlmProvider, LlmRequest, LlmRole, LlmTokenUsage,
        ModelLimits, collect_stream_text,
    };
}

pub mod event {
    pub use astrcode_core::event::{
        Event, EventDeliveryReceipt, EventPayload, EventSendError, EventSender,
    };
}

pub mod tool {
    pub use astrcode_core::tool::{
        ExecutionMode, ToolDefinition, ToolExecutionPolicy, ToolExecutionResult, ToolOrigin,
        ToolPresentation, ToolPromptMetadata, ToolPromptTag, ToolResult,
        access::{FileOperation, HostResource, ResourceAccess, ToolPlan},
        read_image::ReadToolInlinePayload,
        tool_metadata,
    };

    pub use crate::extension::{ToolContext, ToolPlanContext};
}

pub mod types {
    pub use astrcode_core::types::{SessionId, ToolCallId, project_key_from_path, utf8_prefix};
}

/// Tool Gate permission types (extensions only read `PreToolUseContext::approval_mode`).
pub mod permission {
    pub use astrcode_core::permission::{ApprovalDecision, ApprovalMode};
}

pub mod builder;
pub mod host;
pub mod manifest;
pub mod model_stream;
pub mod runtime_ports;
pub mod s5r;
pub mod session;
pub mod transport;
pub mod wire;

pub use wire::WireErrorCode;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
