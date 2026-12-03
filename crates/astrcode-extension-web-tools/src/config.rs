use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_secret_field, mutate_object_section, non_empty_trimmed,
        resolve_secret_value,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SearchConfig {
    #[serde(default)]
    pub(crate) provider: SearchProvider,
    pub(crate) deepseek_api_key: Option<String>,
    pub(crate) deepseek_api_key_env: Option<String>,
    pub(crate) brave_api_key: Option<String>,
    pub(crate) brave_api_key_env: Option<String>,
    pub(crate) serper_api_key: Option<String>,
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

pub(crate) fn resolve_api_key(inline: Option<&str>, env_name: Option<&str>) -> Option<String> {
    resolve_secret_value(inline, env_name)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WebSearchConfigView {
    provider: SearchProvider,
    has_deepseek_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    deepseek_api_key_env: Option<String>,
    has_brave_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    brave_api_key_env: Option<String>,
    has_serper_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    serper_api_key_env: Option<String>,
    default_max_results: usize,
    request_timeout_secs: u64,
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

    let deepseek_api_key_env = non_empty_trimmed(search.deepseek_api_key_env.as_deref());
    let brave_api_key_env = non_empty_trimmed(search.brave_api_key_env.as_deref());
    let serper_api_key_env = non_empty_trimmed(search.serper_api_key_env.as_deref());

    let view = WebSearchConfigView {
        provider: search.provider,
        has_deepseek_api_key: resolve_api_key(
            search.deepseek_api_key.as_deref(),
            Some(
                deepseek_api_key_env
                    .as_deref()
                    .unwrap_or(DEEPSEEK_DEFAULT_API_KEY_ENV),
            ),
        )
        .is_some(),
        deepseek_api_key_env,
        has_brave_api_key: resolve_api_key(
            search.brave_api_key.as_deref(),
            brave_api_key_env.as_deref(),
        )
        .is_some(),
        brave_api_key_env,
        has_serper_api_key: resolve_api_key(
            search.serper_api_key.as_deref(),
            serper_api_key_env.as_deref(),
        )
        .is_some(),
        serper_api_key_env,
        default_max_results: search.default_max_results,
        request_timeout_secs: search.request_timeout_secs,
    };
    serde_json::to_value(view).unwrap_or_else(|_| Value::Object(Map::new()))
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

    let mut web_tools_obj = match std::mem::take(current) {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    mutate_object_section(
        &mut web_tools_obj,
        "search",
        |search| -> Result<(), ExtensionError> {
            if let Some(provider) = request.provider {
                let serialized = serde_json::to_value(provider).map_err(|error| {
                    invalid_search_config(format!("invalid search provider: {error}"))
                })?;
                search.insert("provider".to_owned(), serialized);
            }

            apply_secret_field(
                search,
                "deepseekApiKey",
                request.deepseek_api_key.as_deref(),
                request.clear_deepseek_api_key,
            );
            apply_optional_string_field(
                search,
                "deepseekApiKeyEnv",
                request.deepseek_api_key_env.as_deref(),
            );
            apply_secret_field(
                search,
                "braveApiKey",
                request.brave_api_key.as_deref(),
                request.clear_brave_api_key,
            );
            apply_optional_string_field(
                search,
                "braveApiKeyEnv",
                request.brave_api_key_env.as_deref(),
            );
            apply_secret_field(
                search,
                "serperApiKey",
                request.serper_api_key.as_deref(),
                request.clear_serper_api_key,
            );
            apply_optional_string_field(
                search,
                "serperApiKeyEnv",
                request.serper_api_key_env.as_deref(),
            );

            if let Some(max_results) = request.default_max_results {
                search.insert(
                    "defaultMaxResults".to_owned(),
                    serde_json::json!(max_results),
                );
            }
            if let Some(timeout_secs) = request.request_timeout_secs {
                search.insert(
                    "requestTimeoutSecs".to_owned(),
                    serde_json::json!(timeout_secs),
                );
            }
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
    use std::sync::{Mutex, OnceLock};

    use super::*;

    fn api_key_env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn resolve_api_key_prefers_inline_value() {
        assert_eq!(
            resolve_api_key(Some("inline-key"), Some("MISSING_ENV")),
            Some("inline-key".into())
        );
    }

    #[test]
    fn resolve_api_key_supports_env_prefix_in_inline_and_env_name() {
        let _guard = api_key_env_lock().lock().unwrap();
        let env_var = "ASTRCODE_WEB_TOOLS_TEST_API_KEY";
        // SAFETY: tests touching this unique env var serialize on `api_key_env_lock`.
        unsafe { std::env::set_var(env_var, "env-secret-key") };

        assert_eq!(
            resolve_api_key(Some(&format!("env:{env_var}")), None),
            Some("env-secret-key".into())
        );
        assert_eq!(
            resolve_api_key(None, Some(&format!("env:{env_var}"))),
            Some("env-secret-key".into())
        );

        // SAFETY: tests touching this unique env var serialize on `api_key_env_lock`.
        unsafe { std::env::remove_var(env_var) };
    }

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
