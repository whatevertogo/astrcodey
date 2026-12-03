//! Memory extension configuration from `extensions.astrcode.memory`.

use astrcode_extension_sdk::extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) const EXTENSION_ID: &str = "astrcode.memory";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct MemoryConfig {
    /// Maximum index records to retain per scope (user + project each trimmed separately).
    pub max_contexts: usize,
    /// Whether SessionStart auto-extraction runs.
    pub auto_extract: bool,
    /// Whether `memory_save` triggers a background sync of changed session rollouts.
    pub auto_extract_after_save: bool,
    /// Max changed sessions to process per pipeline run.
    pub max_changed_sessions: usize,
    /// Skip sessions whose extracted conversation is shorter than this (characters).
    pub min_conversation_chars: usize,
    /// Delete `contexts/` files older than this many days.
    pub max_context_age_days: u64,
    /// Rank project memories at turn end; inject on the next turn's first LLM request.
    pub inject_project_memories_per_turn: bool,
    /// Max project memories to inject per turn.
    pub max_injected_project_memories: usize,
    /// Minimum relevance score (0–1) for injection.
    pub min_project_memory_score: f64,
    /// Max total characters for injected memory block.
    pub max_injected_memory_chars: usize,
    /// Skip turn-end recall when the exchange text is shorter than this (characters).
    pub min_recall_query_chars: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            max_contexts: 10,
            auto_extract: true,
            auto_extract_after_save: true,
            max_changed_sessions: 5,
            min_conversation_chars: 200,
            max_context_age_days: 90,
            inject_project_memories_per_turn: true,
            max_injected_project_memories: 5,
            min_project_memory_score: 0.35,
            max_injected_memory_chars: 1500,
            min_recall_query_chars: 12,
        }
    }
}

impl MemoryConfig {
    pub(crate) fn from_extension_config(config: &ExtensionConfig) -> Result<Self, ExtensionError> {
        let parsed: Self = config.deserialize_or_default()?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub(crate) fn validate(&self) -> Result<(), ExtensionError> {
        if self.max_contexts == 0 {
            return Err(invalid_memory_config("maxContexts must be at least 1"));
        }
        if self.max_changed_sessions == 0 {
            return Err(invalid_memory_config(
                "maxChangedSessions must be at least 1",
            ));
        }
        if self.max_context_age_days == 0 {
            return Err(invalid_memory_config(
                "maxContextAgeDays must be at least 1",
            ));
        }
        if self.max_injected_project_memories == 0 {
            return Err(invalid_memory_config(
                "maxInjectedProjectMemories must be at least 1",
            ));
        }
        if !self.min_project_memory_score.is_finite()
            || !(0.0..=1.0).contains(&self.min_project_memory_score)
        {
            return Err(invalid_memory_config(
                "minProjectMemoryScore must be a finite number between 0.0 and 1.0",
            ));
        }
        if self.max_injected_memory_chars == 0 {
            return Err(invalid_memory_config(
                "maxInjectedMemoryChars must be at least 1",
            ));
        }
        Ok(())
    }
}

fn invalid_memory_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message,
        Some(format!(
            "check [extensions.\"{EXTENSION_ID}\"] in config.toml"
        )),
    )
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryConfigView {
    enabled: bool,
    #[serde(flatten)]
    settings: MemoryConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateMemoryConfigPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    max_contexts: Option<usize>,
    #[serde(default)]
    auto_extract: Option<bool>,
    #[serde(default)]
    auto_extract_after_save: Option<bool>,
    #[serde(default)]
    max_changed_sessions: Option<usize>,
    #[serde(default)]
    min_conversation_chars: Option<usize>,
    #[serde(default)]
    max_context_age_days: Option<u64>,
    #[serde(default)]
    inject_project_memories_per_turn: Option<bool>,
    #[serde(default)]
    max_injected_project_memories: Option<usize>,
    #[serde(default)]
    min_project_memory_score: Option<f64>,
    #[serde(default)]
    max_injected_memory_chars: Option<usize>,
    #[serde(default)]
    min_recall_query_chars: Option<usize>,
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let settings = MemoryConfig::deserialize(raw).unwrap_or_default();
    let view = MemoryConfigView { enabled, settings };
    serde_json::to_value(view).unwrap_or_else(|_| Value::Object(Map::new()))
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateMemoryConfigPatch::deserialize(patch)
        .map_err(|error| invalid_memory_config(error.to_string()))?;

    let mut candidate = if current.is_null() {
        MemoryConfig::default()
    } else {
        MemoryConfig::deserialize(&*current).unwrap_or_default()
    };

    if let Some(value) = request.max_contexts {
        candidate.max_contexts = value;
    }
    if let Some(value) = request.auto_extract {
        candidate.auto_extract = value;
    }
    if let Some(value) = request.auto_extract_after_save {
        candidate.auto_extract_after_save = value;
    }
    if let Some(value) = request.max_changed_sessions {
        candidate.max_changed_sessions = value;
    }
    if let Some(value) = request.min_conversation_chars {
        candidate.min_conversation_chars = value;
    }
    if let Some(value) = request.max_context_age_days {
        candidate.max_context_age_days = value;
    }
    if let Some(value) = request.inject_project_memories_per_turn {
        candidate.inject_project_memories_per_turn = value;
    }
    if let Some(value) = request.max_injected_project_memories {
        candidate.max_injected_project_memories = value;
    }
    if let Some(value) = request.min_project_memory_score {
        candidate.min_project_memory_score = value;
    }
    if let Some(value) = request.max_injected_memory_chars {
        candidate.max_injected_memory_chars = value;
    }
    if let Some(value) = request.min_recall_query_chars {
        candidate.min_recall_query_chars = value;
    }

    candidate.validate()?;

    let mut root = match std::mem::take(current) {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    if let Some(value) = request.max_contexts {
        root.insert("maxContexts".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.auto_extract {
        root.insert("autoExtract".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.auto_extract_after_save {
        root.insert("autoExtractAfterSave".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.max_changed_sessions {
        root.insert("maxChangedSessions".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.min_conversation_chars {
        root.insert("minConversationChars".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.max_context_age_days {
        root.insert("maxContextAgeDays".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.inject_project_memories_per_turn {
        root.insert(
            "injectProjectMemoriesPerTurn".to_owned(),
            serde_json::json!(value),
        );
    }
    if let Some(value) = request.max_injected_project_memories {
        root.insert(
            "maxInjectedProjectMemories".to_owned(),
            serde_json::json!(value),
        );
    }
    if let Some(value) = request.min_project_memory_score {
        root.insert("minProjectMemoryScore".to_owned(), serde_json::json!(value));
    }
    if let Some(value) = request.max_injected_memory_chars {
        root.insert(
            "maxInjectedMemoryChars".to_owned(),
            serde_json::json!(value),
        );
    }
    if let Some(value) = request.min_recall_query_chars {
        root.insert("minRecallQueryChars".to_owned(), serde_json::json!(value));
    }

    *current = Value::Object(root);

    let final_enabled = request.enabled.unwrap_or(currently_enabled);
    let warning = (!final_enabled).then(|| {
        "astrcode.memory extension is currently disabled; enable it here or in Plugins to activate \
         persistent memory"
            .to_owned()
    });
    Ok(ExtensionConfigUpdate {
        enabled: request.enabled,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::{ExtensionError, internal::extension_config};
    use serde_json::{Value, json};

    use super::{EXTENSION_ID, MemoryConfig, apply_config_update, config_view};

    #[test]
    fn memory_config_rejects_unknown_fields_and_invalid_ranges() {
        let config = extension_config(EXTENSION_ID, json!({ "unknownOption": true }));
        assert!(MemoryConfig::from_extension_config(&config).is_err());

        for invalid in [
            json!({ "maxContexts": 0 }),
            json!({ "maxChangedSessions": 0 }),
            json!({ "maxContextAgeDays": 0 }),
            json!({ "maxInjectedProjectMemories": 0 }),
            json!({ "minProjectMemoryScore": -0.1 }),
            json!({ "minProjectMemoryScore": 1.1 }),
            json!({ "maxInjectedMemoryChars": 0 }),
        ] {
            let cfg = extension_config(EXTENSION_ID, invalid.clone());
            let err = MemoryConfig::from_extension_config(&cfg).unwrap_err();
            assert!(
                matches!(err, ExtensionError::InvalidInput { .. }),
                "expected InvalidInput for {invalid}, got {err:?}"
            );
        }

        // Zero minimum-length thresholds remain valid (disable length filtering).
        let zero_mins = extension_config(
            EXTENSION_ID,
            json!({ "minConversationChars": 0, "minRecallQueryChars": 0 }),
        );
        let parsed = MemoryConfig::from_extension_config(&zero_mins).unwrap();
        assert_eq!(parsed.min_conversation_chars, 0);
        assert_eq!(parsed.min_recall_query_chars, 0);
    }

    #[test]
    fn config_view_and_update_merge_partially_and_toggle_enabled() {
        let mut raw = Value::Null;
        let defaults = config_view(&raw, false);
        assert_eq!(defaults["enabled"], false);
        assert_eq!(defaults["maxContexts"], 10);
        assert_eq!(defaults["minProjectMemoryScore"], 0.35);

        let update = apply_config_update(
            &mut raw,
            &json!({
                "maxContexts": 25,
                "minProjectMemoryScore": 0.5,
                "autoExtract": false
            }),
            false,
        )
        .unwrap();
        assert_eq!(update.enabled, None);
        assert!(
            update
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("disabled"))
        );
        assert_eq!(raw["maxContexts"], 25);
        assert_eq!(raw["minProjectMemoryScore"], 0.5);
        assert_eq!(raw["autoExtract"], false);

        // Subsequent partial patch preserves earlier keys and clears disabled warning when enabled.
        let enabled_update = apply_config_update(
            &mut raw,
            &json!({ "enabled": true, "maxInjectedMemoryChars": 2400 }),
            false,
        )
        .unwrap();
        assert_eq!(enabled_update.enabled, Some(true));
        assert!(enabled_update.warning.is_none());
        assert_eq!(raw["maxContexts"], 25);
        assert_eq!(raw["maxInjectedMemoryChars"], 2400);

        let view = config_view(&raw, true);
        assert_eq!(view["enabled"], true);
        assert_eq!(view["maxContexts"], 25);
        assert_eq!(view["autoExtract"], false);
        assert_eq!(view["maxInjectedMemoryChars"], 2400);
        assert_eq!(view["maxContextAgeDays"], 90);

        // Invalid patch fails cleanly without mutating the caller's saved value.
        let snapshot = raw.clone();
        let err = apply_config_update(&mut raw, &json!({ "minProjectMemoryScore": 1.5 }), true)
            .unwrap_err();
        assert!(matches!(err, ExtensionError::InvalidInput { .. }));
        assert_eq!(raw, snapshot);
    }
}
