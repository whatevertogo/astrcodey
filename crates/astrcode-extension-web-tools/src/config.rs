use astrcode_extension_sdk::{
    config::{
        apply_secret_pair, apply_value_field, mutate_object_section, redact_secret_in_object,
        take_object_map,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) const EXTENSION_ID: &str = "astrcode-web-tools";
pub(crate) const MAX_SEARCH_RESULTS: usize = 20;
pub(crate) const DEEPSEEK_DEFAULT_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";

pub(crate) const WEB_SEARCH_TOOL_NAME: &str = "web-search";
pub(crate) const FETCH_URL_TOOL_NAME: &str = "fetch-url";

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WebToolsConfig {
    #[serde(default)]
    pub(crate) search: SearchConfig,
    #[serde(default)]
    pub(crate) fetch: FetchConfig,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SearchProvider {
    #[default]
    DuckDuckGo,
    DeepSeek,
    Brave,
    Serper,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SearchConfig {
    #[serde(default)]
    pub(crate) provider: SearchProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deepseek_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deepseek_api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) brave_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) brave_api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) serper_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) serper_api_key_env: Option<String>,
    #[serde(default = "default_max_results")]
    pub(crate) default_max_results: usize,
    #[serde(default = "default_search_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            provider: SearchProvider::default(),
            deepseek_api_key: None,
            deepseek_api_key_env: None,
            brave_api_key: None,
            brave_api_key_env: None,
            serper_api_key: None,
            serper_api_key_env: None,
            default_max_results: default_max_results(),
            request_timeout_secs: default_search_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FetchConfig {
    #[serde(default = "default_fetch_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
    #[serde(default = "default_max_content_bytes")]
    pub(crate) max_content_bytes: usize,
    #[serde(default = "default_max_output_chars")]
    pub(crate) max_output_chars: usize,
    #[serde(default = "default_summarizer_max_output_tokens")]
    pub(crate) summarizer_max_output_tokens: usize,
    #[serde(default = "default_user_agent")]
    pub(crate) user_agent: String,
    #[serde(default = "default_cache_ttl_secs")]
    pub(crate) cache_ttl_secs: u64,
    #[serde(default = "default_cache_max_entries")]
    pub(crate) cache_max_entries: usize,
    #[serde(default = "default_cache_max_bytes")]
    pub(crate) cache_max_bytes: usize,
    #[serde(default = "default_max_redirects")]
    pub(crate) max_redirects: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: default_fetch_timeout_secs(),
            max_content_bytes: default_max_content_bytes(),
            max_output_chars: default_max_output_chars(),
            summarizer_max_output_tokens: default_summarizer_max_output_tokens(),
            user_agent: default_user_agent(),
            cache_ttl_secs: default_cache_ttl_secs(),
            cache_max_entries: default_cache_max_entries(),
            cache_max_bytes: default_cache_max_bytes(),
            max_redirects: default_max_redirects(),
        }
    }
}

const fn default_max_results() -> usize {
    5
}

const fn default_search_timeout_secs() -> u64 {
    30
}

const fn default_fetch_timeout_secs() -> u64 {
    60
}

const fn default_max_content_bytes() -> usize {
    10 * 1024 * 1024
}

const fn default_max_output_chars() -> usize {
    100_000
}

const fn default_summarizer_max_output_tokens() -> usize {
    4_096
}

pub(crate) const DEFAULT_USER_AGENT: &str = "AstrCode/1.0 (+https://github.com/astrcode/astrcode)";

fn default_user_agent() -> String {
    DEFAULT_USER_AGENT.into()
}

const fn default_cache_ttl_secs() -> u64 {
    15 * 60
}

const fn default_cache_max_entries() -> usize {
    64
}

const fn default_cache_max_bytes() -> usize {
    50 * 1024 * 1024
}

const fn default_max_redirects() -> usize {
    10
}

pub(crate) fn load_config(config: &ExtensionConfig) -> Result<WebToolsConfig, ExtensionError> {
    let config = config.deserialize_or_default::<WebToolsConfig>()?;
    if !(1..=MAX_SEARCH_RESULTS).contains(&config.search.default_max_results) {
        return Err(invalid_search_config(format!(
            "defaultMaxResults must be between 1 and {MAX_SEARCH_RESULTS}"
        )));
    }
    if config.search.request_timeout_secs == 0 {
        return Err(invalid_search_config(
            "requestTimeoutSecs must be greater than zero",
        ));
    }
    if config.fetch.max_output_chars == 0 {
        return Err(invalid_fetch_config(
            "maxOutputChars must be greater than zero",
        ));
    }
    if config.fetch.summarizer_max_output_tokens == 0 {
        return Err(invalid_fetch_config(
            "summarizerMaxOutputTokens must be greater than zero",
        ));
    }
    Ok(config)
}

fn invalid_search_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message,
        Some(format!(
            "check [extensions.{EXTENSION_ID}.search] in config.toml"
        )),
    )
}

fn invalid_fetch_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message,
        Some(format!(
            "set extensions.{EXTENSION_ID}.fetch to valid positive limits"
        )),
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateWebSearchConfigPatch {
    #[serde(default)]
    provider: Option<SearchProvider>,
    #[serde(default)]
    deepseek_api_key: Option<String>,
    #[serde(default)]
    clear_deepseek_api_key: bool,
    #[serde(default)]
    deepseek_api_key_env: Option<String>,
    #[serde(default)]
    brave_api_key: Option<String>,
    #[serde(default)]
    clear_brave_api_key: bool,
    #[serde(default)]
    brave_api_key_env: Option<String>,
    #[serde(default)]
    serper_api_key: Option<String>,
    #[serde(default)]
    clear_serper_api_key: bool,
    #[serde(default)]
    serper_api_key_env: Option<String>,
    #[serde(default)]
    default_max_results: Option<usize>,
    #[serde(default)]
    request_timeout_secs: Option<u64>,
}

pub(crate) fn config_view(raw: &Value, _enabled: bool) -> Value {
    let search = raw
        .get("search")
        .and_then(|value| SearchConfig::deserialize(value).ok())
        .unwrap_or_default();

    let mut map = match serde_json::to_value(&search) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    redact_secret_in_object(
        &mut map,
        "deepseekApiKey",
        "deepseekApiKeyEnv",
        "hasDeepseekApiKey",
        Some(DEEPSEEK_DEFAULT_API_KEY_ENV),
    );
    redact_secret_in_object(
        &mut map,
        "braveApiKey",
        "braveApiKeyEnv",
        "hasBraveApiKey",
        None,
    );
    redact_secret_in_object(
        &mut map,
        "serperApiKey",
        "serperApiKeyEnv",
        "hasSerperApiKey",
        None,
    );
    Value::Object(map)
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateWebSearchConfigPatch::deserialize(patch)
        .map_err(|error| invalid_search_config(error.to_string()))?;

    if let Some(max_results) = request.default_max_results
        && !(1..=MAX_SEARCH_RESULTS).contains(&max_results)
    {
        return Err(invalid_search_config(format!(
            "defaultMaxResults must be between 1 and {MAX_SEARCH_RESULTS}"
        )));
    }
    if let Some(timeout_secs) = request.request_timeout_secs
        && timeout_secs == 0
    {
        return Err(invalid_search_config(
            "requestTimeoutSecs must be greater than zero",
        ));
    }

    let mut web_tools_obj = take_object_map(current);

    mutate_object_section(
        &mut web_tools_obj,
        "search",
        |search| -> Result<(), ExtensionError> {
            apply_value_field(search, "provider", request.provider).map_err(|error| {
                invalid_search_config(format!("invalid search provider: {error}"))
            })?;
            apply_secret_pair(
                search,
                "deepseekApiKey",
                "deepseekApiKeyEnv",
                request.deepseek_api_key.as_deref(),
                request.clear_deepseek_api_key,
                request.deepseek_api_key_env.as_deref(),
            );
            apply_secret_pair(
                search,
                "braveApiKey",
                "braveApiKeyEnv",
                request.brave_api_key.as_deref(),
                request.clear_brave_api_key,
                request.brave_api_key_env.as_deref(),
            );
            apply_secret_pair(
                search,
                "serperApiKey",
                "serperApiKeyEnv",
                request.serper_api_key.as_deref(),
                request.clear_serper_api_key,
                request.serper_api_key_env.as_deref(),
            );
            apply_value_field(search, "defaultMaxResults", request.default_max_results)
                .map_err(|error| invalid_search_config(error.to_string()))?;
            apply_value_field(search, "requestTimeoutSecs", request.request_timeout_secs)
                .map_err(|error| invalid_search_config(error.to_string()))?;
            Ok(())
        },
    )?;
    *current = Value::Object(web_tools_obj);

    let warning = (!currently_enabled).then(|| {
        "astrcode-web-tools extension is currently disabled; enable it in Plugins to use web search"
            .to_owned()
    });
    Ok(ExtensionConfigUpdate {
        enabled: None,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_uses_defaults() {
        let config = load_config(&ExtensionConfig::default()).unwrap();
        assert_eq!(config.search.provider, SearchProvider::DuckDuckGo);
        assert_eq!(config.search.default_max_results, 5);
        assert_eq!(config.fetch.max_output_chars, 100_000);
        assert_eq!(config.fetch.summarizer_max_output_tokens, 4_096);
    }

    #[test]
    fn fetch_output_limits_must_be_positive() {
        for value in [
            serde_json::json!({ "fetch": { "maxOutputChars": 0 } }),
            serde_json::json!({ "fetch": { "summarizerMaxOutputTokens": 0 } }),
        ] {
            let config =
                astrcode_extension_sdk::extension::internal::extension_config(EXTENSION_ID, value);
            assert!(matches!(
                load_config(&config),
                Err(ExtensionError::InvalidInput { .. })
            ));
        }
    }

    #[test]
    fn search_limits_are_validated_in_load_config() {
        for value in [
            serde_json::json!({ "search": { "defaultMaxResults": 0 } }),
            serde_json::json!({ "search": { "defaultMaxResults": 21 } }),
            serde_json::json!({ "search": { "requestTimeoutSecs": 0 } }),
        ] {
            let config =
                astrcode_extension_sdk::extension::internal::extension_config(EXTENSION_ID, value);
            assert!(matches!(
                load_config(&config),
                Err(ExtensionError::InvalidInput { .. })
            ));
        }
    }

    #[test]
    fn config_view_and_update_preserve_fetch_and_redact_secrets() {
        let mut raw = serde_json::json!({
            "fetch": { "cacheTtlSecs": 600 }
        });
        let update = apply_config_update(
            &mut raw,
            &serde_json::json!({
                "provider": "deepseek",
                "deepseekApiKey": "sk-test",
                "deepseekApiKeyEnv": "CUSTOM_DS_KEY",
                "defaultMaxResults": 8,
                "requestTimeoutSecs": 45
            }),
            true,
        )
        .unwrap();
        assert!(update.warning.is_none());
        assert_eq!(raw["fetch"]["cacheTtlSecs"], 600);
        assert_eq!(raw["search"]["deepseekApiKey"], "sk-test");

        let view = config_view(&raw, true);
        assert_eq!(view["provider"], "deepseek");
        assert_eq!(view["hasDeepseekApiKey"], true);
        assert_eq!(view["deepseekApiKeyEnv"], "CUSTOM_DS_KEY");
        assert_eq!(view["defaultMaxResults"], 8);
        assert_eq!(view["requestTimeoutSecs"], 45);
        assert!(view.get("deepseekApiKey").is_none());

        // Clearing env var preserves inline secret; clearDeepseekApiKey removes it.
        apply_config_update(
            &mut raw,
            &serde_json::json!({ "deepseekApiKeyEnv": "" }),
            true,
        )
        .unwrap();
        assert_eq!(raw["search"]["deepseekApiKey"], "sk-test");
        assert!(raw["search"].get("deepseekApiKeyEnv").is_none());

        let disabled_update = apply_config_update(
            &mut raw,
            &serde_json::json!({ "clearDeepseekApiKey": true }),
            false,
        )
        .unwrap();
        assert!(
            disabled_update
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("disabled"))
        );
        assert!(raw["search"].get("deepseekApiKey").is_none());
    }
}
