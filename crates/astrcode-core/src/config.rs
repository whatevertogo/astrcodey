//! astrcode 配置系统。
//!
//! # 架构
//!
//! 配置知识集中在本目录，按「磁盘配置 → 有效配置 → 运行时消费」分层：
//!
//! | 模块 | 类型 | 职责 |
//! |------|------|------|
//! | [`raw`] | `Config`, `ConfigOverlay`, `Profile`, `RuntimeSection` | 与 `config.toml` 字段一一对应的 serde 类型（字段多为 `Option`） |
//! | [`effective`] | `EffectiveConfig`, `LlmSettings`, … | 解析后的具体值，供 LLM / compact / 扩展加载使用 |
//! | [`resolve`] | `Config::effective_from`, `merge_overlay` | 纯配置解析与项目覆盖合并 |
//! | [`provider_catalog`] | `ProviderSpec`, `builtin_provider_catalog` | 内置厂商预设与模型 thinking 能力目录 |
//! | [`defaults`] | 常量与 serde 默认值函数 | 内置默认 profile、超时、compact 阈值等 |
//!
//! # 配置文件
//!
//! | 路径 | 格式 | 说明 |
//! |------|------|------|
//! | `~/.astrcode/config.toml` | [`Config`] | 全局主配置 |
//! | `<workspace>/.astrcode/config.toml` | [`ConfigOverlay`] | 项目覆盖（启动时合并进全局） |
//! | `~/.astrcode/mcp.json` | MCP 专用 JSON | MCP 服务器（**不**走 `extensions` 段） |
//! | `<workspace>/.astrcode/mcp.json` | 同上 | 项目 MCP（需 `ASTRCODE_ENABLE_PROJECT_MCP=1`） |
//!
//! 持久化由 [`ConfigStore`] trait 抽象；默认实现见 `astrcode-storage::FileConfigStore`。
//!
//! # 解析流程
//!
//! 1. 加载 `~/.astrcode/config.toml`（不存在则写入内置默认）。
//! 2. 若存在 `<startup_cwd>/.astrcode/config.toml`，[`merge_overlay`] 合并 [`ConfigOverlay`]。
//! 3. [`Config::effective_from()`] 解析主模型、API key、runtime、permissions、extensions。
//! 4. 解析失败时服务端回退到 `.last-known-good.toml` 或内置 dummy LLM（见
//!    `astrcode-server::bootstrap::config_resolve`）。
//!
//! # 新增字段
//!
//! 在以下三处同步添加：`raw.rs`（`Option` 字段）→ `effective.rs`（具体字段，若需）
//! → `resolve.rs`（`build_*` 映射）；项目覆盖若需支持，在 [`ConfigOverlay`] 与
//! [`merge_overlay`] 中补充。
//!
//! 用户可见说明见仓库根目录 [`docs/configuration.md`](../../../../docs/configuration.md)。

pub mod defaults;
pub mod effective;
pub mod provider_catalog;
pub mod raw;
pub mod resolve;

pub use effective::{
    AgentSettings, ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings,
    RemoteExtensionSettings, WorkspaceSettings,
};
pub use provider_catalog::{
    ProviderEndpointPreset, ProviderSpec, ProviderSpecCapabilities, builtin_provider_catalog,
    default_supports_prompt_cache_key, resolve_thinking_capability,
};
pub use raw::{
    Config, ConfigOverlay, ExtensionRawConfig, ModelConfig, ModelOptionsConfig, ModelSelection,
    Profile, ProviderAuthScheme, ProviderCapabilities, ProviderWireFormat, RemoteExtensionConfig,
    RuntimeSection, SessionModelOverride, SessionModelTarget, parse_profile_model_spec,
};
pub use resolve::{
    ModelLimitHints, ModelLimitSource, ResolveError, ResolvedModelLimits, merge_overlay,
    profile_has_resolvable_api_key, profile_has_resolvable_api_key_with_runtime,
    resolve_llm_settings_for_profile_model, resolve_model_limits,
    resolve_profile_connection_api_key,
};

pub use crate::sandbox::{SandboxSection, SandboxSettings};

/// 配置持久化 trait。
///
/// 实现类（如 `FileConfigStore`）负责 IO；`ConfigManager` 加载原始配置后调用
/// [`Config::into_effective()`] 解析。
#[async_trait::async_trait]
pub trait ConfigStore: Send + Sync {
    /// 加载完整配置。
    async fn load(&self) -> Result<Config, ConfigStoreError>;

    /// 保存配置（原子写入）。
    async fn save(&self, config: &Config) -> Result<(), ConfigStoreError>;

    /// 返回配置文件路径。
    fn path(&self) -> std::path::PathBuf;

    /// 加载项目级覆盖配置。
    async fn load_overlay(
        &self,
        working_dir: &str,
    ) -> Result<Option<ConfigOverlay>, ConfigStoreError>;

    /// 保存项目级覆盖配置。
    async fn save_overlay(
        &self,
        working_dir: &str,
        overlay: &ConfigOverlay,
    ) -> Result<(), ConfigStoreError>;
}

/// 配置操作产生的错误。
#[derive(Debug, thiserror::Error)]
pub enum ConfigStoreError {
    /// IO 错误。
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// 配置内容无效。
    #[error("Invalid config: {0}")]
    Invalid(String),
}
