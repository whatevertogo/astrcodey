use astrcode_extension_sdk::{
    config::{
        apply_secret_pair, merge_serializable_patch, mutate_object_section,
        redact_secret_in_object, take_object_map,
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
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SearchConfig {
    pub(crate) provider: SearchProvider,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deepseek_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deepseek_api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) brave_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) brave_api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) serper_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) serper_api_key_env: Option<String>,
    pub(crate) default_max_results: usize,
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
            default_max_results: 5,
            request_timeout_secs: 30,
        }
    }
}

pub(crate) const DEFAULT_USER_AGENT: &str = "AstrCode/1.0 (+https://github.com/astrcode/astrcode)";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FetchConfig {
    pub(crate) request_timeout_secs: u64,
    pub(crate) max_content_bytes: usize,
    pub(crate) max_output_chars: usize,
    pub(crate) summarizer_max_output_tokens: usize,
    pub(crate) user_agent: String,
    pub(crate) cache_ttl_secs: u64,
    pub(crate) cache_max_entries: usize,
    pub(crate) cache_max_bytes: usize,
    pub(crate) max_redirects: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: 60,
            max_content_bytes: 10 * 1024 * 1024,
            max_output_chars: 100_000,
            summarizer_max_output_tokens: 4_096,
            user_agent: DEFAULT_USER_AGENT.into(),
            cache_ttl_secs: 15 * 60,
            cache_max_entries: 64,
            cache_max_bytes: 50 * 1024 * 1024,
            max_redirects: 10,
        }
    }
}

pub(crate) fn load_config(config: &ExtensionConfig) -> Result<WebToolsConfig, ExtensionError> {
    let config = config.deserialize_or_default::<WebToolsConfig>()?;
    validate_search_limits(
        Some(config.search.default_max_results),
        Some(config.search.request_timeout_secs),
    )?;
    if config.fetch.request_timeout_secs == 0 {
        return Err(invalid_fetch_config(
            "requestTimeoutSecs must be greater than zero",
        ));
    }
    if config.fetch.max_content_bytes == 0 {
        return Err(invalid_fetch_config(
            "maxContentBytes must be greater than zero",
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
    if config.fetch.cache_ttl_secs == 0 {
        return Err(invalid_fetch_config(
            "cacheTtlSecs must be greater than zero",
        ));
    }
    if config.fetch.cache_max_entries == 0 {
        return Err(invalid_fetch_config(
            "cacheMaxEntries must be greater than zero",
        ));
    }
    if config.fetch.cache_max_bytes == 0 {
        return Err(invalid_fetch_config(
            "cacheMaxBytes must be greater than zero",
        ));
    }
    Ok(config)
}

fn validate_search_limits(
    default_max_results: Option<usize>,
    request_timeout_secs: Option<u64>,
) -> Result<(), ExtensionError> {
    if let Some(max_results) = default_max_results
        && !(1..=MAX_SEARCH_RESULTS).contains(&max_results)
    {
        return Err(invalid_search_config(format!(
            "defaultMaxResults must be between 1 and {MAX_SEARCH_RESULTS}"
        )));
    }
    if let Some(timeout_secs) = request_timeout_secs
        && timeout_secs == 0
    {
        return Err(invalid_search_config(
            "requestTimeoutSecs must be greater than zero",
        ));
    }
    Ok(())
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

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct UpdateWebSearchConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<SearchProvider>,
    #[serde(skip_serializing)]
    deepseek_api_key: Option<String>,
    #[serde(skip_serializing)]
    clear_deepseek_api_key: bool,
    #[serde(skip_serializing)]
    deepseek_api_key_env: Option<String>,
    #[serde(skip_serializing)]
    brave_api_key: Option<String>,
    #[serde(skip_serializing)]
    clear_brave_api_key: bool,
    #[serde(skip_serializing)]
    brave_api_key_env: Option<String>,
    #[serde(skip_serializing)]
    serper_api_key: Option<String>,
    #[serde(skip_serializing)]
    clear_serper_api_key: bool,
    #[serde(skip_serializing)]
    serper_api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_max_results: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_timeout_secs: Option<u64>,
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let (search, config_error) = match raw.get("search") {
        None | Some(Value::Null) => (SearchConfig::default(), None),
        Some(value) => match SearchConfig::deserialize(value) {
            Ok(config) => (config, None),
            Err(error) => (
                SearchConfig::default(),
                Some(format!("invalid web search config: {error}")),
            ),
        },
    };

    let mut map = match serde_json::to_value(&search) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    map.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(error) = config_error {
        map.insert("configError".to_owned(), Value::String(error));
    }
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

    validate_search_limits(request.default_max_results, request.request_timeout_secs)?;

    let mut web_tools_obj = take_object_map(current);

    mutate_object_section(
        &mut web_tools_obj,
        "search",
        |search| -> Result<(), ExtensionError> {
            merge_serializable_patch(search, &request)
                .map_err(|error| invalid_search_config(error.to_string()))?;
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
    fn fetch_output_limits_must_be_positive() {
        for value in [
            serde_json::json!({ "fetch": { "requestTimeoutSecs": 0 } }),
            serde_json::json!({ "fetch": { "maxContentBytes": 0 } }),
            serde_json::json!({ "fetch": { "maxOutputChars": 0 } }),
            serde_json::json!({ "fetch": { "summarizerMaxOutputTokens": 0 } }),
            serde_json::json!({ "fetch": { "cacheTtlSecs": 0 } }),
            serde_json::json!({ "fetch": { "cacheMaxEntries": 0 } }),
            serde_json::json!({ "fetch": { "cacheMaxBytes": 0 } }),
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
        assert_eq!(view["enabled"], true);
        assert!(view.get("configError").is_none());
        assert_eq!(view["provider"], "deepseek");

        let corrupt_view = config_view(
            &serde_json::json!({ "search": { "defaultMaxResults": "bad" } }),
            false,
        );
        assert_eq!(corrupt_view["enabled"], false);
        assert!(
            corrupt_view
                .get("configError")
                .and_then(Value::as_str)
                .is_some_and(|msg| msg.contains("invalid web search config"))
        );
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
