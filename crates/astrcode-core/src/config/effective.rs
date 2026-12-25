//! 已解析的有效配置——所有默认值已填充，所有字段均为具体值。
//!
//! 仅包含已实际接入实现的字段。新功能在接入时将其配置添加到此处。

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

/// 顶层已解析配置。
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    /// 全局默认 LLM 提供者设置。
    pub llm: LlmSettings,
    /// 上下文窗口 / compact 设置。
    pub context: ContextSettings,
    /// Agent 行为限制（嵌套深度、并行工具调用数等）。
    pub agent: AgentSettings,
    /// 无项目工作区默认配置。
    pub workspace: WorkspaceSettings,
    /// 用户权限规则（Tool Gate DSL）。
    pub permissions: crate::permission::PermissionsSection,
    /// 全局本地沙箱配置。
    pub sandbox: crate::sandbox::SandboxSettings,
    /// 扩展加载设置。
    pub extensions: ExtensionSettings,
}

// ─── LLM Settings ────────────────────────────────────────────────────────

/// 已解析的 LLM 提供者配置。
///
/// 所有字段均为具体值（非 Option），由 [`crate::config::Config::into_effective()`]
/// 从原始配置解析并填充默认值后生成。
#[derive(Debug, Clone)]
pub struct LlmSettings {
    /// 提供者类型（如 "openai"）。
    pub provider_kind: String,
    /// Provider wire 协议格式。
    pub wire_format: super::raw::ProviderWireFormat,
    /// API key 的鉴权方式。
    pub auth_scheme: super::raw::ProviderAuthScheme,
    /// API 端点的基础 URL。
    pub base_url: String,
    /// API 密钥（已从环境变量解析）。
    pub api_key: String,
    /// 模型标识。
    pub model_id: String,
    /// 最大输出 token 数。
    pub max_tokens: u32,
    /// 上下文窗口大小限制（token 数）。
    pub context_limit: usize,
    /// 连接超时时间（秒）。
    pub connect_timeout_secs: u64,
    /// 读取超时时间（秒）。
    pub read_timeout_secs: u64,
    /// 最大重试次数。
    pub max_retries: u32,
    /// 重试的指数退避基础延迟（毫秒）。
    pub retry_base_delay_ms: u64,
    /// 当前 provider 是否支持 OpenAI `prompt_cache_key`。
    pub supports_prompt_cache_key: bool,
    /// 当前 provider 是否支持流式 usage 统计。
    pub supports_stream_usage: bool,
    /// 当前 provider 是否支持 strict tool use。
    pub supports_strict_tool_use: bool,
    /// 可选的 OpenAI prompt cache retention。
    pub prompt_cache_retention: Option<crate::llm::PromptCacheRetention>,
    /// 标准化 thinking 配置。
    pub thinking: crate::llm::thinking::ThinkingConfig,
    /// 当前模型已解析的 thinking 能力；None 表示不得发送 thinking 参数。
    pub thinking_capability: Option<crate::llm::thinking::ThinkingCapability>,
    /// 是否存在显式 thinking 配置；用于区分“模型默认值”和“明确关闭”。
    pub thinking_configured: bool,
}

impl LlmSettings {
    /// 返回未配置模型时的占位设置。
    ///
    /// 这让应用在首次启动或用户清空模型配置后仍能打开；真正发起模型调用时会因为
    /// endpoint/model 为空而失败，提示用户去设置页配置模型。
    pub fn unconfigured() -> Self {
        Self {
            provider_kind: "openai".into(),
            wire_format: super::raw::ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: super::raw::ProviderAuthScheme::Bearer,
            base_url: String::new(),
            api_key: String::new(),
            model_id: String::new(),
            max_tokens: 1024,
            context_limit: 4096,
            connect_timeout_secs: super::defaults::DEFAULT_LLM_CONNECT_TIMEOUT_SECS,
            read_timeout_secs: super::defaults::DEFAULT_LLM_READ_TIMEOUT_SECS,
            max_retries: 0,
            retry_base_delay_ms: super::defaults::DEFAULT_LLM_RETRY_BASE_DELAY_MS,
            supports_prompt_cache_key: false,
            supports_stream_usage: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking: crate::llm::thinking::ThinkingConfig::default(),
            thinking_capability: None,
            thinking_configured: false,
        }
    }
}

// ─── Context Settings ────────────────────────────────────────────────────

/// 已解析的上下文窗口 / compact 配置。
#[derive(Debug, Clone)]
pub struct ContextSettings {
    /// 是否启用自动压缩（当上下文占用达到阈值时自动触发）。
    pub auto_compact_enabled: bool,
    /// 是否启用预测性 compact。
    pub predictive_compact_enabled: bool,
    /// 触发自动压缩的上下文占用百分比阈值（0–100）。
    pub compact_threshold_percent: f32,
    /// 压缩失败时的最大重试次数。
    pub compact_max_retry_attempts: u8,
    /// LLM 压缩输出的最大 token 数。
    pub compact_max_output_tokens: usize,
    /// 自动/反应式 compact 保留的最近完整 turn 数。
    pub compact_keep_recent_turns: Option<usize>,
    /// 预测下一轮 token 增长时的保底值。
    pub predictive_compact_baseline_growth_tokens: usize,
    /// auto-compact LLM 熔断器触发阈值。
    pub compact_circuit_breaker_threshold: u32,
    /// auto-compact LLM 熔断器冷却时间（秒）。
    pub compact_circuit_breaker_cooldown_secs: u64,
    /// 压缩后恢复的最近读取文件数量上限。
    pub post_compact_max_files: usize,
    /// 压缩后恢复文件的总 token 预算。
    pub post_compact_token_budget: usize,
    /// 单个恢复文件的最大 token 数。
    pub post_compact_max_tokens_per_file: usize,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            auto_compact_enabled: super::defaults::DEFAULT_COMPACT_AUTO_ENABLED,
            predictive_compact_enabled: super::defaults::DEFAULT_PREDICTIVE_COMPACT_ENABLED,
            compact_threshold_percent: super::defaults::DEFAULT_COMPACT_THRESHOLD_PERCENT,
            compact_max_retry_attempts: super::defaults::DEFAULT_COMPACT_MAX_RETRY_ATTEMPTS,
            compact_max_output_tokens: super::defaults::DEFAULT_COMPACT_MAX_OUTPUT_TOKENS,
            compact_keep_recent_turns: super::defaults::DEFAULT_COMPACT_KEEP_RECENT_TURNS,
            predictive_compact_baseline_growth_tokens:
                super::defaults::DEFAULT_PREDICTIVE_COMPACT_BASELINE_GROWTH_TOKENS,
            compact_circuit_breaker_threshold:
                super::defaults::DEFAULT_COMPACT_CIRCUIT_BREAKER_THRESHOLD,
            compact_circuit_breaker_cooldown_secs:
                super::defaults::DEFAULT_COMPACT_CIRCUIT_BREAKER_COOLDOWN_SECS,
            post_compact_max_files: super::defaults::DEFAULT_POST_COMPACT_MAX_FILES,
            post_compact_token_budget: super::defaults::DEFAULT_POST_COMPACT_TOKEN_BUDGET,
            post_compact_max_tokens_per_file:
                super::defaults::DEFAULT_POST_COMPACT_MAX_TOKENS_PER_FILE,
        }
    }
}

// ─── Agent Settings ──────────────────────────────────────────────────────

/// 已解析的 Agent 行为限制配置。
#[derive(Debug, Clone)]
pub struct AgentSettings {
    /// 子 agent 最大嵌套深度（root=0, child=1, grandchild=2）。
    pub max_depth: usize,
    /// 单轮中允许同时执行的并行工具调用数上限。
    pub tool_max_parallel_calls: usize,
    /// 工具审批模式。
    pub approval_mode: crate::permission::ApprovalMode,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            max_depth: super::defaults::DEFAULT_AGENT_MAX_DEPTH,
            tool_max_parallel_calls: super::defaults::DEFAULT_AGENT_TOOL_MAX_PARALLEL_CALLS,
            approval_mode: crate::permission::ApprovalMode::default(),
        }
    }
}

// ─── Workspace Settings ──────────────────────────────────────────────────

/// 已解析的无项目工作区配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSettings {
    /// 新建对话是否默认直接创建无项目对话。
    pub default_without_project: bool,
    /// 用户显式配置的默认工作目录；`None` 表示使用内置托管目录。
    pub configured_default_workspace_dir: Option<String>,
    /// 当前生效的无项目默认工作目录路径。
    pub default_workspace_dir: PathBuf,
}

impl Default for WorkspaceSettings {
    fn default() -> Self {
        Self {
            default_without_project: super::defaults::DEFAULT_WITHOUT_PROJECT,
            configured_default_workspace_dir: None,
            default_workspace_dir: super::defaults::default_workspace_dir(),
        }
    }
}

// ─── Extension Settings ────────────────────────────────────────────────

/// 已校验的远程 S5R WebSocket 扩展连接配置。
///
/// `bearer_token` 与 `headers` 中的 `env:VAR_NAME` 在配置解析阶段只做语法校验，
/// 实际读取环境变量延迟到加载已启用扩展时执行，避免已禁用扩展因缺少环境变量阻塞启动。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExtensionSettings {
    /// 校验后的完整 WebSocket URL（不含 userinfo）。
    pub url: String,
    /// 可选 Bearer 令牌原文或 `env:VAR_NAME`。
    pub bearer_token: Option<String>,
    /// 附加握手请求头（值可为原文或 `env:VAR_NAME`）。
    pub headers: BTreeMap<String, String>,
    /// WebSocket 建连超时。
    pub connect_timeout: Duration,
}

impl RemoteExtensionSettings {
    /// 返回去除 query 与 fragment 的脱敏展示 URL，用于日志与错误上下文。
    pub fn display_url(&self) -> &str {
        self.url.split(['?', '#']).next().unwrap_or(&self.url)
    }

    /// 解析 `bearer_token` 与 `headers` 中的 `env:VAR_NAME` 引用，返回最终发送给握手请求的头集合。
    pub fn resolve_headers(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut resolved = BTreeMap::new();
        for (name, raw_value) in &self.headers {
            let value = resolve_remote_header_value(name, raw_value, lookup)?;
            resolved.insert(name.clone(), value);
        }
        if let Some(raw_token) = &self.bearer_token {
            let token = resolve_remote_header_value("Authorization", raw_token, lookup)?;
            resolved.insert("Authorization".to_owned(), format!("Bearer {token}"));
        }
        Ok(resolved)
    }
}

pub(crate) fn has_disallowed_header_control_chars(value: &str) -> bool {
    value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

fn resolve_remote_header_value(
    header_name: &str,
    raw: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let resolved = if let Some(var_name) = raw.trim().strip_prefix("env:") {
        let var = var_name.trim();
        let value = lookup(var)
            .filter(|val| !val.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "remote extension header '{header_name}' references missing or empty env var \
                     '{var}'"
                )
            })?;
        value.trim().to_owned()
    } else {
        raw.to_owned()
    };
    if has_disallowed_header_control_chars(&resolved) {
        return Err(format!(
            "remote extension header '{header_name}' resolved to a value containing control \
             characters"
        ));
    }
    Ok(resolved)
}

/// 已解析的扩展加载配置。
#[derive(Debug, Clone, Default)]
pub struct ExtensionSettings {
    /// 扩展启停覆盖。key 为扩展 id，value=false 表示禁用。
    pub extension_states: BTreeMap<String, bool>,
    /// 扩展专有配置。key 为扩展 id，value 为任意 JSON。
    ///
    /// 解析自 `Config::extensions`，所有默认值已填充。
    /// 扩展在 `start()` 时通过 `ExtensionStartContext::config` 获取本段。
    pub extension_configs: BTreeMap<String, serde_json::Value>,
    /// 全局配置的远程 S5R WebSocket 扩展，key 为权威 `extension_id`。
    pub remote_extensions: BTreeMap<String, RemoteExtensionSettings>,
}
