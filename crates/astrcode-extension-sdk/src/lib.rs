//! Public authoring surface for AstrCode extensions.
//!
//! Bundled and external Rust extensions depend on this crate instead of the
//! host's internal crates. The runtime remains responsible for adapting these
//! contracts to session, storage, and provider implementations.

pub mod extension;

// Shared primitives moved to astrcode-core (both the host runtime and
// bundled extensions consume them); re-exported here to keep the SDK path stable.
pub use astrcode_core::{discovery, frontmatter, hostpaths, runtime_ports, shell, time, transport};

pub mod config {
    use std::collections::HashSet;

    pub use astrcode_core::config::ModelSelection;
    use serde_json::{Map, Value};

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

    /// Trim an optional string and drop blank values.
    pub fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    /// Mutate a nested JSON object section in place while preserving all sibling sections.
    ///
    /// Missing or non-object sections start from an empty JSON object.
    pub fn mutate_object_section<R>(
        root: &mut Map<String, Value>,
        key: &str,
        mutate: impl FnOnce(&mut Map<String, Value>) -> R,
    ) -> R {
        let mut section = match root.remove(key) {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let result = mutate(&mut section);
        root.insert(key.to_owned(), Value::Object(section));
        result
    }

    /// Apply a secret-field patch to a raw config object:
    /// - `clear == true` removes any stored inline secret
    /// - non-blank `value` trims and stores the new secret
    /// - absent or blank `value` (when `!clear`) leaves any existing secret untouched
    pub fn apply_secret_field(
        map: &mut Map<String, Value>,
        key: &str,
        value: Option<&str>,
        clear: bool,
    ) {
        if clear {
            map.remove(key);
            return;
        }
        if let Some(trimmed) = non_empty_trimmed(value) {
            map.insert(key.to_owned(), Value::String(trimmed));
        }
    }

    /// Apply an optional string field patch: `None` leaves the key untouched, a blank string
    /// removes the key, and a non-blank string stores the trimmed value.
    pub fn apply_optional_string_field(
        map: &mut Map<String, Value>,
        key: &str,
        value: Option<&str>,
    ) {
        let Some(raw) = value else {
            return;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            map.remove(key);
        } else {
            map.insert(key.to_owned(), Value::String(trimmed.to_owned()));
        }
    }

    /// Apply a string-list patch: trims entries, drops blanks, deduplicates in order, and removes
    /// the key if the resulting list is empty.
    pub fn apply_string_list_field(
        map: &mut Map<String, Value>,
        key: &str,
        value: Option<Vec<String>>,
    ) {
        let Some(items) = value else {
            return;
        };
        let mut seen = HashSet::new();
        let cleaned: Vec<String> = items
            .into_iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty() && seen.insert(item.clone()))
            .collect();
        if cleaned.is_empty() {
            map.remove(key);
        } else {
            map.insert(key.to_owned(), serde_json::json!(cleaned));
        }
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

        use serde_json::{Map, json};

        use super::{
            apply_optional_string_field, apply_secret_field, apply_string_list_field,
            mutate_object_section, non_empty_trimmed, resolve_secret_value,
        };

        #[test]
        fn json_patch_helpers_handle_sections_secrets_strings_and_deduped_lists() {
            let mut root = Map::new();
            root.insert("sibling".into(), json!({ "keep": true }));

            mutate_object_section(&mut root, "section", |sec| {
                apply_secret_field(sec, "apiKey", Some("  sk-1  "), false);
                apply_optional_string_field(sec, "envVar", Some("  MY_ENV  "));
                apply_string_list_field(
                    sec,
                    "items",
                    Some(vec![" a ".into(), "a".into(), "".into(), "b".into()]),
                );
            });
            assert_eq!(root["sibling"]["keep"], true);
            assert_eq!(root["section"]["apiKey"], "sk-1");
            assert_eq!(root["section"]["envVar"], "MY_ENV");
            assert_eq!(root["section"]["items"], json!(["a", "b"]));

            mutate_object_section(&mut root, "section", |sec| {
                // Blank secret without clear preserves existing value.
                apply_secret_field(sec, "apiKey", Some("   "), false);
                apply_optional_string_field(sec, "envVar", Some("   "));
                apply_string_list_field(sec, "items", Some(vec!["  ".into()]));
            });
            assert_eq!(root["section"]["apiKey"], "sk-1");
            assert!(root["section"].get("envVar").is_none());
            assert!(root["section"].get("items").is_none());

            mutate_object_section(&mut root, "section", |sec| {
                apply_secret_field(sec, "apiKey", None, true);
            });
            assert!(root["section"].get("apiKey").is_none());
            assert_eq!(non_empty_trimmed(Some("  ok  ")), Some("ok".into()));
            assert_eq!(non_empty_trimmed(Some("   ")), None);
        }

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
        ConfiguredModelInfo, LlmContent, LlmEvent, LlmMessage, LlmProvider, LlmRequest, LlmRole,
        LlmTokenUsage, ModelLimits, collect_stream_text,
    };
}

pub mod event {
    pub use astrcode_core::event::{
        Event, EventDeliveryReceipt, EventPayload, EventSendError, EventSender, StepEndReason,
        TurnCompletionReason, TurnEndReason,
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

pub mod message_attachment {
    pub use astrcode_core::message_attachment::MessageAttachment;
}

pub mod builder;
pub mod host;
pub mod manifest;
pub mod model_stream;
pub mod session;
pub mod wire;

pub use wire::WireErrorCode;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
