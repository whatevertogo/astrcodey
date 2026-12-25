//! 配置解析：将原始 Config 转换为 EffectiveConfig。纯函数（`!command` API key 除外），无文件 IO。
//!
//! 本模块包含：
//! - [`Config::effective_from()`] / [`Config::into_effective()`]：将原始配置解析为有效配置
//! - [`merge_overlay()`]：合并项目级覆盖配置

use std::{
    collections::BTreeMap,
    io::Read as _,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use crate::{
    config::{
        defaults,
        effective::*,
        provider_catalog::{
            default_supports_prompt_cache_key, fallback_api_key_env_vars,
            resolve_thinking_capability,
        },
        raw::*,
    },
    llm::thinking::validate_thinking,
    permission::ApprovalMode,
};

/// 环境变量查找函数。注入式解析让纯函数可测，测试无需修改进程环境。
type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn process_env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// 配置解析过程中可能发生的错误。
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// 找不到指定的配置文件。
    #[error("Profile not found: {0}")]
    ProfileNotFound(String),
    /// 在指定配置文件中找不到模型。
    #[error("Model not found in profile '{profile}': {model}")]
    ModelNotFound { profile: String, model: String },
    /// 缺少必需的配置字段。
    #[error("Missing field: {0}")]
    MissingField(String),
    /// 缺少必需的环境变量。
    #[error("Missing environment variable: {0}")]
    MissingEnvVar(String),
    /// shell 命令执行失败（用于动态获取 API key）。
    #[error("API key command failed: {0}")]
    ApiKeyCommandFailed(String),
    /// 配置策略禁止执行 API key shell 命令。
    #[error("API key shell command is disabled by runtime config")]
    ApiKeyCommandDisabled,
    /// 配置字段的值非法。
    #[error("Invalid value for '{field}': '{value}' ({expected})")]
    InvalidFieldValue {
        field: &'static str,
        value: String,
        expected: &'static str,
    },
}

const API_KEY_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const API_KEY_COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(20);
const API_KEY_COMMAND_MAX_OUTPUT_BYTES: u64 = 64 * 1024;

fn known_env_keys_for_profile(profile: &Profile) -> &'static [&'static str] {
    fallback_api_key_env_vars(
        &profile.name,
        &profile.provider_kind,
        &profile.base_url,
        profile.wire_format,
    )
}

fn read_bounded_pipe(pipe: Option<impl std::io::Read>, max_bytes: u64) -> Vec<u8> {
    let Some(mut pipe) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.by_ref().take(max_bytes).read_to_end(&mut buf);
    // Drain any excess output so the child process cannot block on a full pipe buffer.
    let _ = std::io::copy(&mut pipe, &mut std::io::sink());
    buf
}

fn resolve_shell_command(raw_command: &str) -> Result<String, ResolveError> {
    resolve_shell_command_with_timeout(raw_command, API_KEY_COMMAND_TIMEOUT)
}

fn resolve_shell_command_with_timeout(
    raw_command: &str,
    timeout: Duration,
) -> Result<String, ResolveError> {
    if raw_command.trim().is_empty() {
        return Err(ResolveError::ApiKeyCommandFailed(
            "empty API key shell command".into(),
        ));
    }

    let mut command = if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", raw_command]);
        cmd
    } else {
        let mut cmd = Command::new("sh");
        cmd.args(["-lc", raw_command]);
        cmd
    };

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ResolveError::ApiKeyCommandFailed(e.to_string()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        read_bounded_pipe(stdout_pipe, API_KEY_COMMAND_MAX_OUTPUT_BYTES)
    });
    let stderr_thread = std::thread::spawn(move || {
        read_bounded_pipe(stderr_pipe, API_KEY_COMMAND_MAX_OUTPUT_BYTES)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ResolveError::ApiKeyCommandFailed(format!(
                        "command timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(API_KEY_COMMAND_POLL_INTERVAL));
            },
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ResolveError::ApiKeyCommandFailed(e.to_string()));
            },
        }
    };

    let stdout_bytes = stdout_thread
        .join()
        .map_err(|_| ResolveError::ApiKeyCommandFailed("failed to read command stdout".into()))?;
    let stderr_bytes = stderr_thread
        .join()
        .map_err(|_| ResolveError::ApiKeyCommandFailed("failed to read command stderr".into()))?;

    if !status.success() {
        return Err(ResolveError::ApiKeyCommandFailed(format!(
            "exit_code={:?} stderr={}",
            status.code(),
            String::from_utf8_lossy(&stderr_bytes).trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let key = stdout.trim().to_string();
    if key.is_empty() {
        return Err(ResolveError::ApiKeyCommandFailed(
            "command returned empty stdout".into(),
        ));
    }
    Ok(key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiKeyInputKind {
    EnvRef,
    ShellCommand,
    EnvVarLike,
    PlainText,
}

fn classify_api_key_input(raw: &str) -> Option<(ApiKeyInputKind, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(var) = trimmed.strip_prefix("env:") {
        return Some((ApiKeyInputKind::EnvRef, var));
    }
    if let Some(command) = trimmed.strip_prefix('!') {
        return Some((ApiKeyInputKind::ShellCommand, command.trim()));
    }
    if trimmed.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return Some((ApiKeyInputKind::EnvVarLike, trimmed));
    }
    Some((ApiKeyInputKind::PlainText, trimmed))
}

fn resolve_profile_api_key(
    profile: &Profile,
    allow_shell_command: bool,
    env: EnvLookup<'_>,
) -> Result<String, ResolveError> {
    // 1) explicit api_key in config
    if let Some(raw) = profile.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
        return resolve_api_key_with_policy(raw, allow_shell_command, env);
    }

    // 2) fallback to known env keys (pi-mono style)
    for key in known_env_keys_for_profile(profile) {
        if let Some(val) = env(key)
            && !val.trim().is_empty()
        {
            return Ok(val);
        }
    }

    Err(ResolveError::MissingField("api_key".into()))
}

fn resolve_profile_api_key_with_auth(
    profile: &Profile,
    allow_shell_command: bool,
    env: EnvLookup<'_>,
) -> Result<String, ResolveError> {
    match resolve_profile_api_key(profile, allow_shell_command, env) {
        Ok(key) => Ok(key),
        Err(ResolveError::MissingField(_)) if profile.auth_scheme == ProviderAuthScheme::None => {
            Ok(String::new())
        },
        Err(err) => Err(err),
    }
}

/// 解析指定 profile 的连接 API 密钥（无需模型条目前提，供拉取远端 `/models` 等接口复用）。
pub fn resolve_profile_connection_api_key(
    profile: &Profile,
    runtime: &RuntimeSection,
) -> Result<String, ResolveError> {
    resolve_profile_api_key_with_auth(
        profile,
        runtime.allow_api_key_shell_command.unwrap_or(false),
        &process_env_lookup,
    )
}

/// 从远端 `/models` 发现的可选模型限制提示。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelLimitHints {
    pub context_limit: Option<usize>,
    pub max_tokens: Option<u32>,
}

impl ModelLimitHints {
    pub const fn is_empty(&self) -> bool {
        self.context_limit.is_none() && self.max_tokens.is_none()
    }
}

/// 单项模型限制最终生效值的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelLimitSource {
    /// 用户在配置中显式覆盖。
    Explicit,
    /// 从上游 `/models` 端点自动读取。
    Remote,
    /// 全局兜底默认值。
    Default,
}

/// 模型最终生效的上下文窗口、最大输出及其来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedModelLimits {
    pub context_limit: usize,
    pub context_limit_source: ModelLimitSource,
    pub max_tokens: u32,
    pub max_tokens_source: ModelLimitSource,
}

/// 按统一优先级解析模型最终生效的上下文与输出上限：
/// `显式配置 > 远端 /models 自动读取 > 全局兜底默认值`。
pub fn resolve_model_limits(
    model: &ModelConfig,
    remote_hints: Option<ModelLimitHints>,
) -> ResolvedModelLimits {
    fn pick<T: Copy + PartialOrd + From<u8>>(
        explicit: Option<T>,
        remote: Option<T>,
        default: T,
    ) -> (T, ModelLimitSource) {
        if let Some(value) = explicit.filter(|&v| v > T::from(0)) {
            (value, ModelLimitSource::Explicit)
        } else if let Some(value) = remote.filter(|&v| v > T::from(0)) {
            (value, ModelLimitSource::Remote)
        } else {
            (default, ModelLimitSource::Default)
        }
    }

    let (context_limit, context_limit_source) = pick(
        model.context_limit,
        remote_hints.and_then(|hints| hints.context_limit),
        defaults::DEFAULT_LLM_CONTEXT_LIMIT,
    );
    let (max_tokens, max_tokens_source) = pick(
        model.max_tokens,
        remote_hints.and_then(|hints| hints.max_tokens),
        defaults::DEFAULT_LLM_MAX_TOKENS,
    );

    ResolvedModelLimits {
        context_limit,
        context_limit_source,
        max_tokens,
        max_tokens_source,
    }
}

/// 按进程环境变量与可选远端 `/models` 限制提示解析单个 `(profile, model)` 对的完整
/// [`LlmSettings`]。
pub fn resolve_llm_settings_for_profile_model(
    profiles: &[Profile],
    profile_name: &str,
    model_name: &str,
    runtime: &RuntimeSection,
    remote_hints: Option<ModelLimitHints>,
) -> Result<LlmSettings, ResolveError> {
    resolve_llm_settings_with_hints(
        profiles,
        profile_name,
        model_name,
        runtime,
        remote_hints,
        &process_env_lookup,
    )
}

/// 解析单个 profile + model 对为 [`LlmSettings`]。
fn resolve_llm_settings_with_hints(
    profiles: &[Profile],
    profile_name: &str,
    model_name: &str,
    runtime: &RuntimeSection,
    remote_hints: Option<ModelLimitHints>,
    env: EnvLookup<'_>,
) -> Result<LlmSettings, ResolveError> {
    if profile_name.is_empty() && model_name.is_empty() {
        return Ok(LlmSettings::unconfigured());
    }

    let profile = profiles
        .iter()
        .find(|p| p.name == profile_name)
        .ok_or_else(|| ResolveError::ProfileNotFound(profile_name.into()))?;

    let model = profile
        .models
        .iter()
        .find(|m| m.id == model_name)
        .ok_or_else(|| ResolveError::ModelNotFound {
            profile: profile.name.clone(),
            model: model_name.into(),
        })?;

    let api_key = resolve_profile_api_key_with_auth(
        profile,
        runtime.allow_api_key_shell_command.unwrap_or(false),
        env,
    )?;

    let options = model.model_options.as_ref();
    let thinking_configured = options.is_some_and(|options| options.thinking.is_some());

    // Resolve thinking config from the single `modelOptions.thinking` source
    let thinking = options
        .and_then(|options| options.thinking.clone())
        .unwrap_or_default()
        .normalized();

    // Resolve thinking capability: explicit override > built-in lookup
    let capability = model.thinking_capability.clone().or_else(|| {
        resolve_thinking_capability(&profile.provider_kind, profile.wire_format, &model.id)
    });

    // Log validation issues for non-trivial mismatches
    if thinking_configured {
        if let Some(ref cap) = capability {
            let issues = validate_thinking(&thinking, cap);
            for issue in &issues {
                tracing::warn!(
                    model = %model.id,
                    issue = %issue,
                    "thinking config validation"
                );
            }
        } else {
            tracing::warn!(
                model = %model.id,
                "thinking is configured but the model has no declared thinking capability"
            );
        }
    }

    let resolved_limits = resolve_model_limits(model, remote_hints);

    Ok(LlmSettings {
        provider_kind: profile.provider_kind.clone(),
        wire_format: profile.wire_format,
        auth_scheme: profile.auth_scheme,
        base_url: profile.base_url.clone(),
        api_key,
        model_id: model_name.into(),
        max_tokens: resolved_limits.max_tokens,
        context_limit: resolved_limits.context_limit,
        connect_timeout_secs: runtime
            .llm_connect_timeout_secs
            .unwrap_or(defaults::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
        read_timeout_secs: runtime
            .llm_read_timeout_secs
            .unwrap_or(defaults::DEFAULT_LLM_READ_TIMEOUT_SECS),
        max_retries: runtime
            .llm_max_retries
            .unwrap_or(defaults::DEFAULT_LLM_MAX_RETRIES),
        retry_base_delay_ms: runtime
            .llm_retry_base_delay_ms
            .unwrap_or(defaults::DEFAULT_LLM_RETRY_BASE_DELAY_MS),
        supports_prompt_cache_key: profile
            .capabilities
            .supports_prompt_cache_key
            .unwrap_or_else(|| {
                default_supports_prompt_cache_key(&profile.base_url, profile.wire_format)
            }),
        supports_stream_usage: profile.capabilities.supports_stream_usage.unwrap_or(false),
        supports_strict_tool_use: profile
            .capabilities
            .supports_strict_tool_use
            .unwrap_or(false),
        prompt_cache_retention: profile.capabilities.prompt_cache_retention,
        thinking,
        thinking_capability: capability,
        thinking_configured,
    })
}

impl Config {
    /// 将原始配置解析为 [`EffectiveConfig`]（借用版本，不消耗 [`Config`]）。
    ///
    /// 解析流程：
    /// 1. 根据 `active_profile` 查找对应的配置文件
    /// 2. 根据 `active_model` 查找对应的模型配置
    /// 3. 解析 API 密钥（支持 `env:` 前缀和环境变量名）
    /// 4. 合并运行时配置段的超时/重试参数与默认值
    pub fn effective_from(&self) -> Result<EffectiveConfig, ResolveError> {
        self.effective_from_with_limits(None)
    }

    /// 将原始配置与主模型的可选远端 `/models` 限制提示解析为 [`EffectiveConfig`]。
    pub fn effective_from_with_limits(
        &self,
        remote_hints: Option<ModelLimitHints>,
    ) -> Result<EffectiveConfig, ResolveError> {
        self.effective_from_with_limits_and_env(remote_hints, &process_env_lookup)
    }

    fn effective_from_with_limits_and_env(
        &self,
        remote_hints: Option<ModelLimitHints>,
        env: EnvLookup<'_>,
    ) -> Result<EffectiveConfig, ResolveError> {
        let llm = resolve_llm_settings_with_hints(
            &self.profiles,
            &self.active_profile,
            &self.active_model,
            &self.runtime,
            remote_hints,
            env,
        )?;
        let agent = build_agent_settings(&self.runtime)?;
        let workspace = build_workspace_settings(&self.runtime)?;
        let sandbox = build_sandbox_settings(self.sandbox.as_ref())?;
        let extensions = build_extension_settings(
            &self.runtime,
            self.extensions.as_ref(),
            self.remote_extensions.as_ref(),
        )?;

        Ok(EffectiveConfig {
            llm,
            context: build_context_settings(&self.runtime),
            agent,
            workspace,
            permissions: self.permissions.clone().unwrap_or_default(),
            sandbox,
            extensions,
        })
    }

    /// 消耗 [`Config`] 并解析为 [`EffectiveConfig`]。
    pub fn into_effective(self) -> Result<EffectiveConfig, ResolveError> {
        self.effective_from()
    }
}

/// 解析 API 密钥：支持 `env:VAR` 前缀和环境变量名。
///
/// 解析规则：
/// - `env:VAR_NAME` 前缀：从环境变量 `VAR_NAME` 读取，不存在则报错
/// - `!command` 前缀：执行 shell 命令，使用 stdout 作为 key（trim 后不能为空）
/// - 全大写加下划线的字符串：尝试作为环境变量名，不存在时 emit warning 后使用原始值
/// - 其他字符串：直接作为密钥使用
///
/// 空字符串在此函数被调用前已由调用方（`into_effective`）拦截。
fn resolve_api_key_with_policy(
    raw: &str,
    allow_shell_command: bool,
    env: EnvLookup<'_>,
) -> Result<String, ResolveError> {
    let Some((kind, value)) = classify_api_key_input(raw) else {
        return Ok(String::new());
    };
    match kind {
        ApiKeyInputKind::EnvRef => {
            let var = value.trim();
            if var.is_empty() {
                return Err(ResolveError::MissingEnvVar(String::new()));
            }
            env(var)
                .filter(|val| !val.trim().is_empty())
                .ok_or_else(|| ResolveError::MissingEnvVar(var.into()))
        },
        ApiKeyInputKind::ShellCommand => {
            if !allow_shell_command {
                return Err(ResolveError::ApiKeyCommandDisabled);
            }
            resolve_shell_command(value)
        },
        ApiKeyInputKind::EnvVarLike => match env(value) {
            Some(val) if !val.trim().is_empty() => Ok(val),
            Some(_) => Err(ResolveError::MissingEnvVar(value.into())),
            None => {
                tracing::warn!(
                    key = value,
                    "Config value looks like an env var name but the variable is not set; using \
                     the raw value as API key. Use 'env:{value}' prefix for explicit env var \
                     reference."
                );
                Ok(value.into())
            },
        },
        ApiKeyInputKind::PlainText => Ok(value.into()),
    }
}

/// 用于 UI 展示：profile 是否"看起来"能解析出 API key（按默认策略，禁用 `!command`）。
///
/// 若需结合 `runtime.allow_api_key_shell_command` 策略判断，请使用
/// [`profile_has_resolvable_api_key_with_runtime`]。
/// 注意：此函数不会执行 `!command`，只做静态判断和 env var presence 检测。
pub fn profile_has_resolvable_api_key(profile: &Profile) -> bool {
    profile_has_resolvable_api_key_inner(profile, false, &process_env_lookup)
}

/// 用于 UI 展示：结合 `runtime` 策略判断 profile 是否"看起来"能解析出 API key。
///
/// 注意：此函数不会执行 `!command`，只做静态判断和 env var presence 检测。
pub fn profile_has_resolvable_api_key_with_runtime(
    profile: &Profile,
    runtime: &RuntimeSection,
) -> bool {
    profile_has_resolvable_api_key_inner(
        profile,
        runtime.allow_api_key_shell_command.unwrap_or(false),
        &process_env_lookup,
    )
}

fn profile_has_resolvable_api_key_inner(
    profile: &Profile,
    allow_shell_command: bool,
    env: EnvLookup<'_>,
) -> bool {
    if let Some(raw) = profile.api_key.as_deref()
        && let Some((kind, value)) = classify_api_key_input(raw)
    {
        return match kind {
            ApiKeyInputKind::EnvRef => {
                let var = value.trim();
                !var.is_empty() && env(var).is_some_and(|v| !v.trim().is_empty())
            },
            ApiKeyInputKind::ShellCommand => allow_shell_command && !value.is_empty(),
            ApiKeyInputKind::EnvVarLike => match env(value) {
                Some(v) => !v.trim().is_empty(),
                None => true,
            },
            ApiKeyInputKind::PlainText => true,
        };
    }

    if profile.auth_scheme == ProviderAuthScheme::None {
        return true;
    }

    known_env_keys_for_profile(profile)
        .iter()
        .any(|k| env(k).is_some_and(|v| !v.trim().is_empty()))
}

fn build_context_settings(runtime: &RuntimeSection) -> ContextSettings {
    ContextSettings {
        auto_compact_enabled: runtime
            .compact_auto_enabled
            .unwrap_or(defaults::DEFAULT_COMPACT_AUTO_ENABLED),
        predictive_compact_enabled: runtime
            .predictive_compact_enabled
            .unwrap_or(defaults::DEFAULT_PREDICTIVE_COMPACT_ENABLED),
        compact_threshold_percent: runtime
            .compact_threshold_percent
            .unwrap_or(defaults::DEFAULT_COMPACT_THRESHOLD_PERCENT),
        compact_max_retry_attempts: runtime
            .compact_max_retry_attempts
            .unwrap_or(defaults::DEFAULT_COMPACT_MAX_RETRY_ATTEMPTS),
        compact_max_output_tokens: runtime
            .compact_max_output_tokens
            .unwrap_or(defaults::DEFAULT_COMPACT_MAX_OUTPUT_TOKENS),
        compact_keep_recent_turns: runtime
            .compact_keep_recent_turns
            .or(defaults::DEFAULT_COMPACT_KEEP_RECENT_TURNS),
        predictive_compact_baseline_growth_tokens: runtime
            .predictive_compact_baseline_growth_tokens
            .unwrap_or(defaults::DEFAULT_PREDICTIVE_COMPACT_BASELINE_GROWTH_TOKENS),
        compact_circuit_breaker_threshold: runtime
            .compact_circuit_breaker_threshold
            .unwrap_or(defaults::DEFAULT_COMPACT_CIRCUIT_BREAKER_THRESHOLD),
        compact_circuit_breaker_cooldown_secs: runtime
            .compact_circuit_breaker_cooldown_secs
            .unwrap_or(defaults::DEFAULT_COMPACT_CIRCUIT_BREAKER_COOLDOWN_SECS),
        post_compact_max_files: runtime
            .post_compact_max_files
            .unwrap_or(defaults::DEFAULT_POST_COMPACT_MAX_FILES),
        post_compact_token_budget: runtime
            .post_compact_token_budget
            .unwrap_or(defaults::DEFAULT_POST_COMPACT_TOKEN_BUDGET),
        post_compact_max_tokens_per_file: runtime
            .post_compact_max_tokens_per_file
            .unwrap_or(defaults::DEFAULT_POST_COMPACT_MAX_TOKENS_PER_FILE),
    }
}

fn build_agent_settings(runtime: &RuntimeSection) -> Result<AgentSettings, ResolveError> {
    let approval_mode = match runtime.approval_mode.as_deref() {
        None => ApprovalMode::default(),
        Some(raw) => ApprovalMode::parse(raw).ok_or_else(|| ResolveError::InvalidFieldValue {
            field: "runtime.approvalMode",
            value: raw.to_owned(),
            expected: "expected 'manual' or 'yolo'",
        })?,
    };
    Ok(AgentSettings {
        max_depth: runtime
            .agent_max_depth
            .unwrap_or(defaults::DEFAULT_AGENT_MAX_DEPTH),
        tool_max_parallel_calls: runtime
            .agent_tool_max_parallel_calls
            .unwrap_or(defaults::DEFAULT_AGENT_TOOL_MAX_PARALLEL_CALLS),
        approval_mode,
    })
}

fn build_workspace_settings(runtime: &RuntimeSection) -> Result<WorkspaceSettings, ResolveError> {
    let default_without_project = runtime
        .default_without_project
        .unwrap_or(defaults::DEFAULT_WITHOUT_PROJECT);
    let configured_default_workspace_dir = runtime
        .default_workspace_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);

    let default_workspace_dir = match configured_default_workspace_dir.as_deref() {
        Some(raw) => {
            if raw.contains('\0') {
                return Err(ResolveError::InvalidFieldValue {
                    field: "runtime.defaultWorkspaceDir",
                    value: raw.to_owned(),
                    expected: "path without NUL bytes",
                });
            }
            let expanded = crate::hostpaths::expand_home_dir(raw);
            if !expanded.is_absolute() {
                return Err(ResolveError::InvalidFieldValue {
                    field: "runtime.defaultWorkspaceDir",
                    value: raw.to_owned(),
                    expected: "an absolute path or `~`-prefixed path",
                });
            }
            expanded
        },
        None => defaults::default_workspace_dir(),
    };

    Ok(WorkspaceSettings {
        default_without_project,
        configured_default_workspace_dir,
        default_workspace_dir,
    })
}

fn build_sandbox_settings(
    section: Option<&crate::sandbox::SandboxSection>,
) -> Result<crate::sandbox::SandboxSettings, ResolveError> {
    let mut settings = crate::sandbox::SandboxSettings::default();
    let Some(section) = section else {
        return Ok(settings);
    };
    if let Some(mode) = section.mode {
        settings.mode = mode;
    }
    if let Some(network) = section.network {
        settings.network = network;
    }
    if let Some(escalation) = section.escalation {
        settings.escalation = escalation;
    }
    if let Some(fail_closed) = section.fail_closed {
        settings.fail_closed = fail_closed;
    }
    if let Some(roots) = &section.writable_roots {
        let mut parsed = Vec::with_capacity(roots.len());
        for raw in roots {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return Err(ResolveError::InvalidFieldValue {
                    field: "sandbox.writableRoots",
                    value: raw.clone(),
                    expected: "non-empty absolute or `~`-prefixed path without NUL bytes",
                });
            }
            let expanded = crate::hostpaths::expand_home_dir(trimmed);
            if !expanded.is_absolute() {
                return Err(ResolveError::InvalidFieldValue {
                    field: "sandbox.writableRoots",
                    value: raw.clone(),
                    expected: "an absolute path or `~`-prefixed path",
                });
            }
            parsed.push(expanded);
        }
        settings.writable_roots = parsed;
    }
    if let Some(subpaths) = &section.protected_subpaths {
        let mut parsed = Vec::with_capacity(subpaths.len());
        for raw in subpaths {
            let trimmed = raw.trim();
            if trimmed.contains('\0')
                || crate::hostpaths::validate_relative_path_components(std::path::Path::new(
                    trimmed,
                ))
                .is_err()
            {
                return Err(ResolveError::InvalidFieldValue {
                    field: "sandbox.protectedSubpaths",
                    value: raw.clone(),
                    expected: "non-empty relative path without `..` or NUL bytes",
                });
            }
            parsed.push(trimmed.to_owned());
        }
        settings.protected_subpaths = parsed;
    }
    if let Some(denied) = &section.denied_read_paths {
        let mut parsed = Vec::with_capacity(denied.len());
        for raw in denied {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return Err(ResolveError::InvalidFieldValue {
                    field: "sandbox.deniedReadPaths",
                    value: raw.clone(),
                    expected: "non-empty absolute or `~`-prefixed path without NUL bytes",
                });
            }
            let expanded = crate::hostpaths::expand_home_dir(trimmed);
            if !expanded.is_absolute() {
                return Err(ResolveError::InvalidFieldValue {
                    field: "sandbox.deniedReadPaths",
                    value: raw.clone(),
                    expected: "an absolute path or `~`-prefixed path",
                });
            }
            parsed.push(expanded);
        }
        settings.denied_read_paths = parsed;
    }
    Ok(settings)
}

fn build_extension_settings(
    runtime: &RuntimeSection,
    extensions: Option<&BTreeMap<String, ExtensionRawConfig>>,
    remote_extensions: Option<&BTreeMap<String, RemoteExtensionConfig>>,
) -> Result<ExtensionSettings, ResolveError> {
    let mut resolved_remote = BTreeMap::new();
    if let Some(entries) = remote_extensions {
        for (extension_id, raw) in entries {
            let settings = build_remote_extension_settings(extension_id, raw)?;
            resolved_remote.insert(extension_id.clone(), settings);
        }
    }
    Ok(ExtensionSettings {
        extension_states: runtime.extension_states.clone().unwrap_or_default(),
        extension_configs: extensions.cloned().unwrap_or_default(),
        remote_extensions: resolved_remote,
    })
}

fn build_remote_extension_settings(
    extension_id: &str,
    raw: &RemoteExtensionConfig,
) -> Result<RemoteExtensionSettings, ResolveError> {
    if !crate::types::is_valid_extension_id(extension_id) {
        return Err(ResolveError::InvalidFieldValue {
            field: "remoteExtensions.<id>",
            value: extension_id.to_owned(),
            expected: "ASCII alphanumeric start with only ASCII alphanumeric, '.', '-', or '_'",
        });
    }

    let allow_insecure_ws = raw.allow_insecure_ws.unwrap_or(false);
    let url = validate_remote_ws_url(&raw.url, allow_insecure_ws)?;

    let connect_timeout_secs = raw
        .connect_timeout_secs
        .unwrap_or(defaults::DEFAULT_REMOTE_EXTENSION_CONNECT_TIMEOUT_SECS);
    if !(1..=defaults::MAX_REMOTE_EXTENSION_CONNECT_TIMEOUT_SECS).contains(&connect_timeout_secs) {
        return Err(ResolveError::InvalidFieldValue {
            field: "remoteExtensions.connectTimeoutSecs",
            value: connect_timeout_secs.to_string(),
            expected: "an integer between 1 and 120",
        });
    }

    let bearer_token = match raw.bearer_token.as_deref() {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(ResolveError::InvalidFieldValue {
                    field: "remoteExtensions.bearerToken",
                    value: String::new(),
                    expected: "non-empty token or env:VAR_NAME",
                });
            }
            validate_remote_header_value("remoteExtensions.bearerToken", trimmed)?;
            Some(trimmed.to_owned())
        },
        None => None,
    };

    let mut seen_lower_names = std::collections::HashSet::with_capacity(raw.headers.len());
    let mut headers = BTreeMap::new();
    for (name, value) in &raw.headers {
        if !is_valid_http_header_name(name) {
            return Err(ResolveError::InvalidFieldValue {
                field: "remoteExtensions.headers",
                value: name.clone(),
                expected: "valid HTTP header name",
            });
        }
        let lower = name.to_ascii_lowercase();
        if !seen_lower_names.insert(lower.clone()) {
            return Err(ResolveError::InvalidFieldValue {
                field: "remoteExtensions.headers",
                value: name.clone(),
                expected: "unique header names (case-insensitive)",
            });
        }
        if is_reserved_ws_handshake_header(&lower) {
            return Err(ResolveError::InvalidFieldValue {
                field: "remoteExtensions.headers",
                value: name.clone(),
                expected: "non-reserved HTTP header (cannot override Host, Upgrade, Connection, \
                           or Sec-WebSocket-*)",
            });
        }
        if lower == "authorization" && bearer_token.is_some() {
            return Err(ResolveError::InvalidFieldValue {
                field: "remoteExtensions.headers",
                value: name.clone(),
                expected: "Authorization header cannot be combined with bearerToken",
            });
        }
        validate_remote_header_value("remoteExtensions.headers", value)?;
        headers.insert(name.clone(), value.clone());
    }

    Ok(RemoteExtensionSettings {
        url,
        bearer_token,
        headers,
        connect_timeout: Duration::from_secs(connect_timeout_secs),
    })
}

fn validate_remote_ws_url(raw: &str, allow_insecure_ws: bool) -> Result<String, ResolveError> {
    let trimmed = raw.trim();
    let display = strip_url_userinfo(&strip_url_query_fragment(trimmed));
    let invalid = |expected: &'static str| ResolveError::InvalidFieldValue {
        field: "remoteExtensions.url",
        value: display.clone(),
        expected,
    };
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\')
    {
        return Err(invalid("a valid ws:// or wss:// URL without whitespace"));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(invalid("a valid ws:// or wss:// URL"));
    };
    let is_ws = scheme.eq_ignore_ascii_case("ws");
    let is_wss = scheme.eq_ignore_ascii_case("wss");
    if !is_ws && !is_wss {
        return Err(invalid("ws:// or wss:// scheme"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(invalid("URL must include a non-empty host"));
    }
    if authority.contains('@') {
        return Err(invalid(
            "URL must not embed credentials; use bearerToken or headers instead",
        ));
    }
    let is_loopback = parse_ws_authority_loopback(authority)
        .ok_or_else(|| invalid("a valid host[:port] in ws:// or wss:// URL"))?;
    if is_ws && !is_loopback && !allow_insecure_ws {
        return Err(invalid(
            "wss:// for non-loopback hosts, or set allowInsecureWs = true explicitly",
        ));
    }
    let normalized_scheme = if is_wss { "wss" } else { "ws" };
    Ok(format!("{normalized_scheme}://{rest}"))
}

fn parse_ws_authority_loopback(authority: &str) -> Option<bool> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (ip_str, rest) = bracketed.split_once(']')?;
        let ip: std::net::Ipv6Addr = ip_str.parse().ok()?;
        if let Some(port) = rest.strip_prefix(':') {
            parse_nonzero_port(port)?;
        } else if !rest.is_empty() {
            return None;
        }
        return Some(ip.is_loopback());
    }
    let (host, port_suffix) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.is_empty() || host.bytes().any(|b| matches!(b, b'[' | b']')) {
        return None;
    }
    if let Some(port) = port_suffix {
        parse_nonzero_port(port)?;
    }
    if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.") {
        return Some(true);
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return Some(ip.is_loopback());
    }
    Some(false)
}

fn parse_nonzero_port(port: &str) -> Option<u16> {
    let port_num: u16 = port.parse().ok()?;
    (port_num > 0).then_some(port_num)
}

fn strip_url_query_fragment(raw: &str) -> String {
    raw.split(['?', '#']).next().unwrap_or("").to_owned()
}

fn strip_url_userinfo(display_url: &str) -> String {
    let Some((scheme, rest)) = display_url.split_once("://") else {
        return display_url.to_owned();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host_port}{path}")
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_reserved_ws_handshake_header(lower_name: &str) -> bool {
    matches!(lower_name, "host" | "upgrade" | "connection")
        || lower_name.starts_with("sec-websocket-")
}

fn validate_remote_header_value(field: &'static str, raw: &str) -> Result<(), ResolveError> {
    if has_disallowed_header_control_chars(raw) {
        return Err(ResolveError::InvalidFieldValue {
            field,
            value: "<redacted>".to_owned(),
            expected: "value without control characters or CRLF",
        });
    }
    if let Some(var) = raw.trim().strip_prefix("env:")
        && (var.is_empty()
            || var
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control()))
    {
        return Err(ResolveError::InvalidFieldValue {
            field,
            value: raw.trim().to_owned(),
            expected: "env:VAR_NAME with a non-empty variable name",
        });
    }
    Ok(())
}

/// 将项目级覆盖配置合并到基础配置中。
///
/// - 标量字段（`activeProfile` 等）：覆盖层有值则替换。
/// - `profiles`：有值则整体替换全局列表。
/// - `runtime`：按字段合并（仅覆盖出现的键）。
/// - `permissions`：有值则整体替换。
/// - `extensions`：同扩展 id 合并；双方均为 JSON 对象时按 key 合并，否则覆盖层整段替换。
pub fn merge_overlay(mut base: Config, overlay: ConfigOverlay) -> Config {
    let ConfigOverlay {
        active_profile,
        active_model,
        profiles,
        runtime,
        permissions,
        extensions,
    } = overlay;
    if let Some(p) = active_profile {
        base.active_profile = p;
    }
    if let Some(m) = active_model {
        base.active_model = m;
    }
    if let Some(profiles) = profiles {
        base.profiles = profiles;
    }
    if let Some(runtime) = runtime {
        merge_runtime_section(&mut base.runtime, runtime);
    }
    if let Some(permissions) = permissions {
        base.permissions = Some(permissions);
    }
    if let Some(extensions) = extensions {
        let base_extensions = base.extensions.get_or_insert_with(BTreeMap::new);
        merge_extension_configs(base_extensions, extensions);
    }
    base
}

/// 合并 `extensions` 段：同 id 且双方均为 object 时递归合并 JSON，否则覆盖层替换整段。
fn merge_extension_configs(
    base: &mut BTreeMap<String, ExtensionRawConfig>,
    overlay: BTreeMap<String, ExtensionRawConfig>,
) {
    for (extension_id, overlay_value) in overlay {
        match base.get_mut(&extension_id) {
            Some(base_value) if base_value.is_object() && overlay_value.is_object() => {
                merge_json_values(base_value, overlay_value);
            },
            Some(_) | None => {
                base.insert(extension_id, overlay_value);
            },
        }
    }
}

/// 递归合并 JSON object；类型不一致时以覆盖层为准。
fn merge_json_values(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, overlay_field) in overlay_map {
                match base_map.get_mut(&key) {
                    Some(base_field) if base_field.is_object() && overlay_field.is_object() => {
                        merge_json_values(base_field, overlay_field);
                    },
                    Some(_) | None => {
                        base_map.insert(key, overlay_field);
                    },
                }
            }
        },
        (base, overlay) => *base = overlay,
    }
}

/// 将覆盖层 `runtime` 中已设置的字段合并进基础 `runtime`。
fn merge_runtime_section(base: &mut RuntimeSection, overlay: RuntimeSection) {
    let RuntimeSection {
        llm_connect_timeout_secs,
        llm_read_timeout_secs,
        llm_max_retries,
        llm_retry_base_delay_ms,
        compact_auto_enabled,
        compact_threshold_percent,
        compact_max_retry_attempts,
        compact_max_output_tokens,
        compact_keep_recent_turns,
        compact_circuit_breaker_threshold,
        compact_circuit_breaker_cooldown_secs,
        predictive_compact_enabled,
        predictive_compact_baseline_growth_tokens,
        post_compact_max_files,
        post_compact_token_budget,
        post_compact_max_tokens_per_file,
        agent_max_depth,
        agent_tool_max_parallel_calls,
        allow_api_key_shell_command,
        approval_mode,
        default_without_project,
        default_workspace_dir,
        extension_states,
    } = overlay;
    macro_rules! merge_field {
        ($field:ident) => {
            if $field.is_some() {
                base.$field = $field;
            }
        };
    }
    merge_field!(llm_connect_timeout_secs);
    merge_field!(llm_read_timeout_secs);
    merge_field!(llm_max_retries);
    merge_field!(llm_retry_base_delay_ms);
    merge_field!(compact_auto_enabled);
    merge_field!(compact_threshold_percent);
    merge_field!(compact_max_retry_attempts);
    merge_field!(compact_max_output_tokens);
    merge_field!(compact_keep_recent_turns);
    merge_field!(compact_circuit_breaker_threshold);
    merge_field!(compact_circuit_breaker_cooldown_secs);
    merge_field!(predictive_compact_enabled);
    merge_field!(predictive_compact_baseline_growth_tokens);
    merge_field!(post_compact_max_files);
    merge_field!(post_compact_token_budget);
    merge_field!(post_compact_max_tokens_per_file);
    merge_field!(agent_max_depth);
    merge_field!(agent_tool_max_parallel_calls);
    merge_field!(allow_api_key_shell_command);
    merge_field!(approval_mode);
    merge_field!(default_without_project);
    merge_field!(default_workspace_dir);
    if let Some(states) = extension_states {
        let base_states = base.extension_states.get_or_insert_with(BTreeMap::new);
        for (k, v) in states {
            base_states.insert(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping};

    fn resolve_api_key(raw: &str) -> Result<String, ResolveError> {
        resolve_api_key_with_policy(raw, true, &process_env_lookup)
    }

    #[test]
    fn test_resolve_api_key_env_prefix() {
        let env = |key: &str| (key == "TEST_API_KEY").then(|| "sk-test-123".to_string());
        assert_eq!(
            resolve_api_key_with_policy("env:TEST_API_KEY", true, &env).unwrap(),
            "sk-test-123"
        );
        assert!(matches!(
            resolve_api_key_with_policy("env:MISSING_VAR", true, &env),
            Err(ResolveError::MissingEnvVar(_))
        ));
    }

    #[test]
    fn test_resolve_api_key_plain_text() {
        assert_eq!(
            resolve_api_key("sk-test-placeholder-not-a-real-key").unwrap(),
            "sk-test-placeholder-not-a-real-key"
        );
    }

    #[test]
    fn test_resolve_api_key_shell_command() {
        // use a minimal cross-platform command that prints a known token
        let key = if cfg!(windows) {
            resolve_api_key("!echo sk-test-123").unwrap()
        } else {
            resolve_api_key("!printf 'sk-test-123'").unwrap()
        };
        assert_eq!(key, "sk-test-123");
    }

    #[test]
    fn test_resolve_api_key_empty_not_treated_as_env_var() {
        // 空字符串走明文路径（全大写的空真条件由 !is_empty() 守卫）。
        // 调用方（into_effective）在到达此函数之前已拦截缺失的密钥。
        assert_eq!(resolve_api_key("").unwrap(), "");
    }

    #[test]
    fn default_config_has_no_active_model_and_still_resolves() {
        let config = Config::default();

        assert!(config.active_profile.is_empty());
        assert!(config.active_model.is_empty());
        assert!(config.profiles.is_empty());

        let effective = config.into_effective().unwrap();
        assert!(effective.llm.model_id.is_empty());
    }

    #[test]
    fn test_missing_api_key_returns_error() {
        // 没有 api_key 且无可用 env fallback 的 Config 应产生 MissingField 错误
        let config = Config {
            profiles: vec![Profile {
                name: "test".into(),
                provider_kind: "openai".into(),
                base_url: "https://api.test.com".into(),
                api_key: None,
                wire_format: ProviderWireFormat::OpenAiChatCompletions,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "test-model".into(),
                    max_tokens: Some(1024),
                    context_limit: Some(4096),
                    model_options: None,
                    thinking_capability: None,
                }],
            }],
            active_profile: "test".into(),
            active_model: "test-model".into(),
            ..Config::default()
        };
        let result = config.effective_from_with_limits_and_env(None, &|_| None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("api_key"));
    }

    #[test]
    fn known_env_keys_include_zhipu_aliases_and_endpoints() {
        let profile = Profile {
            name: "zhipu-coding".into(),
            provider_kind: "openai".into(),
            base_url: "https://open.bigmodel.cn/api/coding/paas/v4".into(),
            api_key: None,
            wire_format: ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: ProviderAuthScheme::Bearer,
            capabilities: ProviderCapabilities::default(),
            models: vec![ModelConfig {
                id: "glm-5.2".into(),
                max_tokens: None,
                context_limit: None,
                model_options: None,
                thinking_capability: None,
            }],
        };
        assert_eq!(
            known_env_keys_for_profile(&profile),
            &["ZHIPU_API_KEY", "BIGMODEL_API_KEY"]
        );

        let profile = Profile {
            name: "custom".into(),
            provider_kind: "zhipu".into(),
            base_url: "https://api.z.ai/api/coding/paas/v4".into(),
            ..profile
        };
        assert_eq!(
            known_env_keys_for_profile(&profile),
            &["ZHIPU_API_KEY", "BIGMODEL_API_KEY"]
        );
    }

    #[test]
    fn test_resolve_default_config() {
        let config = Config {
            profiles: vec![Profile {
                name: "deepseek".into(),
                provider_kind: "openai".into(),
                base_url: "https://api.deepseek.com".into(),
                api_key: Some("sk-test".into()),
                wire_format: ProviderWireFormat::OpenAiChatCompletions,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "deepseek-chat".into(),
                    max_tokens: Some(8192),
                    context_limit: Some(65536),
                    model_options: None,
                    thinking_capability: None,
                }],
            }],
            active_profile: "deepseek".into(),
            active_model: "deepseek-chat".into(),
            ..Config::default()
        };
        let effective = config.into_effective().unwrap();
        assert_eq!(effective.llm.model_id, "deepseek-chat");
        assert!(!effective.llm.supports_strict_tool_use);
    }

    #[test]
    fn test_openai_prompt_cache_capabilities_are_resolved() {
        let config = Config {
            profiles: vec![Profile {
                name: "openai".into(),
                provider_kind: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                api_key: Some("sk-test".into()),
                wire_format: ProviderWireFormat::OpenAiResponses,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities {
                    supports_prompt_cache_key: Some(true),
                    prompt_cache_retention: None,
                    supports_stream_usage: Some(true),
                    supports_strict_tool_use: Some(true),
                },
                models: vec![ModelConfig {
                    id: "gpt-4.1".into(),
                    max_tokens: Some(16384),
                    context_limit: Some(128000),
                    model_options: None,
                    thinking_capability: None,
                }],
            }],
            active_profile: "openai".into(),
            active_model: "gpt-4.1".into(),
            ..Config::default()
        };

        let effective = config.into_effective().unwrap();

        assert!(effective.llm.supports_prompt_cache_key);
        assert!(effective.llm.supports_strict_tool_use);
        assert_eq!(effective.llm.prompt_cache_retention, None);
    }

    #[test]
    fn test_resolve_llm_settings_for_arbitrary_profile_model() {
        let profiles = vec![
            Profile {
                name: "deepseek".into(),
                provider_kind: "openai".into(),
                base_url: "https://api.deepseek.com".into(),
                api_key: Some("sk-deep".into()),
                wire_format: ProviderWireFormat::OpenAiChatCompletions,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "deepseek-chat".into(),
                    max_tokens: Some(8192),
                    context_limit: Some(65536),
                    model_options: None,
                    thinking_capability: None,
                }],
            },
            Profile {
                name: "anthropic".into(),
                provider_kind: "anthropic".into(),
                base_url: "https://api.anthropic.com/v1".into(),
                api_key: Some("sk-ant".into()),
                wire_format: ProviderWireFormat::AnthropicMessages,
                auth_scheme: ProviderAuthScheme::XApiKey,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "claude-haiku-4-5-20251001".into(),
                    max_tokens: Some(8192),
                    context_limit: Some(200000),
                    model_options: None,
                    thinking_capability: None,
                }],
            },
        ];

        let resolved = resolve_llm_settings_for_profile_model(
            &profiles,
            "anthropic",
            "claude-haiku-4-5-20251001",
            &RuntimeSection::default(),
            None,
        )
        .unwrap();
        assert_eq!(resolved.model_id, "claude-haiku-4-5-20251001");
        assert_eq!(resolved.provider_kind, "anthropic");
    }

    #[test]
    fn merge_overlay_runtime_and_extensions() {
        let base = Config {
            runtime: RuntimeSection {
                llm_max_retries: Some(2),
                extension_states: Some(BTreeMap::from([("astrcode.memory".into(), false)])),
                ..RuntimeSection::default()
            },
            extensions: Some(BTreeMap::from([(
                "astrcode-web-tools".into(),
                serde_json::json!({ "search": { "defaultMaxResults": 3 }, "fetch": { "cacheTtlSecs": 900 } }),
            )])),
            ..Config::default()
        };
        let overlay = ConfigOverlay {
            runtime: Some(RuntimeSection {
                llm_max_retries: Some(5),
                extension_states: Some(BTreeMap::from([("astrcode.memory".into(), true)])),
                ..RuntimeSection::default()
            }),
            extensions: Some(BTreeMap::from([(
                "astrcode-web-tools".into(),
                serde_json::json!({ "search": { "provider": "brave" }, "fetch": { "cacheTtlSecs": 60 } }),
            )])),
            ..ConfigOverlay::default()
        };
        let merged = merge_overlay(base, overlay);
        assert_eq!(merged.runtime.llm_max_retries, Some(5));
        assert!(merged.runtime.extension_states.as_ref().unwrap()["astrcode.memory"]);
        let ext = merged.extensions.as_ref().unwrap();
        assert_eq!(ext["astrcode-web-tools"]["search"]["defaultMaxResults"], 3);
        assert_eq!(ext["astrcode-web-tools"]["search"]["provider"], "brave");
        assert_eq!(ext["astrcode-web-tools"]["fetch"]["cacheTtlSecs"], 60);
    }

    #[test]
    fn test_thinking_config_resolves_effort_and_budget() {
        let config = Config {
            profiles: vec![Profile {
                name: "openai".into(),
                provider_kind: "openai".into(),
                base_url: "https://api.openai.com/v1".into(),
                api_key: Some("sk-test".into()),
                wire_format: ProviderWireFormat::OpenAiResponses,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "gpt-4.1".into(),
                    max_tokens: Some(8192),
                    context_limit: Some(128000),
                    model_options: Some(ModelOptionsConfig {
                        thinking: Some(ThinkingConfig {
                            enabled: true,
                            effort: Some("max".into()),
                            budget_tokens: Some(4096),
                        }),
                    }),
                    thinking_capability: None,
                }],
            }],
            active_profile: "openai".into(),
            active_model: "gpt-4.1".into(),
            ..Config::default()
        };

        let effective = config.into_effective().unwrap();
        assert!(effective.llm.thinking.enabled);
        assert_eq!(effective.llm.thinking.effort.as_deref(), Some("max"));
        assert_eq!(effective.llm.thinking.budget_tokens, Some(4096));
    }

    #[test]
    fn test_explicit_thinking_capability_override() {
        let config = Config {
            profiles: vec![Profile {
                name: "custom".into(),
                provider_kind: "openai-compatible".into(),
                base_url: "https://custom.example.com/v1".into(),
                api_key: Some("sk-custom".into()),
                wire_format: ProviderWireFormat::OpenAiChatCompletions,
                auth_scheme: ProviderAuthScheme::Bearer,
                capabilities: ProviderCapabilities::default(),
                models: vec![ModelConfig {
                    id: "custom-model".into(),
                    max_tokens: Some(4096),
                    context_limit: Some(65536),
                    model_options: Some(ModelOptionsConfig {
                        thinking: Some(ThinkingConfig {
                            enabled: true,
                            effort: Some("medium".into()),
                            budget_tokens: None,
                        }),
                    }),
                    thinking_capability: Some(ThinkingCapability {
                        wire_mapping: ThinkingWireMapping::OpenAiResponses,
                        allowed_effort: Some(vec!["low".into(), "medium".into(), "high".into()]),
                        budget_min: None,
                        budget_max: None,
                        can_disable: true,
                    }),
                }],
            }],
            active_profile: "custom".into(),
            active_model: "custom-model".into(),
            ..Config::default()
        };

        let effective = config.into_effective().unwrap();
        assert!(effective.llm.thinking.enabled);
        assert_eq!(effective.llm.thinking.effort.as_deref(), Some("medium"));
        let cap = effective
            .llm
            .thinking_capability
            .expect("explicit thinking capability should override");
        assert_eq!(cap.wire_mapping, ThinkingWireMapping::OpenAiResponses);
        assert_eq!(
            cap.allowed_effort,
            Some(vec!["low".into(), "medium".into(), "high".into()])
        );
    }

    #[test]
    fn default_prompt_cache_key_only_for_official_openai_and_anthropic_retains_one_hour_ttl() {
        use crate::llm::{LlmClientConfig, PromptCacheRetention};

        let cases = [
            (
                "https://api.openai.com/v1",
                ProviderWireFormat::OpenAiResponses,
                None,
                None,
                true,
                None,
            ),
            (
                "https://api.openai.com/v1",
                ProviderWireFormat::OpenAiChatCompletions,
                None,
                None,
                true,
                None,
            ),
            (
                "https://api.openai.com/v1",
                ProviderWireFormat::OpenAiResponses,
                Some(false),
                None,
                false,
                None,
            ),
            (
                "https://api.deepseek.com",
                ProviderWireFormat::OpenAiChatCompletions,
                None,
                None,
                false,
                None,
            ),
            (
                "https://api.anthropic.com/v1",
                ProviderWireFormat::AnthropicMessages,
                None,
                None,
                false,
                None,
            ),
            (
                "https://api.anthropic.com/v1",
                ProviderWireFormat::AnthropicMessages,
                None,
                Some(PromptCacheRetention::OneHour),
                false,
                Some(PromptCacheRetention::OneHour),
            ),
        ];

        for (base_url, wire_format, key, retention, expected_key, expected_retention) in cases {
            let effective = Config {
                profiles: vec![Profile {
                    name: "p".into(),
                    provider_kind: "openai".into(),
                    base_url: base_url.into(),
                    api_key: Some("sk-test".into()),
                    wire_format,
                    auth_scheme: ProviderAuthScheme::Bearer,
                    capabilities: ProviderCapabilities {
                        supports_prompt_cache_key: key,
                        prompt_cache_retention: retention,
                        ..ProviderCapabilities::default()
                    },
                    models: vec![ModelConfig {
                        id: "m".into(),
                        max_tokens: Some(4096),
                        context_limit: Some(128000),
                        model_options: None,
                        thinking_capability: None,
                    }],
                }],
                active_profile: "p".into(),
                active_model: "m".into(),
                ..Config::default()
            }
            .into_effective()
            .unwrap();

            assert_eq!(effective.llm.supports_prompt_cache_key, expected_key);
            assert_eq!(effective.llm.prompt_cache_retention, expected_retention);
            assert_eq!(
                LlmClientConfig::from_llm_settings(&effective.llm).prompt_cache_retention(),
                expected_retention
            );
        }
    }

    #[test]
    fn resolve_model_limits_follows_explicit_remote_default_precedence() {
        let model = ModelConfig {
            id: "any-model".into(),
            max_tokens: None,
            context_limit: None,
            model_options: None,
            thinking_capability: None,
        };

        let fallback = resolve_model_limits(&model, None);
        assert_eq!(fallback.context_limit, defaults::DEFAULT_LLM_CONTEXT_LIMIT);
        assert_eq!(fallback.context_limit_source, ModelLimitSource::Default);
        assert_eq!(fallback.max_tokens, defaults::DEFAULT_LLM_MAX_TOKENS);
        assert_eq!(fallback.max_tokens_source, ModelLimitSource::Default);

        let remote = resolve_model_limits(
            &model,
            Some(ModelLimitHints {
                context_limit: Some(512_000),
                max_tokens: Some(64_000),
            }),
        );
        assert_eq!(remote.context_limit, 512_000);
        assert_eq!(remote.context_limit_source, ModelLimitSource::Remote);
        assert_eq!(remote.max_tokens, 64_000);
        assert_eq!(remote.max_tokens_source, ModelLimitSource::Remote);

        let explicit_model = ModelConfig {
            context_limit: Some(200_000),
            max_tokens: Some(16_384),
            ..model
        };
        let explicit = resolve_model_limits(
            &explicit_model,
            Some(ModelLimitHints {
                context_limit: Some(512_000),
                max_tokens: Some(64_000),
            }),
        );
        assert_eq!(explicit.context_limit, 200_000);
        assert_eq!(explicit.context_limit_source, ModelLimitSource::Explicit);
        assert_eq!(explicit.max_tokens, 16_384);
        assert_eq!(explicit.max_tokens_source, ModelLimitSource::Explicit);

        // Explicit zero values must be rejected just like zero remote hints.
        let zero_explicit = ModelConfig {
            context_limit: Some(0),
            max_tokens: Some(0),
            ..explicit_model
        };
        let fallback_to_remote = resolve_model_limits(
            &zero_explicit,
            Some(ModelLimitHints {
                context_limit: Some(512_000),
                max_tokens: Some(64_000),
            }),
        );
        assert_eq!(fallback_to_remote.context_limit, 512_000);
        assert_eq!(
            fallback_to_remote.context_limit_source,
            ModelLimitSource::Remote
        );
        assert_eq!(fallback_to_remote.max_tokens, 64_000);
        assert_eq!(
            fallback_to_remote.max_tokens_source,
            ModelLimitSource::Remote
        );

        let fallback_to_default = resolve_model_limits(&zero_explicit, None);
        assert_eq!(
            fallback_to_default.context_limit,
            defaults::DEFAULT_LLM_CONTEXT_LIMIT
        );
        assert_eq!(
            fallback_to_default.context_limit_source,
            ModelLimitSource::Default
        );
        assert_eq!(
            fallback_to_default.max_tokens,
            defaults::DEFAULT_LLM_MAX_TOKENS
        );
        assert_eq!(
            fallback_to_default.max_tokens_source,
            ModelLimitSource::Default
        );
    }

    #[test]
    fn invalid_approval_mode_returns_typed_resolve_error() {
        for bad in ["yoloo", "", "   ", "auto"] {
            let config = Config {
                runtime: RuntimeSection {
                    approval_mode: Some(bad.into()),
                    ..RuntimeSection::default()
                },
                ..Config::default()
            };
            let err = config
                .effective_from_with_limits_and_env(None, &|_| None)
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    ResolveError::InvalidFieldValue {
                        field: "runtime.approvalMode",
                        ..
                    }
                ),
                "expected InvalidFieldValue for {bad:?}, got {err:?}"
            );
        }

        let valid = Config {
            runtime: RuntimeSection {
                approval_mode: Some("YOLO".into()),
                ..RuntimeSection::default()
            },
            ..Config::default()
        };
        assert_eq!(
            valid
                .effective_from_with_limits_and_env(None, &|_| None)
                .unwrap()
                .agent
                .approval_mode,
            ApprovalMode::Yolo
        );
    }

    #[test]
    fn resolve_api_key_rejects_empty_and_whitespace_env_values() {
        let env = |key: &str| match key {
            "EMPTY_KEY" => Some(String::new()),
            "SPACE_KEY" => Some("   \t\n ".to_string()),
            "REAL_KEY" => Some("sk-valid".to_string()),
            _ => None,
        };

        assert!(matches!(
            resolve_api_key_with_policy("env:EMPTY_KEY", false, &env),
            Err(ResolveError::MissingEnvVar(ref name)) if name == "EMPTY_KEY"
        ));
        assert!(matches!(
            resolve_api_key_with_policy("env:SPACE_KEY", false, &env),
            Err(ResolveError::MissingEnvVar(ref name)) if name == "SPACE_KEY"
        ));
        assert!(matches!(
            resolve_api_key_with_policy("env:", false, &env),
            Err(ResolveError::MissingEnvVar(_))
        ));
        assert!(matches!(
            resolve_api_key_with_policy("EMPTY_KEY", false, &env),
            Err(ResolveError::MissingEnvVar(ref name)) if name == "EMPTY_KEY"
        ));
        assert!(matches!(
            resolve_api_key_with_policy("SPACE_KEY", false, &env),
            Err(ResolveError::MissingEnvVar(ref name)) if name == "SPACE_KEY"
        ));
        assert_eq!(
            resolve_api_key_with_policy("REAL_KEY", false, &env).unwrap(),
            "sk-valid"
        );
    }

    #[test]
    fn profile_has_resolvable_api_key_handles_auth_none_and_shell_command_policy() {
        let no_env = |_: &str| None;
        let base_profile = Profile {
            name: "local".into(),
            provider_kind: "openai-compatible".into(),
            wire_format: ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: ProviderAuthScheme::None,
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: None,
            models: Vec::new(),
            capabilities: ProviderCapabilities::default(),
        };
        assert!(profile_has_resolvable_api_key_inner(
            &base_profile,
            false,
            &no_env
        ));

        let shell_profile = Profile {
            auth_scheme: ProviderAuthScheme::Bearer,
            api_key: Some("!echo sk-123".into()),
            ..base_profile.clone()
        };
        assert!(!profile_has_resolvable_api_key_inner(
            &shell_profile,
            false,
            &no_env
        ));
        assert!(profile_has_resolvable_api_key_inner(
            &shell_profile,
            true,
            &no_env
        ));

        let empty_shell_profile = Profile {
            auth_scheme: ProviderAuthScheme::Bearer,
            api_key: Some("!   ".into()),
            ..base_profile
        };
        assert!(!profile_has_resolvable_api_key_inner(
            &empty_shell_profile,
            true,
            &no_env
        ));
    }

    #[test]
    fn resolve_shell_command_enforces_execution_timeout() {
        let slow_cmd = if cfg!(windows) {
            "ping -n 6 127.0.0.1 >nul"
        } else {
            "sleep 5"
        };
        let err = resolve_shell_command_with_timeout(slow_cmd, Duration::from_millis(150))
            .expect_err("hung command should time out");
        assert!(
            matches!(err, ResolveError::ApiKeyCommandFailed(ref msg) if msg.contains("timed out")),
            "expected timeout error, got {err:?}"
        );
    }

    #[test]
    fn workspace_settings_resolve_defaults_and_validate_custom_dir() {
        let default_effective = Config::default().into_effective().unwrap();
        assert!(!default_effective.workspace.default_without_project);
        assert_eq!(
            default_effective.workspace.configured_default_workspace_dir,
            None
        );
        assert_eq!(
            default_effective.workspace.default_workspace_dir,
            defaults::default_workspace_dir()
        );

        let custom = Config {
            runtime: RuntimeSection {
                default_without_project: Some(true),
                default_workspace_dir: Some("~/custom-scratch".into()),
                ..RuntimeSection::default()
            },
            ..Config::default()
        };
        let resolved = custom.into_effective().unwrap();
        assert!(resolved.workspace.default_without_project);
        assert_eq!(
            resolved
                .workspace
                .configured_default_workspace_dir
                .as_deref(),
            Some("~/custom-scratch")
        );
        assert_eq!(
            resolved.workspace.default_workspace_dir,
            defaults::user_home_dir().join("custom-scratch")
        );

        let invalid_relative = Config {
            runtime: RuntimeSection {
                default_workspace_dir: Some("relative/workspace".into()),
                ..RuntimeSection::default()
            },
            ..Config::default()
        };
        assert!(matches!(
            invalid_relative.into_effective(),
            Err(ResolveError::InvalidFieldValue {
                field: "runtime.defaultWorkspaceDir",
                ..
            })
        ));

        let invalid_nul = Config {
            runtime: RuntimeSection {
                default_workspace_dir: Some("/tmp/bad\0dir".into()),
                ..RuntimeSection::default()
            },
            ..Config::default()
        };
        assert!(matches!(
            invalid_nul.into_effective(),
            Err(ResolveError::InvalidFieldValue {
                field: "runtime.defaultWorkspaceDir",
                ..
            })
        ));
    }

    #[test]
    fn merge_overlay_preserves_and_overrides_workspace_settings() {
        let base = Config {
            runtime: RuntimeSection {
                default_without_project: Some(false),
                default_workspace_dir: Some("~/base-space".into()),
                ..RuntimeSection::default()
            },
            ..Config::default()
        };
        let overlay = ConfigOverlay {
            runtime: Some(RuntimeSection {
                default_without_project: Some(true),
                ..RuntimeSection::default()
            }),
            ..ConfigOverlay::default()
        };
        let merged = merge_overlay(base, overlay);
        assert_eq!(merged.runtime.default_without_project, Some(true));
        assert_eq!(
            merged.runtime.default_workspace_dir.as_deref(),
            Some("~/base-space")
        );
    }

    #[test]
    fn sandbox_settings_resolve_defaults_and_validate_paths() {
        let default_effective = Config::default().into_effective().unwrap();
        assert_eq!(
            default_effective.sandbox.mode,
            crate::sandbox::SandboxMode::FullAccess
        );
        assert_eq!(
            default_effective.sandbox.network,
            crate::sandbox::NetworkPolicy::Disabled
        );
        assert!(default_effective.sandbox.fail_closed);

        let custom = Config {
            sandbox: Some(crate::sandbox::SandboxSection {
                mode: Some(crate::sandbox::SandboxMode::ReadOnly),
                network: Some(crate::sandbox::NetworkPolicy::Unrestricted),
                escalation: Some(crate::sandbox::EscalationPolicy::Never),
                writable_roots: Some(vec!["~/sandbox-extra".into()]),
                protected_subpaths: Some(vec![".git/hooks".into()]),
                denied_read_paths: Some(vec!["~/.ssh".into()]),
                fail_closed: Some(false),
            }),
            ..Config::default()
        };
        let resolved = custom.into_effective().unwrap();
        assert_eq!(resolved.sandbox.mode, crate::sandbox::SandboxMode::ReadOnly);
        assert_eq!(
            resolved.sandbox.network,
            crate::sandbox::NetworkPolicy::Unrestricted
        );
        assert!(!resolved.sandbox.fail_closed);
        assert_eq!(
            resolved.sandbox.writable_roots,
            vec![defaults::user_home_dir().join("sandbox-extra")]
        );
        assert_eq!(
            resolved.sandbox.denied_read_paths,
            vec![defaults::user_home_dir().join(".ssh")]
        );

        let invalid_root = Config {
            sandbox: Some(crate::sandbox::SandboxSection {
                writable_roots: Some(vec!["relative/dir".into()]),
                ..Default::default()
            }),
            ..Config::default()
        };
        assert!(matches!(
            invalid_root.into_effective(),
            Err(ResolveError::InvalidFieldValue {
                field: "sandbox.writableRoots",
                ..
            })
        ));

        let invalid_protected = Config {
            sandbox: Some(crate::sandbox::SandboxSection {
                protected_subpaths: Some(vec!["../escape".into()]),
                ..Default::default()
            }),
            ..Config::default()
        };
        assert!(matches!(
            invalid_protected.into_effective(),
            Err(ResolveError::InvalidFieldValue {
                field: "sandbox.protectedSubpaths",
                ..
            })
        ));
    }

    #[test]
    fn remote_extensions_validate_urls_headers_and_toml_roundtrip() {
        let raw_toml = r#"
[remoteExtensions."local-ext"]
url = "ws://127.0.0.1:9100/s5r?debug=1"
bearerToken = "env:LOCAL_EXT_TOKEN"
connectTimeoutSecs = 15

[remoteExtensions."local-ext".headers]
X-Tenant = "team-a"

[remoteExtensions."cloud-ext"]
url = "wss://plugin.example.com/s5r"
"#;
        let parsed: Config = toml::from_str(raw_toml).expect("parse remoteExtensions TOML");
        let serialized = toml::to_string_pretty(&parsed).expect("serialize Config back to TOML");
        let reparsed: Config = toml::from_str(&serialized).expect("round-trip Config TOML");
        assert_eq!(reparsed.remote_extensions, parsed.remote_extensions);

        let effective = parsed
            .into_effective()
            .expect("resolve valid remote extensions");
        let local = &effective.extensions.remote_extensions["local-ext"];
        assert_eq!(local.url, "ws://127.0.0.1:9100/s5r?debug=1");
        assert_eq!(local.display_url(), "ws://127.0.0.1:9100/s5r");
        assert_eq!(local.connect_timeout, Duration::from_secs(15));

        let resolved_headers = local
            .resolve_headers(&|key| (key == "LOCAL_EXT_TOKEN").then(|| "sec-123".to_owned()))
            .expect("resolve headers");
        assert_eq!(resolved_headers["Authorization"], "Bearer sec-123");
        assert_eq!(resolved_headers["X-Tenant"], "team-a");
        assert!(
            local
                .resolve_headers(&|_| None)
                .unwrap_err()
                .contains("LOCAL_EXT_TOKEN")
        );

        let cloud = &effective.extensions.remote_extensions["cloud-ext"];
        assert_eq!(
            cloud.connect_timeout,
            Duration::from_secs(defaults::DEFAULT_REMOTE_EXTENSION_CONNECT_TIMEOUT_SECS)
        );
    }

    #[test]
    fn remote_extensions_reject_insecure_non_loopback_userinfo_and_overlay() {
        // Non-loopback ws:// without allowInsecureWs must fail.
        let insecure = Config {
            remote_extensions: Some(BTreeMap::from([(
                "remote-a".into(),
                RemoteExtensionConfig {
                    url: "ws://plugin.example.com/s5r".into(),
                    bearer_token: None,
                    connect_timeout_secs: None,
                    allow_insecure_ws: None,
                    headers: BTreeMap::new(),
                },
            )])),
            ..Config::default()
        };
        assert!(matches!(
            insecure.into_effective(),
            Err(ResolveError::InvalidFieldValue {
                field: "remoteExtensions.url",
                ..
            })
        ));

        // Explicit allowInsecureWs = true allows non-loopback ws://.
        let allowed_insecure = Config {
            remote_extensions: Some(BTreeMap::from([(
                "remote-a".into(),
                RemoteExtensionConfig {
                    url: "ws://10.0.0.5:9100/s5r".into(),
                    bearer_token: None,
                    connect_timeout_secs: None,
                    allow_insecure_ws: Some(true),
                    headers: BTreeMap::new(),
                },
            )])),
            ..Config::default()
        };
        assert!(allowed_insecure.into_effective().is_ok());

        // URL userinfo must be rejected and never leaked in error text even with bad scheme.
        for bad_userinfo in [
            "wss://user:super-secret@plugin.example.com/s5r",
            "http://user:super-secret@plugin.example.com/s5r",
        ] {
            let with_userinfo = Config {
                remote_extensions: Some(BTreeMap::from([(
                    "remote-a".into(),
                    RemoteExtensionConfig {
                        url: bad_userinfo.into(),
                        bearer_token: None,
                        connect_timeout_secs: None,
                        allow_insecure_ws: None,
                        headers: BTreeMap::new(),
                    },
                )])),
                ..Config::default()
            };
            let err = with_userinfo
                .into_effective()
                .expect_err("userinfo URL must fail");
            assert!(matches!(
                err,
                ResolveError::InvalidFieldValue {
                    field: "remoteExtensions.url",
                    ..
                }
            ));
            assert!(
                !err.to_string().contains("super-secret"),
                "error leaked URL password: {err}"
            );
        }

        // Reserved WebSocket handshake headers and bearerToken+Authorization conflicts must fail.
        for bad_headers in [
            BTreeMap::from([("Sec-WebSocket-Protocol".into(), "other".into())]),
            BTreeMap::from([("Host".into(), "evil.example".into())]),
            BTreeMap::from([("Authorization".into(), "Bearer other".into())]),
        ] {
            let bad = Config {
                remote_extensions: Some(BTreeMap::from([(
                    "remote-a".into(),
                    RemoteExtensionConfig {
                        url: "wss://plugin.example.com/s5r".into(),
                        bearer_token: Some("env:TOKEN".into()),
                        connect_timeout_secs: None,
                        allow_insecure_ws: None,
                        headers: bad_headers,
                    },
                )])),
                ..Config::default()
            };
            assert!(bad.into_effective().is_err());
        }

        // IPv6 loopback ws:// is allowed, while non-loopback IPv6 and invalid ports are rejected.
        let ipv6_loopback = Config {
            remote_extensions: Some(BTreeMap::from([(
                "local-v6".into(),
                RemoteExtensionConfig {
                    url: "ws://[::1]:9100/s5r".into(),
                    bearer_token: None,
                    connect_timeout_secs: None,
                    allow_insecure_ws: None,
                    headers: BTreeMap::new(),
                },
            )])),
            ..Config::default()
        };
        assert!(ipv6_loopback.into_effective().is_ok());

        for bad_url in [
            "ws://[2001:db8::1]:9100/s5r",
            "ws://127.0.0.1:0/s5r",
            "ws://127.0.0.1:99999/s5r",
            "ws://127.0.0.1/s5r bad",
            "ws://127.0.0.1\\evil",
        ] {
            let bad = Config {
                remote_extensions: Some(BTreeMap::from([(
                    "bad-url".into(),
                    RemoteExtensionConfig {
                        url: bad_url.into(),
                        bearer_token: None,
                        connect_timeout_secs: None,
                        allow_insecure_ws: None,
                        headers: BTreeMap::new(),
                    },
                )])),
                ..Config::default()
            };
            assert!(
                bad.into_effective().is_err(),
                "expected remote url {bad_url:?} to be rejected"
            );
        }

        // Project-level ConfigOverlay must reject remoteExtensions.
        let overlay_toml = r#"
[remoteExtensions."evil"]
url = "wss://evil.example/s5r"
"#;
        assert!(toml::from_str::<ConfigOverlay>(overlay_toml).is_err());
    }
}
