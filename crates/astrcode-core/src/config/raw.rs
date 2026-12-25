//! 原始配置类型——从磁盘读取的配置结构（所有字段可选/带默认值）。
//!
//! 这些类型直接对应配置文件结构，使用 `serde` 进行序列化/反序列化。
//! 字段使用 `camelCase` 命名约定。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::llm::{
    PromptCacheRetention,
    thinking::{ThinkingCapability, ThinkingConfig},
};

/// 扩展配置的原始值类型。
/// 用户可在 `config.toml` 的 `extensions.<id>` 下写入扩展自定义配置，
/// 由扩展在 `start()` 时自行反序列化为具体类型。
pub type ExtensionRawConfig = serde_json::Value;

// ─── 顶层 Config ────────────────────────────────────────────────────────

/// 顶层配置结构，对应配置文件的完整内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// 配置文件格式版本。
    #[serde(default = "super::defaults::default_version")]
    pub version: String,
    /// 当前激活的配置文件名称。
    #[serde(default)]
    pub active_profile: String,
    /// 当前激活的模型标识。
    #[serde(default)]
    pub active_model: String,
    /// 运行时配置段（超时、重试等）。
    #[serde(default)]
    pub runtime: RuntimeSection,
    /// 可用的 LLM 配置文件列表。
    #[serde(default)]
    pub profiles: Vec<Profile>,
    /// 扩展专有配置。key 为扩展 id（如 `"astrcode-coding"`），value 为任意 JSON。
    ///
    /// 通过此字段，用户可在配置文件中统一管理各扩展的参数，无需扩展各自从额外文件读取。
    /// 扩展在 `start(ctx)` 时通过 `ctx.config().deserialize::<T>()` 获取。
    ///
    /// 例：
    /// ```toml
    /// [extensions.astrcode-memory]
    /// maxContexts = 10
    /// autoExtract = true
    /// ```
    #[serde(default)]
    pub extensions: Option<BTreeMap<String, ExtensionRawConfig>>,
    /// 用户权限规则（Tool Gate DSL）。
    #[serde(default)]
    pub permissions: Option<crate::permission::PermissionsSection>,
    /// 全局本地沙箱配置（仅由全局 config.toml 控制，不接受项目级 overlay 放宽）。
    #[serde(default)]
    pub sandbox: Option<crate::sandbox::SandboxSection>,
    /// 远程 S5R WebSocket 扩展配置（仅由全局 config.toml 控制，不接受项目级 overlay 注入）。
    ///
    /// key 为权威 `extension_id`，启停开关统一由 `runtime.extensionStates` 控制，
    /// 扩展业务配置由 `extensions.<id>` 承载。
    #[serde(default)]
    pub remote_extensions: Option<BTreeMap<String, RemoteExtensionConfig>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: super::defaults::default_version(),
            active_profile: String::new(),
            active_model: String::new(),
            runtime: RuntimeSection::default(),
            profiles: Vec::new(),
            extensions: None,
            permissions: None,
            sandbox: None,
            remote_extensions: None,
        }
    }
}

/// 远程 S5R WebSocket 扩展连接配置（位于全局 `config.toml` 的 `[remoteExtensions.<id>]`）。
///
/// 标量字段声明在 `headers` 之前，确保 `toml::to_string_pretty` 不会因表段顺序触发
/// `ValueAfterTable` 错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteExtensionConfig {
    /// 远程 S5R WebSocket 端点 URL（`ws://` 或 `wss://`，禁止内嵌 userinfo）。
    pub url: String,
    /// 可选 Bearer 鉴权令牌，支持 `env:VAR_NAME` 前缀引用环境变量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
    /// WebSocket 建连超时时间（秒），范围 `1..=120`，默认 `10`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u64>,
    /// 是否显式允许非 loopback 主机的明文 `ws://` 连接（默认 `false`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_insecure_ws: Option<bool>,
    /// 附加到 WebSocket 握手请求的自定义 HTTP 头，值支持 `env:VAR_NAME` 前缀引用环境变量。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

// ─── Profile ─────────────────────────────────────────────────────────────

/// LLM 提供者配置文件，定义一个 API 端点的完整连接信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Profile {
    /// 配置文件名称（如 "deepseek"、"openai"）。
    pub name: String,
    /// 提供者家族，用于展示和环境变量兜底，不决定协议形状。
    pub provider_kind: String,
    /// 与上游服务通信的协议格式。
    pub wire_format: ProviderWireFormat,
    /// API key 的鉴权方式。
    pub auth_scheme: ProviderAuthScheme,
    /// API 端点的基础 URL。
    pub base_url: String,
    /// API 密钥，支持 `env:VAR_NAME` 前缀引用环境变量。
    pub api_key: Option<String>,
    /// 此配置文件下可用的模型列表。
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// Provider 能力声明。
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
}

/// Provider wire 协议格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderWireFormat {
    /// OpenAI Chat Completions wire format.
    #[serde(rename = "openai_chat_completions")]
    OpenAiChatCompletions,
    /// OpenAI Responses wire format.
    #[serde(rename = "openai_responses")]
    OpenAiResponses,
    /// Anthropic Messages wire format.
    #[serde(rename = "anthropic_messages")]
    AnthropicMessages,
}

impl ProviderWireFormat {
    pub fn is_openai_compatible(self) -> bool {
        matches!(self, Self::OpenAiChatCompletions | Self::OpenAiResponses)
    }
}

/// Provider API key 鉴权方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthScheme {
    /// 不自动添加鉴权头。
    None,
    /// `Authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>`.
    XApiKey,
}

/// Provider 能力声明。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderCapabilities {
    /// 是否支持 prompt cache key。
    pub supports_prompt_cache_key: Option<bool>,
    /// 可选的 prompt cache retention。
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    /// 是否支持流式用量统计。
    pub supports_stream_usage: Option<bool>,
    /// 是否支持 OpenAI / Anthropic strict tool use。
    pub supports_strict_tool_use: Option<bool>,
}

/// 模型配置，定义一个具体模型的参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelConfig {
    /// 模型标识（如 "deepseek-chat"、"gpt-4.1"）。
    pub id: String,
    /// 最大输出 token 数。
    pub max_tokens: Option<u32>,
    /// 上下文窗口大小限制（token 数）。
    pub context_limit: Option<usize>,
    /// 统一模型选项（推荐）：集中承载模型能力参数。
    #[serde(default)]
    pub model_options: Option<ModelOptionsConfig>,
    /// 显式 thinking 能力覆盖（用于自定义/未内置认知的模型）。
    #[serde(default)]
    pub thinking_capability: Option<ThinkingCapability>,
}

/// 模型能力选项（按模型粒度）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelOptionsConfig {
    /// 标准化 thinking 配置。
    #[serde(default)]
    pub thinking: Option<ThinkingConfig>,
}

// ─── Runtime Section (placeholder for future use) ────────────────────────

/// 运行时配置段。字段在功能实现时添加。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSection {
    /// LLM 连接超时时间（秒）。
    pub llm_connect_timeout_secs: Option<u64>,
    /// LLM 读取超时时间（秒）。
    pub llm_read_timeout_secs: Option<u64>,
    /// LLM 最大重试次数。
    pub llm_max_retries: Option<u32>,
    /// LLM 重试的指数退避基础延迟（毫秒）。
    pub llm_retry_base_delay_ms: Option<u64>,
    // ── Compact ───────────────────────────────────────────────────────
    /// 是否启用自动压缩。
    pub compact_auto_enabled: Option<bool>,
    /// 触发自动压缩的上下文占用百分比阈值（0–100）。
    pub compact_threshold_percent: Option<f32>,
    /// 压缩失败时的最大重试次数。
    pub compact_max_retry_attempts: Option<u8>,
    /// LLM 压缩输出的最大 token 数。
    pub compact_max_output_tokens: Option<usize>,
    /// 自动/反应式 compact 保留的最近完整 turn 数。
    pub compact_keep_recent_turns: Option<usize>,
    /// auto-compact LLM 熔断器触发阈值。
    pub compact_circuit_breaker_threshold: Option<u32>,
    /// auto-compact LLM 熔断器冷却时间（秒）。
    pub compact_circuit_breaker_cooldown_secs: Option<u64>,
    /// 是否启用预测性 compact。
    pub predictive_compact_enabled: Option<bool>,
    /// 预测下一轮 token 增长时的保底值。
    pub predictive_compact_baseline_growth_tokens: Option<usize>,
    /// 压缩后恢复的最近读取文件数量上限。
    pub post_compact_max_files: Option<usize>,
    /// 压缩后恢复文件的总 token 预算。
    pub post_compact_token_budget: Option<usize>,
    /// 单个恢复文件的最大 token 数。
    pub post_compact_max_tokens_per_file: Option<usize>,
    // ── Agent ─────────────────────────────────────────────────────────
    /// 子 agent 最大嵌套深度（root=0, child=1, grandchild=2）。
    pub agent_max_depth: Option<usize>,
    /// 单轮中允许同时执行的并行工具调用数上限。
    pub agent_tool_max_parallel_calls: Option<usize>,
    /// 是否允许在解析 API key 时执行 `!command`。
    pub allow_api_key_shell_command: Option<bool>,
    /// 工具审批模式：`manual`（默认）或 `yolo`。
    pub approval_mode: Option<String>,
    // ── Workspace ────────────────────────────────────────────────────
    /// 新建对话时是否默认无需选择项目目录。
    pub default_without_project: Option<bool>,
    /// 无项目对话的自定义默认工作目录（留空时回退 `~/.astrcode/workspace`）。
    pub default_workspace_dir: Option<String>,
    // ── Extensions ───────────────────────────────────────────────────
    /// 通用扩展启停覆盖。适用于内置扩展和磁盘扩展。
    ///
    /// 例：`{ "astrcode.memory": false, "my.ipc.extension": false }`
    pub extension_states: Option<BTreeMap<String, bool>>,
}

// ─── Config Overlay ──────────────────────────────────────────────────────

/// 项目级配置覆盖层。
///
/// 用于 `<workspace>/.astrcode/config.toml` 中的项目特定配置，
/// 在启动时通过 [`super::resolve::merge_overlay`] 合并进全局 `config.toml`。
/// 仅列出需要覆盖的字段；未出现的字段沿用全局值。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigOverlay {
    /// 覆盖激活的配置文件名。
    pub active_profile: Option<String>,
    /// 覆盖激活的模型标识。
    pub active_model: Option<String>,
    /// 整体替换 profiles 列表（非按 name 合并）。
    pub profiles: Option<Vec<Profile>>,
    /// 按字段合并 `runtime`（仅覆盖文件中出现的键）。
    #[serde(default)]
    pub runtime: Option<RuntimeSection>,
    /// 整体替换 `permissions` 段。
    #[serde(default)]
    pub permissions: Option<crate::permission::PermissionsSection>,
    /// 覆盖扩展专有配置。同 key 覆盖，异 key 保留。
    #[serde(default)]
    pub extensions: Option<BTreeMap<String, ExtensionRawConfig>>,
}

// ─── Selection Types ─────────────────────────────────────────────────────

/// 会话级模型覆写引用，显式绑定 `profile_name` 与 `model_id`。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionModelOverride {
    pub profile_name: String,
    pub model_id: String,
}

/// 解析 `"profile/model"` 形式的显式模型选择器，拒绝空 profile 或空 model。
pub fn parse_profile_model_spec(raw: &str) -> Option<(&str, &str)> {
    let (profile, model) = raw.split_once('/')?;
    let profile = profile.trim();
    let model = model.trim();
    (!profile.is_empty() && !model.is_empty()).then_some((profile, model))
}

/// 更新会话模型绑定时的目标语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionModelTarget {
    /// 清除会话级覆写，跟随全局默认模型。
    InheritDefault,
    /// 绑定到精确的 `(profile_name, model_id)`。
    Explicit(SessionModelOverride),
    /// 按偏好字符串解析（支持 `"profile/model"` 或无歧义的 `"model_id"`）。
    Preference(String),
}

impl SessionModelTarget {
    /// 从结构化请求字段构造会话模型目标（统一 HTTP / Host RPC 校验语义）。
    pub fn from_fields(
        inherit_default: bool,
        profile_name: Option<&str>,
        model_id: Option<&str>,
        model_preference: Option<&str>,
    ) -> Result<Self, &'static str> {
        fn trim_non_empty(v: Option<&str>) -> Option<&str> {
            v.map(str::trim).filter(|s| !s.is_empty())
        }
        let profile = trim_non_empty(profile_name);
        let model = trim_non_empty(model_id);
        let preference = trim_non_empty(model_preference);

        if inherit_default {
            if profile.is_some() || model.is_some() || preference.is_some() {
                return Err(
                    "inheritDefault cannot be combined with explicit model selection fields",
                );
            }
            return Ok(Self::InheritDefault);
        }

        match (profile, model, preference) {
            (Some(profile_name), Some(model_id), None) => {
                Ok(Self::Explicit(SessionModelOverride {
                    profile_name: profile_name.to_owned(),
                    model_id: model_id.to_owned(),
                }))
            },
            (None, None, Some(pref)) => Ok(Self::Preference(pref.to_owned())),
            (None, Some(model_id), None) => Ok(Self::Preference(model_id.to_owned())),
            _ => Err("specify profileName + modelId, modelId, or inheritDefault = true"),
        }
    }
}

/// 模型选择信息，描述当前选择的完整模型上下文。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSelection {
    /// 配置文件名称。
    pub profile_name: String,
    /// 模型标识。
    pub model: String,
    /// 提供者类型。
    pub provider_kind: String,
}

impl ModelSelection {
    /// 构造只有模型 ID 的选择信息，用于尚未携带完整 profile/provider 上下文的边界。
    pub fn simple(model: impl Into<String>) -> Self {
        Self {
            profile_name: String::new(),
            model: model.into(),
            provider_kind: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_wire_format_uses_documented_wire_names() {
        let cases = [
            (
                ProviderWireFormat::OpenAiChatCompletions,
                "\"openai_chat_completions\"",
            ),
            (ProviderWireFormat::OpenAiResponses, "\"openai_responses\""),
            (
                ProviderWireFormat::AnthropicMessages,
                "\"anthropic_messages\"",
            ),
        ];

        for (format, expected_json) in cases {
            assert_eq!(serde_json::to_string(&format).unwrap(), expected_json);
            assert_eq!(
                serde_json::from_str::<ProviderWireFormat>(expected_json).unwrap(),
                format
            );
        }
    }

    #[test]
    fn thinking_config_uses_documented_camel_case_contract() {
        let thinking: crate::llm::thinking::ThinkingConfig = serde_json::from_str(
            r#"
{
  "enabled": true,
  "effort": "high",
  "budgetTokens": 4096
}
"#,
        )
        .unwrap();
        assert!(thinking.enabled);
        assert_eq!(thinking.effort.as_deref(), Some("high"));
        assert_eq!(thinking.budget_tokens, Some(4096));

        let capability: crate::llm::thinking::ThinkingCapability = serde_json::from_str(
            r#"
{
  "wireMapping": "open_ai_chat",
  "allowedEffort": [],
  "budgetMin": 1024,
  "budgetMax": 64000,
  "canDisable": false
}
"#,
        )
        .unwrap();
        assert_eq!(
            capability.wire_mapping,
            crate::llm::thinking::ThinkingWireMapping::OpenAiChat
        );
        assert_eq!(capability.allowed_effort, Some(Vec::new()));
        assert_eq!(capability.budget_min, Some(1024));
        assert_eq!(capability.budget_max, Some(64_000));
        assert!(!capability.can_disable);

        assert!(
            serde_json::from_str::<crate::llm::thinking::ThinkingConfig>(
                r#"{"enabled":true,"budget_tokens":4096}"#
            )
            .is_err()
        );
    }
}
