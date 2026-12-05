//! Built-in provider specs used by config-facing UI and provider setup flows.
//!
//! Runtime provider construction still reads user profiles from `Config`. This
//! catalog describes stable presets at the config boundary: provider family,
//! wire format, auth scheme, common endpoint presets, seed model names, and
//! built-in thinking capability defaults.

use crate::{
    config::{ProviderAuthScheme, ProviderWireFormat},
    llm::PromptCacheRetention,
};

mod thinking;

pub use thinking::resolve_thinking_capability;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderEndpointPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: Option<&'static str>,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpecCapabilities {
    pub prompt_cache_key: bool,
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    pub stream_usage: bool,
    pub reasoning_effort: bool,
    pub strict_tool_use: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub provider_kind: &'static str,
    pub wire_format: ProviderWireFormat,
    pub auth_scheme: ProviderAuthScheme,
    pub default_model: &'static str,
    pub api_key_env_vars: &'static [&'static str],
    pub endpoints: &'static [ProviderEndpointPreset],
    pub capabilities: ProviderSpecCapabilities,
}

const OPENAI_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "official",
    label: "Official",
    base_url: Some("https://api.openai.com/v1"),
    is_default: true,
}];

const ANTHROPIC_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "official",
    label: "Official",
    base_url: Some("https://api.anthropic.com/v1"),
    is_default: true,
}];

const DEEPSEEK_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "official",
    label: "Official",
    base_url: Some("https://api.deepseek.com"),
    is_default: true,
}];

const QWEN_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "dashscope-compatible",
    label: "DashScope Compatible",
    base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
    is_default: true,
}];

const ARK_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "ark-beijing",
    label: "Ark Beijing",
    base_url: Some("https://ark.cn-beijing.volces.com/api/v3"),
    is_default: true,
}];

const ZHIPU_ENDPOINTS: &[ProviderEndpointPreset] = &[
    ProviderEndpointPreset {
        id: "zai-coding-paas",
        label: "Z.ai Coding PAAS",
        base_url: Some("https://api.z.ai/api/coding/paas/v4"),
        is_default: true,
    },
    ProviderEndpointPreset {
        id: "bigmodel-coding-paas",
        label: "BigModel Coding PAAS",
        base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4"),
        is_default: false,
    },
];

const OPENAI_COMPATIBLE_ENDPOINTS: &[ProviderEndpointPreset] = &[ProviderEndpointPreset {
    id: "custom",
    label: "Custom",
    base_url: None,
    is_default: true,
}];

const OPENAI_RESPONSES_CAPABILITIES: ProviderSpecCapabilities = ProviderSpecCapabilities {
    prompt_cache_key: true,
    prompt_cache_retention: None,
    stream_usage: true,
    reasoning_effort: true,
    strict_tool_use: true,
};

const BASIC_CAPABILITIES: ProviderSpecCapabilities = ProviderSpecCapabilities {
    prompt_cache_key: false,
    prompt_cache_retention: None,
    stream_usage: false,
    reasoning_effort: false,
    strict_tool_use: false,
};

const ANTHROPIC_CAPABILITIES: ProviderSpecCapabilities = ProviderSpecCapabilities {
    prompt_cache_retention: Some(PromptCacheRetention::OneHour),
    strict_tool_use: true,
    ..BASIC_CAPABILITIES
};

const BUILTIN_PROVIDER_CATALOG: &[ProviderSpec] = &[
    ProviderSpec {
        id: "openai",
        display_name: "OpenAI",
        provider_kind: "openai",
        wire_format: ProviderWireFormat::OpenAiResponses,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "gpt-4.1",
        api_key_env_vars: &["OPENAI_API_KEY"],
        endpoints: OPENAI_ENDPOINTS,
        capabilities: OPENAI_RESPONSES_CAPABILITIES,
    },
    ProviderSpec {
        id: "anthropic",
        display_name: "Anthropic",
        provider_kind: "anthropic",
        wire_format: ProviderWireFormat::AnthropicMessages,
        auth_scheme: ProviderAuthScheme::XApiKey,
        default_model: "claude-sonnet-4-6",
        api_key_env_vars: &["ANTHROPIC_API_KEY"],
        endpoints: ANTHROPIC_ENDPOINTS,
        capabilities: ANTHROPIC_CAPABILITIES,
    },
    ProviderSpec {
        id: "deepseek",
        display_name: "DeepSeek",
        provider_kind: "deepseek",
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "deepseek-v4-flash",
        api_key_env_vars: &["DEEPSEEK_API_KEY"],
        endpoints: DEEPSEEK_ENDPOINTS,
        capabilities: BASIC_CAPABILITIES,
    },
    ProviderSpec {
        id: "qwen",
        display_name: "Qwen",
        provider_kind: "qwen",
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "qwen3-coder-plus",
        api_key_env_vars: &["DASHSCOPE_API_KEY", "QWEN_API_KEY"],
        endpoints: QWEN_ENDPOINTS,
        capabilities: BASIC_CAPABILITIES,
    },
    ProviderSpec {
        id: "ark",
        display_name: "Volcengine Ark",
        provider_kind: "ark",
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "doubao-seed-1-6",
        api_key_env_vars: &["ARK_API_KEY", "VOLCENGINE_API_KEY"],
        endpoints: ARK_ENDPOINTS,
        capabilities: BASIC_CAPABILITIES,
    },
    ProviderSpec {
        id: "zhipu",
        display_name: "Zhipu",
        provider_kind: "zhipu",
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "glm-5.2",
        api_key_env_vars: &["ZHIPU_API_KEY", "BIGMODEL_API_KEY"],
        endpoints: ZHIPU_ENDPOINTS,
        capabilities: BASIC_CAPABILITIES,
    },
    ProviderSpec {
        id: "openai-compatible",
        display_name: "OpenAI Compatible",
        provider_kind: "openai-compatible",
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        default_model: "gpt-4.1",
        api_key_env_vars: &["OPENAI_API_KEY"],
        endpoints: OPENAI_COMPATIBLE_ENDPOINTS,
        capabilities: BASIC_CAPABILITIES,
    },
];

pub fn builtin_provider_catalog() -> &'static [ProviderSpec] {
    BUILTIN_PROVIDER_CATALOG
}

fn url_host_matches(base_url: &str, expected_host: &str) -> bool {
    let trimmed = base_url.trim();
    let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case(expected_host)
}

/// 未显式声明 `supports_prompt_cache_key` 时，仅对已知支持该字段的官方 OpenAI 端点默认开启，
/// 避免向拒绝未知字段的第三方 OpenAI 兼容网关误发 `prompt_cache_key`。
pub fn default_supports_prompt_cache_key(base_url: &str, wire_format: ProviderWireFormat) -> bool {
    wire_format.is_openai_compatible() && url_host_matches(base_url, "api.openai.com")
}

/// 未显式声明 `prompt_cache_retention` 时，仅对已知支持 1h 扩展缓存的官方 Claude API
/// 端点默认启用 `1h`，避免向第三方 Anthropic 兼容网关误发 `ttl: "1h"`。
/// 如需在官方端点回退到标准 5 分钟缓存，可显式配置 `promptCacheRetention = "5m"`。
pub fn default_prompt_cache_retention(
    base_url: &str,
    wire_format: ProviderWireFormat,
) -> Option<PromptCacheRetention> {
    (wire_format == ProviderWireFormat::AnthropicMessages
        && url_host_matches(base_url, "api.anthropic.com"))
    .then_some(PromptCacheRetention::OneHour)
}

/// Derive fallback API key environment variable names for a profile from
/// [`BUILTIN_PROVIDER_CATALOG`].
pub(crate) fn fallback_api_key_env_vars(
    name: &str,
    provider_kind: &str,
    base_url: &str,
    wire_format: ProviderWireFormat,
) -> &'static [&'static str] {
    let matches_alias = |spec: &ProviderSpec, value: &str| {
        spec.id == value || spec.provider_kind == value || (spec.id == "zhipu" && value == "zai")
    };
    let is_specific = |spec: &ProviderSpec| !matches!(spec.id, "openai" | "openai-compatible");

    if let Some(spec) = BUILTIN_PROVIDER_CATALOG.iter().find(|spec| {
        is_specific(spec)
            && (matches_alias(spec, name)
                || matches_alias(spec, provider_kind)
                || spec.endpoints.iter().any(|endpoint| {
                    endpoint
                        .base_url
                        .and_then(|url| url.strip_prefix("https://"))
                        .and_then(|rest| rest.split('/').next())
                        .is_some_and(|host| !host.is_empty() && base_url.contains(host))
                }))
    }) {
        return spec.api_key_env_vars;
    }

    if (name == "openai" || provider_kind == "openai")
        && let Some(spec) = BUILTIN_PROVIDER_CATALOG
            .iter()
            .find(|spec| spec.id == "openai")
    {
        return spec.api_key_env_vars;
    }

    match wire_format {
        ProviderWireFormat::AnthropicMessages => &["ANTHROPIC_API_KEY"],
        // openai-compatible providers vary widely; do not guess here.
        ProviderWireFormat::OpenAiChatCompletions | ProviderWireFormat::OpenAiResponses => &[],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn builtin_catalog_ids_are_unique() {
        let mut seen = BTreeSet::new();
        for spec in builtin_provider_catalog() {
            assert!(seen.insert(spec.id), "duplicate provider spec {}", spec.id);
        }
    }

    #[test]
    fn builtin_catalog_entries_have_one_default_endpoint() {
        for spec in builtin_provider_catalog() {
            let default_count = spec
                .endpoints
                .iter()
                .filter(|endpoint| endpoint.is_default)
                .count();
            assert_eq!(default_count, 1, "provider spec {}", spec.id);
        }
    }

    #[test]
    fn strict_tool_use_is_enabled_only_for_verified_presets() {
        for spec in builtin_provider_catalog() {
            assert_eq!(
                spec.capabilities.strict_tool_use,
                matches!(spec.id, "openai" | "anthropic"),
                "provider spec {}",
                spec.id
            );
        }
    }

    #[test]
    fn domestic_openai_compatible_presets_have_expected_shape() {
        for id in ["qwen", "ark", "zhipu"] {
            let spec = builtin_provider_catalog()
                .iter()
                .find(|spec| spec.id == id)
                .expect("provider spec exists");
            assert_eq!(spec.wire_format, ProviderWireFormat::OpenAiChatCompletions);
            assert_eq!(spec.auth_scheme, ProviderAuthScheme::Bearer);
            assert!(spec.endpoints[0].base_url.is_some());
        }
    }

    #[test]
    fn zhipu_catalog_accepts_current_and_legacy_coding_endpoints() {
        let spec = builtin_provider_catalog()
            .iter()
            .find(|spec| spec.id == "zhipu")
            .expect("zhipu provider spec exists");
        assert!(
            spec.endpoints
                .iter()
                .any(|endpoint| endpoint.base_url == Some("https://api.z.ai/api/coding/paas/v4"))
        );
        assert!(spec.endpoints.iter().any(
            |endpoint| endpoint.base_url == Some("https://open.bigmodel.cn/api/coding/paas/v4")
        ));
    }

    #[test]
    fn anthropic_official_preset_enables_one_hour_prompt_cache_retention_only() {
        for spec in builtin_provider_catalog() {
            let expected = (spec.id == "anthropic").then_some(PromptCacheRetention::OneHour);
            assert_eq!(
                spec.capabilities.prompt_cache_retention, expected,
                "provider spec {}",
                spec.id
            );
        }
        assert_eq!(
            default_prompt_cache_retention(
                "https://api.anthropic.com/v1",
                ProviderWireFormat::AnthropicMessages
            ),
            Some(PromptCacheRetention::OneHour)
        );
        assert_eq!(
            default_prompt_cache_retention(
                "https://open.bigmodel.cn/api/anthropic",
                ProviderWireFormat::AnthropicMessages
            ),
            None
        );
        assert_eq!(
            default_prompt_cache_retention(
                "https://api.anthropic.com/v1",
                ProviderWireFormat::OpenAiChatCompletions
            ),
            None
        );
    }
}
