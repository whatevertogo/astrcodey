//! Memory v2 extension configuration (`extensions.astrcode.memory`).

use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_secret_pair, merge_serializable_patch,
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
    /// Lexical BM25 + IDF gating only (zero embedding overhead).
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct EmbeddingConfig {
    pub mode: EmbeddingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_model: Option<String>,
    pub api_chunk_chars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_model_dir: Option<String>,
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
        validate_optional_http_url(self.api_base_url.as_deref(), "embedding.apiBaseUrl")?;
        validate_optional_http_url(
            Some(self.local_download_base_url.as_str()),
            "embedding.localDownloadBaseUrl",
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExtractMode {
    /// Accumulate dirty sessions during the day and run one batch extraction + dream consolidation
    /// every `extract_interval_hours` (optionally near `extract_preferred_hour_local`) when idle.
    #[default]
    Daily,
    /// Legacy immediate idle-sweep extraction after `idle_extract_secs` / `PostCompact` / `SessionShutdown`.
    Idle,
    /// Disable automatic background extraction; writes happen via `memory_save`, `POST /extract/run`,
    /// or explicit `memory.ingest@2` service calls.
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct MemoryConfig {
    /// `"session"` (default, enables H1 prompt cache prefix reuse) or explicit `"profile/model"` / `"model_id"`.
    pub extraction_model: String,
    /// Optional user-defined extraction guidance injected into the dynamic extraction prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_guidance: Option<String>,
    pub auto_extract: bool,
    pub extract_mode: ExtractMode,
    pub extract_interval_hours: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_preferred_hour_local: Option<u8>,
    pub idle_extract_secs: u64,
    pub prefix_cache_ttl_secs: u64,
    pub l2_auto_recall: bool,
    pub l2_token_budget: usize,
    pub l1_owner_token_budget: usize,
    pub l1_project_token_budget: usize,
    pub l1_entity_token_budget: usize,
    pub l15_project_token_budget: usize,
    pub l15_entity_token_budget: usize,
    pub dream_idle_secs: u64,
    pub dream_min_writes: usize,
    pub project_stale_days: u32,
    /// Soft-archive unused `inferred` records of kind `event` or scope `person`/`group` after N days (0 disables).
    pub ephemeral_stale_days: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vec_threshold_override: Option<f32>,
    pub cov_threshold: f32,
    pub idf_floor: f32,
    /// Prepend `[YYYY-MM-DD]` anchor and sort L2 recalled items chronologically ascending.
    pub enable_timeline_ordering: bool,
    /// Write multi-segment `episodes` narratives and expand ±1 adjacent episodes in L2 recall.
    pub enable_episodes: bool,
    pub embedding: EmbeddingConfig,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            extraction_model: "session".to_owned(),
            extraction_guidance: None,
            auto_extract: true,
            extract_mode: ExtractMode::Daily,
            extract_interval_hours: 24,
            extract_preferred_hour_local: None,
            idle_extract_secs: 180,
            prefix_cache_ttl_secs: 240,
            l2_auto_recall: false,
            l2_token_budget: 400,
            l1_owner_token_budget: 1500,
            l1_project_token_budget: 1000,
            l1_entity_token_budget: 300,
            l15_project_token_budget: 400,
            l15_entity_token_budget: 200,
            dream_idle_secs: 600,
            dream_min_writes: 10,
            project_stale_days: 28,
            ephemeral_stale_days: 30,
            vec_threshold_override: None,
            cov_threshold: 0.28,
            idf_floor: 1.1,
            enable_timeline_ordering: true,
            enable_episodes: true,
            embedding: EmbeddingConfig::default(),
        }
    }
}

impl MemoryConfig {
    pub(crate) fn from_extension_config(config: &ExtensionConfig) -> Result<Self, ExtensionError> {
        let mut parsed: Self = config
            .deserialize_or_default()
            .map_err(|error| invalid_memory_config(format!("invalid memory config: {error}")))?;
        parsed.extraction_model = parsed.extraction_model.trim().to_owned();
        if parsed.extraction_model.is_empty() {
            parsed.extraction_model = "session".to_owned();
        }
        parsed.extraction_guidance = parsed
            .extraction_guidance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        parsed.validate()?;
        Ok(parsed)
    }

    pub(crate) fn validate(&self) -> Result<(), ExtensionError> {
        if let Some(guidance) = self.extraction_guidance.as_deref()
            && guidance.chars().count() > 4000
        {
            return Err(invalid_memory_config(
                "extractionGuidance must be at most 4000 characters",
            ));
        }
        if !(1..=168).contains(&self.extract_interval_hours) {
            return Err(invalid_memory_config(
                "extractIntervalHours must be between 1 and 168",
            ));
        }
        if let Some(hour) = self.extract_preferred_hour_local
            && hour > 23
        {
            return Err(invalid_memory_config(
                "extractPreferredHourLocal must be between 0 and 23",
            ));
        }
        if self.idle_extract_secs < 5 {
            return Err(invalid_memory_config(
                "idleExtractSecs must be at least 5 seconds",
            ));
        }
        if self.l2_token_budget < 64 || self.l2_token_budget > 8192 {
            return Err(invalid_memory_config(
                "l2TokenBudget must be between 64 and 8192",
            ));
        }
        if self.l1_owner_token_budget < 100 || self.l1_project_token_budget < 100 {
            return Err(invalid_memory_config(
                "L1 token budgets must be at least 100",
            ));
        }
        if !(0.0..=1.0).contains(&self.cov_threshold) {
            return Err(invalid_memory_config(
                "covThreshold must be between 0.0 and 1.0",
            ));
        }
        if self.idf_floor < 0.0 || !self.idf_floor.is_finite() {
            return Err(invalid_memory_config("idfFloor must be non-negative"));
        }
        if let Some(v) = self.vec_threshold_override
            && (!(0.0..=1.0).contains(&v) || !v.is_finite())
        {
            return Err(invalid_memory_config(
                "vecThresholdOverride must be between 0.0 and 1.0",
            ));
        }
        self.embedding.validate()?;
        Ok(())
    }

    pub(crate) fn uses_session_extraction_model(&self) -> bool {
        self.extraction_model.eq_ignore_ascii_case("session")
    }
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let parsed: MemoryConfig = if raw.is_null() {
        MemoryConfig::default()
    } else {
        serde_json::from_value(raw.clone()).unwrap_or_default()
    };
    let api_key_configured = parsed.embedding.resolved_api_key().is_some();
    let api_key_preview = parsed
        .embedding
        .api_key
        .as_deref()
        .map(redact_secret_preview);

    serde_json::json!({
        "enabled": enabled,
        "extractionModel": parsed.extraction_model,
        "extractionGuidance": parsed.extraction_guidance,
        "autoExtract": parsed.auto_extract,
        "extractMode": parsed.extract_mode,
        "extractIntervalHours": parsed.extract_interval_hours,
        "extractPreferredHourLocal": parsed.extract_preferred_hour_local,
        "idleExtractSecs": parsed.idle_extract_secs,
        "prefixCacheTtlSecs": parsed.prefix_cache_ttl_secs,
        "l2AutoRecall": parsed.l2_auto_recall,
        "l2TokenBudget": parsed.l2_token_budget,
        "l1OwnerTokenBudget": parsed.l1_owner_token_budget,
        "l1ProjectTokenBudget": parsed.l1_project_token_budget,
        "l1EntityTokenBudget": parsed.l1_entity_token_budget,
        "l15ProjectTokenBudget": parsed.l15_project_token_budget,
        "l15EntityTokenBudget": parsed.l15_entity_token_budget,
        "dreamIdleSecs": parsed.dream_idle_secs,
        "dreamMinWrites": parsed.dream_min_writes,
        "projectStaleDays": parsed.project_stale_days,
        "ephemeralStaleDays": parsed.ephemeral_stale_days,
        "vecThresholdOverride": parsed.vec_threshold_override,
        "covThreshold": parsed.cov_threshold,
        "idfFloor": parsed.idf_floor,
        "enableTimelineOrdering": parsed.enable_timeline_ordering,
        "enableEpisodes": parsed.enable_episodes,
        "embedding": {
            "mode": parsed.embedding.mode,
            "apiBaseUrl": parsed.embedding.api_base_url,
            "apiKeyEnv": parsed.embedding.api_key_env,
            "apiKeyConfigured": api_key_configured,
            "apiKeyPreview": api_key_preview,
            "apiModel": parsed.embedding.api_model,
            "apiChunkChars": parsed.embedding.api_chunk_chars,
            "localModelDir": parsed.embedding.local_model_dir,
            "localDownloadBaseUrl": parsed.embedding.local_download_base_url,
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EmbeddingPatch {
    #[serde(default)]
    mode: Option<EmbeddingMode>,
    #[serde(default)]
    api_base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: bool,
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

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigPatch {
    #[serde(default, skip_serializing)]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extraction_model: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_string",
        skip_serializing
    )]
    extraction_guidance: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_extract: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extract_mode: Option<ExtractMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extract_interval_hours: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extract_preferred_hour_local: Option<Option<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_extract_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix_cache_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l2_auto_recall: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l2_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l1_owner_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l1_project_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l1_entity_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l15_project_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l15_entity_token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dream_idle_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dream_min_writes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_stale_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ephemeral_stale_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vec_threshold_override: Option<Option<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cov_threshold: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idf_floor: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enable_timeline_ordering: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enable_episodes: Option<bool>,
    #[serde(default, skip_serializing)]
    embedding: Option<EmbeddingPatch>,
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let parsed_patch: ConfigPatch = serde_json::from_value(patch.clone())
        .map_err(|error| invalid_memory_config(format!("invalid memory config patch: {error}")))?;
    let mut map: Map<String, Value> = astrcode_extension_sdk::config::take_object_map(current);

    merge_serializable_patch(&mut map, &parsed_patch)
        .map_err(|error| invalid_memory_config(format!("failed to merge config patch: {error}")))?;
    if let Some(None) = parsed_patch.vec_threshold_override {
        map.remove("vecThresholdOverride");
    }
    if let Some(None) = parsed_patch.extract_preferred_hour_local {
        map.remove("extractPreferredHourLocal");
    }
    match parsed_patch.extraction_guidance {
        Some(None) => {
            map.remove("extractionGuidance");
        },
        Some(Some(ref raw_guidance)) => {
            let trimmed = raw_guidance.trim();
            if trimmed.is_empty() {
                map.remove("extractionGuidance");
            } else {
                map.insert(
                    "extractionGuidance".to_owned(),
                    Value::String(trimmed.to_owned()),
                );
            }
        },
        None => {},
    }
    if let Some(emb) = parsed_patch.embedding {
        mutate_object_section(&mut map, "embedding", |section| {
            if let Some(mode) = emb.mode
                && let Ok(val) = serde_json::to_value(mode)
            {
                section.insert("mode".to_owned(), val);
            }
            apply_optional_string_field(section, "apiBaseUrl", emb.api_base_url.as_deref());
            apply_secret_pair(
                section,
                "apiKey",
                "apiKeyEnv",
                emb.api_key.as_deref(),
                emb.clear_api_key,
                emb.api_key_env.as_deref(),
            );
            apply_optional_string_field(section, "apiModel", emb.api_model.as_deref());
            if let Some(chunk) = emb.api_chunk_chars {
                section.insert("apiChunkChars".to_owned(), Value::from(chunk));
            }
            apply_optional_string_field(section, "localModelDir", emb.local_model_dir.as_deref());
            if let Some(url) = non_empty_trimmed(emb.local_download_base_url.as_deref()) {
                section.insert("localDownloadBaseUrl".to_owned(), Value::String(url));
            }
        });
    }

    *current = Value::Object(map);
    let candidate: MemoryConfig = serde_json::from_value(current.clone())
        .map_err(|error| invalid_memory_config(format!("invalid memory config: {error}")))?;
    candidate.validate()?;

    let next_enabled = parsed_patch.enabled.unwrap_or(currently_enabled);
    let warning = (!next_enabled).then(|| {
        "astrcode.memory extension is currently disabled; enable it to activate memory v2."
            .to_owned()
    });
    Ok(ExtensionConfigUpdate {
        enabled: parsed_patch.enabled,
        warning,
    })
}

fn validate_optional_http_url(raw: Option<&str>, field_name: &str) -> Result<(), ExtensionError> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let parsed = url::Url::parse(value)
        .map_err(|error| invalid_memory_config(format!("{field_name} is invalid: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid_memory_config(format!(
            "{field_name} must use http or https"
        )));
    }
    Ok(())
}

fn deserialize_nullable_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn invalid_memory_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(message, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_guidance_config_patch_round_trips_clears_and_validates_limit() {
        let mut raw = serde_json::json!({});

        // Set trimmed guidance.
        apply_config_update(
            &mut raw,
            &serde_json::json!({ "extractionGuidance": "  优先保留部署与架构约束  " }),
            true,
        )
        .unwrap();
        let view = config_view(&raw, true);
        assert_eq!(view["extractionGuidance"], "优先保留部署与架构约束");

        // Omitting extractionGuidance preserves existing value.
        apply_config_update(&mut raw, &serde_json::json!({ "l2AutoRecall": true }), true).unwrap();
        assert_eq!(
            config_view(&raw, true)["extractionGuidance"],
            "优先保留部署与架构约束"
        );

        // Blank string or null clears extractionGuidance.
        apply_config_update(
            &mut raw,
            &serde_json::json!({ "extractionGuidance": "   " }),
            true,
        )
        .unwrap();
        assert!(config_view(&raw, true)["extractionGuidance"].is_null());

        apply_config_update(
            &mut raw,
            &serde_json::json!({ "extractionGuidance": "第二条指导" }),
            true,
        )
        .unwrap();
        apply_config_update(
            &mut raw,
            &serde_json::json!({ "extractionGuidance": null }),
            true,
        )
        .unwrap();
        assert!(config_view(&raw, true)["extractionGuidance"].is_null());

        // Excessively long guidance (> 4000 chars) is rejected.
        let too_long = "a".repeat(4001);
        let err = apply_config_update(
            &mut raw,
            &serde_json::json!({ "extractionGuidance": too_long }),
            true,
        );
        assert!(err.is_err());
    }
}
