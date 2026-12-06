//! Memory extension configuration from `extensions.astrcode.memory`.

use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_optional_values, apply_secret_pair, apply_value_field,
        mutate_object_section, non_empty_trimmed, redact_secret_preview, resolve_secret_value,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) const EXTENSION_ID: &str = "astrcode.memory";
pub(crate) const CHANNELS_EXTENSION_ID: &str = "astrcode-channels";

pub(crate) const DEFAULT_LOCAL_POTION_DOWNLOAD_BASE_URL: &str =
    "https://huggingface.co/minishlab/potion-multilingual-128M/resolve/main";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct ModelOverrideConfig {
    /// Optional provider profile name (empty = reuse current session/default model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// Optional model identifier (empty = reuse current session/default model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Fall back to current session model if the override is unavailable.
    pub fallback_to_session_model: bool,
}

impl Default for ModelOverrideConfig {
    fn default() -> Self {
        Self {
            profile_name: None,
            model_id: None,
            fallback_to_session_model: true,
        }
    }
}

impl ModelOverrideConfig {
    pub(crate) fn normalized(mut self) -> Self {
        self.profile_name = non_empty_trimmed(self.profile_name.as_deref());
        self.model_id = non_empty_trimmed(self.model_id.as_deref());
        self
    }

    pub(crate) fn is_configured(&self) -> bool {
        non_empty_trimmed(self.profile_name.as_deref()).is_some()
            || non_empty_trimmed(self.model_id.as_deref()).is_some()
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EmbeddingMode {
    /// Automatically pick: API (if configured) -> Local potion (if cached) -> None.
    #[default]
    Auto,
    /// Use OpenAI-compatible / Ollama `/v1/embeddings` API.
    Api,
    /// Use pure-Rust local quantized `potion-multilingual-128M` static vectors.
    Local,
    /// Lexical BM25 + u32 CJK2 + graph only (zero embedding overhead).
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct EmbeddingConfig {
    pub mode: EmbeddingMode,
    /// OpenAI-compatible / Ollama API base URL (e.g. `https://api.siliconflow.cn/v1` or `http://127.0.0.1:11434/v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// Optional literal API key (redacted in config_view; prefer `apiKeyEnv`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Optional environment variable name holding the embedding API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Embedding model identifier (e.g. `BAAI/bge-m3`, `nomic-embed-text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_model: Option<String>,
    /// Maximum characters per chunk when chunking long texts for API embeddings.
    pub api_chunk_chars: usize,
    /// Optional custom directory for local `potion-multilingual-128M` cache files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_model_dir: Option<String>,
    /// Download mirror base URL when downloading `potion-multilingual-128M` via Workbench UI.
    pub local_download_base_url: String,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            mode: EmbeddingMode::Auto,
            api_base_url: None,
            api_key: None,
            api_key_env: None,
            api_model: None,
            api_chunk_chars: 1200,
            local_model_dir: None,
            local_download_base_url: DEFAULT_LOCAL_POTION_DOWNLOAD_BASE_URL.to_owned(),
        }
    }
}

impl EmbeddingConfig {
    pub(crate) fn resolved_api_key(&self) -> Option<String> {
        resolve_secret_value(self.api_key.as_deref(), self.api_key_env.as_deref())
    }

    pub(crate) fn is_api_configured(&self) -> bool {
        self.api_base_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .api_model
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub(crate) fn validate(&self) -> Result<(), ExtensionError> {
        if self.api_chunk_chars < 64 {
            return Err(invalid_memory_config(
                "embedding.apiChunkChars must be at least 64",
            ));
        }
        if let Some(base) = self
            .api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let parsed = url::Url::parse(base).map_err(|error| {
                invalid_memory_config(format!("embedding.apiBaseUrl is invalid: {error}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(invalid_memory_config(
                    "embedding.apiBaseUrl must use http or https",
                ));
            }
        }
        let dl = self.local_download_base_url.trim();
        if !dl.is_empty() {
            let parsed = url::Url::parse(dl).map_err(|error| {
                invalid_memory_config(format!(
                    "embedding.localDownloadBaseUrl is invalid: {error}"
                ))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(invalid_memory_config(
                    "embedding.localDownloadBaseUrl must use http or https",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServiceNamespaceRule {
    /// Calling extension ID (exact match, e.g. `astrcode.memory.group` or `astrcode-channels`).
    pub extension_id: String,
    /// Namespace prefix/pattern: exact match (`owner`), wildcard suffix (`group:*`), or `*`.
    pub namespace_pattern: String,
    #[serde(default)]
    pub allow_read: bool,
    #[serde(default)]
    pub allow_write: bool,
}

impl ServiceNamespaceRule {
    pub(crate) fn matches(&self, caller_extension: &str, namespace: &str) -> bool {
        if self.extension_id != caller_extension {
            return false;
        }
        if self.namespace_pattern == "*" {
            return true;
        }
        if let Some(prefix) = self.namespace_pattern.strip_suffix('*') {
            return namespace.starts_with(prefix);
        }
        self.namespace_pattern == namespace
    }
}

pub(crate) fn default_service_access_policy() -> Vec<ServiceNamespaceRule> {
    vec![
        ServiceNamespaceRule {
            extension_id: CHANNELS_EXTENSION_ID.to_owned(),
            namespace_pattern: "owner".to_owned(),
            allow_read: false,
            allow_write: true,
        },
        ServiceNamespaceRule {
            extension_id: CHANNELS_EXTENSION_ID.to_owned(),
            namespace_pattern: "group:*".to_owned(),
            allow_read: true,
            allow_write: true,
        },
        ServiceNamespaceRule {
            extension_id: CHANNELS_EXTENSION_ID.to_owned(),
            namespace_pattern: "person:*".to_owned(),
            allow_read: true,
            allow_write: true,
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct MemoryConfig {
    /// Legacy cap retained for backwards compatibility (maps to archived retention hint).
    pub max_contexts: usize,
    /// Whether SessionStart / incremental auto-extraction runs.
    pub auto_extract: bool,
    /// Whether `memory_save` triggers a background sync of changed sessions.
    pub auto_extract_after_save: bool,
    /// Max changed sessions to process per pipeline sweep.
    pub max_changed_sessions: usize,
    /// Skip sessions whose incremental conversation is shorter than this (characters).
    pub min_conversation_chars: usize,
    /// Archive episodic contexts older than this many days when inactive.
    pub max_context_age_days: u64,
    /// Enable per-turn automatic memory recall and injection.
    pub inject_project_memories_per_turn: bool,
    /// Legacy alias / upper bound for per-turn project memories.
    pub max_injected_project_memories: usize,
    /// Minimum relevance score (0–1) for automatic recall admission.
    pub min_project_memory_score: f64,
    /// Legacy max total characters for injected memory block.
    pub max_injected_memory_chars: usize,
    /// Skip auto recall when the user query text is shorter than this (characters).
    pub min_recall_query_chars: usize,

    // ─── Personal Agent & Reusable Infrastructure Settings ──────────
    /// Optional lightweight helper model for background extraction/consolidation.
    pub consolidation_model: ModelOverrideConfig,
    /// Optional helper model for periodic deep profile rebuilds (defaults to consolidation_model).
    pub profile_model: ModelOverrideConfig,
    /// Pluggable embedding backend settings (API / Local potion / Auto / None).
    pub embedding: EmbeddingConfig,
    /// Character budget for the frozen resident System Prompt block (Soul + Safety + Profile +
    /// Memo + Catalog).
    pub profile_budget_chars: usize,
    /// Max items injected per turn by the 6-gate auto-recall engine (strict restraint).
    pub auto_recall_max_items: usize,
    /// Max total characters injected per turn by auto-recall.
    pub auto_recall_max_chars: usize,
    /// Number of unconsolidated turns in an active session before triggering incremental
    /// extraction.
    pub consolidation_turn_threshold: usize,
    /// Idle seconds before background incremental consolidation sweeps active sessions.
    pub consolidation_idle_secs: u64,
    /// Include sessions created by channel extensions (QQ / Telegram) in incremental
    /// consolidation.
    pub include_channel_sessions: bool,
    /// Optionally export a read-only `MEMORY.md` view alongside SQLite commits.
    pub export_markdown_view: bool,
    /// Explicit cross-plugin namespace access rules for `memory.*@1` Plugin Services.
    pub service_access_policy: Vec<ServiceNamespaceRule>,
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
            consolidation_model: ModelOverrideConfig::default(),
            profile_model: ModelOverrideConfig::default(),
            embedding: EmbeddingConfig::default(),
            profile_budget_chars: 2000,
            auto_recall_max_items: 3,
            auto_recall_max_chars: 500,
            consolidation_turn_threshold: 6,
            consolidation_idle_secs: 60,
            include_channel_sessions: true,
            export_markdown_view: false,
            service_access_policy: default_service_access_policy(),
        }
    }
}

impl MemoryConfig {
    pub(crate) fn from_extension_config(config: &ExtensionConfig) -> Result<Self, ExtensionError> {
        let mut parsed: Self = config.deserialize_or_default()?;
        parsed.consolidation_model = parsed.consolidation_model.normalized();
        parsed.profile_model = parsed.profile_model.normalized();
        parsed.validate()?;
        Ok(parsed)
    }

    pub(crate) fn effective_profile_model(&self) -> &ModelOverrideConfig {
        if self.profile_model.is_configured() {
            &self.profile_model
        } else {
            &self.consolidation_model
        }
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
        if self.profile_budget_chars < 200 {
            return Err(invalid_memory_config(
                "profileBudgetChars must be at least 200",
            ));
        }
        if self.auto_recall_max_items == 0 {
            return Err(invalid_memory_config(
                "autoRecallMaxItems must be at least 1",
            ));
        }
        if self.auto_recall_max_chars < 80 {
            return Err(invalid_memory_config(
                "autoRecallMaxChars must be at least 80",
            ));
        }
        if self.consolidation_turn_threshold == 0 {
            return Err(invalid_memory_config(
                "consolidationTurnThreshold must be at least 1",
            ));
        }
        self.embedding.validate()?;
        for rule in &self.service_access_policy {
            if rule.extension_id.trim().is_empty() || rule.namespace_pattern.trim().is_empty() {
                return Err(invalid_memory_config(
                    "serviceAccessPolicy entries require non-empty extensionId and \
                     namespacePattern",
                ));
            }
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

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateModelOverridePatch {
    #[serde(default)]
    profile_name: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    fallback_to_session_model: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateEmbeddingPatch {
    #[serde(default)]
    mode: Option<EmbeddingMode>,
    #[serde(default)]
    api_base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: Option<bool>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    api_model: Option<String>,
    #[serde(default)]
    api_chunk_chars: Option<usize>,
    #[serde(default)]
    local_model_dir: Option<String>,
    #[serde(default)]
    local_download_base_url: Option<String>,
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
    #[serde(default)]
    consolidation_model: Option<UpdateModelOverridePatch>,
    #[serde(default)]
    profile_model: Option<UpdateModelOverridePatch>,
    #[serde(default)]
    embedding: Option<UpdateEmbeddingPatch>,
    #[serde(default)]
    profile_budget_chars: Option<usize>,
    #[serde(default)]
    auto_recall_max_items: Option<usize>,
    #[serde(default)]
    auto_recall_max_chars: Option<usize>,
    #[serde(default)]
    consolidation_turn_threshold: Option<usize>,
    #[serde(default)]
    consolidation_idle_secs: Option<u64>,
    #[serde(default)]
    include_channel_sessions: Option<bool>,
    #[serde(default)]
    export_markdown_view: Option<bool>,
    #[serde(default)]
    service_access_policy: Option<Vec<ServiceNamespaceRule>>,
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let settings = MemoryConfig::deserialize(raw).unwrap_or_default();
    let mut map = match serde_json::to_value(&settings) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    map.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(Value::Object(embedding)) = map.get_mut("embedding") {
        let preview = embedding
            .remove("apiKey")
            .and_then(|value| non_empty_trimmed(value.as_str()))
            .map(|secret| redact_secret_preview(&secret));
        embedding.insert(
            "apiKeyConfigured".to_owned(),
            Value::Bool(settings.embedding.resolved_api_key().is_some()),
        );
        if let Some(preview) = preview {
            embedding.insert("apiKeyPreview".to_owned(), Value::String(preview));
        }
    }
    Value::Object(map)
}

fn apply_model_override_patch(
    section: &mut Map<String, Value>,
    patch: UpdateModelOverridePatch,
) -> Result<(), ExtensionError> {
    apply_optional_string_field(section, "profileName", patch.profile_name.as_deref());
    apply_optional_string_field(section, "modelId", patch.model_id.as_deref());
    apply_value_field(
        section,
        "fallbackToSessionModel",
        patch.fallback_to_session_model,
    )
    .map_err(|error| invalid_memory_config(error.to_string()))
}

fn apply_embedding_patch(
    section: &mut Map<String, Value>,
    patch: UpdateEmbeddingPatch,
) -> Result<(), ExtensionError> {
    apply_value_field(section, "mode", patch.mode)
        .map_err(|error| invalid_memory_config(error.to_string()))?;
    apply_optional_string_field(section, "apiBaseUrl", patch.api_base_url.as_deref());
    apply_secret_pair(
        section,
        "apiKey",
        "apiKeyEnv",
        patch.api_key.as_deref(),
        patch.clear_api_key == Some(true),
        patch.api_key_env.as_deref(),
    );
    apply_optional_string_field(section, "apiModel", patch.api_model.as_deref());
    apply_value_field(section, "apiChunkChars", patch.api_chunk_chars)
        .map_err(|error| invalid_memory_config(error.to_string()))?;
    apply_optional_string_field(section, "localModelDir", patch.local_model_dir.as_deref());
    if let Some(trimmed) = non_empty_trimmed(patch.local_download_base_url.as_deref()) {
        section.insert("localDownloadBaseUrl".to_owned(), Value::String(trimmed));
    }
    Ok(())
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateMemoryConfigPatch::deserialize(patch)
        .map_err(|error| invalid_memory_config(error.to_string()))?;

    let mut root = current.as_object().cloned().unwrap_or_default();
    apply_optional_values(
        &mut root,
        [
            ("maxContexts", request.max_contexts.map(Into::into)),
            ("autoExtract", request.auto_extract.map(Into::into)),
            (
                "autoExtractAfterSave",
                request.auto_extract_after_save.map(Into::into),
            ),
            (
                "maxChangedSessions",
                request.max_changed_sessions.map(Into::into),
            ),
            (
                "minConversationChars",
                request.min_conversation_chars.map(Into::into),
            ),
            (
                "maxContextAgeDays",
                request.max_context_age_days.map(Into::into),
            ),
            (
                "injectProjectMemoriesPerTurn",
                request.inject_project_memories_per_turn.map(Into::into),
            ),
            (
                "maxInjectedProjectMemories",
                request.max_injected_project_memories.map(Into::into),
            ),
            (
                "maxInjectedMemoryChars",
                request.max_injected_memory_chars.map(Into::into),
            ),
            (
                "minRecallQueryChars",
                request.min_recall_query_chars.map(Into::into),
            ),
            (
                "profileBudgetChars",
                request.profile_budget_chars.map(Into::into),
            ),
            (
                "autoRecallMaxItems",
                request.auto_recall_max_items.map(Into::into),
            ),
            (
                "autoRecallMaxChars",
                request.auto_recall_max_chars.map(Into::into),
            ),
            (
                "consolidationTurnThreshold",
                request.consolidation_turn_threshold.map(Into::into),
            ),
            (
                "consolidationIdleSecs",
                request.consolidation_idle_secs.map(Into::into),
            ),
            (
                "includeChannelSessions",
                request.include_channel_sessions.map(Into::into),
            ),
            (
                "exportMarkdownView",
                request.export_markdown_view.map(Into::into),
            ),
        ],
    );
    apply_value_field(
        &mut root,
        "minProjectMemoryScore",
        request.min_project_memory_score,
    )
    .map_err(|error| invalid_memory_config(error.to_string()))?;
    apply_value_field(
        &mut root,
        "serviceAccessPolicy",
        request.service_access_policy,
    )
    .map_err(|error| invalid_memory_config(error.to_string()))?;

    if let Some(model_patch) = request.consolidation_model {
        mutate_object_section(&mut root, "consolidationModel", |section| {
            apply_model_override_patch(section, model_patch)
        })?;
    }
    if let Some(model_patch) = request.profile_model {
        mutate_object_section(&mut root, "profileModel", |section| {
            apply_model_override_patch(section, model_patch)
        })?;
    }
    if let Some(embed_patch) = request.embedding {
        mutate_object_section(&mut root, "embedding", |section| {
            apply_embedding_patch(section, embed_patch)
        })?;
    }

    let next_value = Value::Object(root);
    let mut candidate = MemoryConfig::deserialize(&next_value)
        .map_err(|error| invalid_memory_config(error.to_string()))?;
    candidate.consolidation_model = candidate.consolidation_model.normalized();
    candidate.profile_model = candidate.profile_model.normalized();
    candidate.validate()?;
    *current = next_value;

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
            json!({ "profileBudgetChars": 100 }),
            json!({ "autoRecallMaxItems": 0 }),
            json!({ "embedding": { "apiBaseUrl": "ftp://invalid.local" } }),
        ] {
            let cfg = extension_config(EXTENSION_ID, invalid.clone());
            let err = MemoryConfig::from_extension_config(&cfg).unwrap_err();
            assert!(
                matches!(err, ExtensionError::InvalidInput { .. }),
                "expected InvalidInput for {invalid}, got {err:?}"
            );
        }

        let zero_mins = extension_config(
            EXTENSION_ID,
            json!({ "minConversationChars": 0, "minRecallQueryChars": 0 }),
        );
        let parsed = MemoryConfig::from_extension_config(&zero_mins).unwrap();
        assert_eq!(parsed.min_conversation_chars, 0);
        assert_eq!(parsed.min_recall_query_chars, 0);
    }

    #[test]
    fn config_view_and_update_merge_partially_redact_keys_and_toggle_enabled() {
        let mut raw = Value::Null;
        let defaults = config_view(&raw, false);
        assert_eq!(defaults["enabled"], false);
        assert_eq!(defaults["maxContexts"], 10);
        assert_eq!(defaults["minProjectMemoryScore"], 0.35);
        assert_eq!(defaults["embedding"]["mode"], "auto");

        let update = apply_config_update(
            &mut raw,
            &json!({
                "maxContexts": 25,
                "minProjectMemoryScore": 0.5,
                "autoExtract": false,
                "consolidationModel": { "profileName": "fast", "modelId": "gemini-flash" },
                "embedding": {
                    "mode": "api",
                    "apiBaseUrl": "https://api.siliconflow.cn/v1",
                    "apiModel": "BAAI/bge-m3",
                    "apiKey": "sk-secret-123456789"
                }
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

        let view = config_view(&raw, true);
        assert_eq!(view["embedding"]["apiKeyConfigured"], true);
        assert_eq!(view["embedding"]["apiKeyPreview"], "sk-***789");
        assert!(view["embedding"].get("apiKey").is_none());
        assert_eq!(view["consolidationModel"]["profileName"], "fast");

        // Subsequent partial patch preserves existing API key when omitted.
        apply_config_update(
            &mut raw,
            &json!({ "enabled": true, "embedding": { "apiModel": "text-embedding-3-small" } }),
            false,
        )
        .unwrap();
        assert_eq!(raw["embedding"]["apiKey"], "sk-secret-123456789");
        assert_eq!(raw["embedding"]["apiModel"], "text-embedding-3-small");

        // Explicit clear removes the stored API key.
        apply_config_update(
            &mut raw,
            &json!({ "embedding": { "clearApiKey": true } }),
            true,
        )
        .unwrap();
        assert!(raw["embedding"].get("apiKey").is_none());
    }
}
