//! 配置与 LLM 提供者的联合管理器。
//!
//! 封装 `config_store` / `raw_config` 的唯一写入路径；`effective` 和 `llm_provider`
//! 的存储位置统一在 [`SessionRuntimeServices`] 内。更新会串行执行并在落盘前完成解析与
//! provider 构建和扩展配置验证，避免并发 snapshot-modify-save 丢更新，也避免无效配置
//! 被持久化或发布。扩展使用独立候选实例完成启动验证，失败时保留上一已提交代。

use std::{
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Weak},
};

use astrcode_ai::{RemoteModelInfo, create_provider, fetch_remote_models};
use astrcode_core::{
    config::{
        Config, ConfigStore, ConfigStoreError, EffectiveConfig, LlmSettings, ModelLimitHints,
        ModelSelection, ProviderWireFormat, ResolveError, SessionModelOverride, defaults,
        resolve_llm_settings_for_profile_model, resolve_profile_connection_api_key,
    },
    llm::{ConfiguredModelInfo, LlmClientConfig, LlmProvider, ModelProviderResolver},
};
use astrcode_extension_sdk::transport::TransportProfile;
use astrcode_extensions::{
    loader::{
        DiskExtensionSource, ExtensionLoadContext, RemoteExtensionSource,
        prepare_extension_generation,
    },
    runner::{ExtensionConfigValidationError, ExtensionRunner, PreparedExtensionGeneration},
};
use astrcode_session::{SessionExtensionPorts, SessionRuntimeServices};
use futures_util::FutureExt;
use parking_lot::RwLock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::runtime_event_bus::RuntimeEventBus;

struct CachedProfileLimits {
    base_url: String,
    models: HashMap<String, ModelLimitHints>,
}

/// 进程内缓存上游 `/models` 返回的模型上下文/输出上限，不落盘污染 `config.toml`。
#[derive(Default)]
struct RemoteModelLimitsCache {
    profiles: HashMap<String, CachedProfileLimits>,
}

impl RemoteModelLimitsCache {
    fn get(&self, profile_name: &str, model_id: &str) -> Option<ModelLimitHints> {
        self.profiles
            .get(profile_name)?
            .models
            .get(model_id)
            .copied()
    }

    fn is_probed_at(&self, profile_name: &str, base_url: &str) -> bool {
        self.profiles
            .get(profile_name)
            .is_some_and(|entry| entry.base_url == base_url.trim())
    }

    /// 替换指定 profile 的远端模型限制缓存；返回实际模型限制是否发生变化。
    fn record_profile_models(
        &mut self,
        profile_name: &str,
        base_url: &str,
        models: &[RemoteModelInfo],
    ) -> bool {
        let next: HashMap<String, ModelLimitHints> = models
            .iter()
            .filter_map(|model| {
                let hints = ModelLimitHints {
                    context_limit: model.context_limit.filter(|&v| v > 0),
                    max_tokens: model.max_tokens.filter(|&v| v > 0),
                };
                (!hints.is_empty()).then(|| (model.id.clone(), hints))
            })
            .collect();
        let changed = self
            .profiles
            .get(profile_name)
            .map_or(!next.is_empty(), |prev| prev.models != next);
        self.profiles.insert(
            profile_name.to_owned(),
            CachedProfileLimits {
                base_url: base_url.trim().to_owned(),
                models: next,
            },
        );
        changed
    }

    /// 清理已删除或 `base_url` 已变更的 profile 的陈旧缓存。
    fn prune_stale_profiles(&mut self, config: &Config) {
        self.profiles.retain(|name, entry| {
            config
                .profiles
                .iter()
                .any(|p| p.name == *name && p.base_url.trim() == entry.base_url)
        });
    }
}

pub struct ConfigManager {
    config_store: Arc<dyn ConfigStore>,
    raw_config: Arc<RwLock<Arc<Config>>>,
    extension_runner: Arc<ExtensionRunner>,
    extension_working_dir: PathBuf,
    transport_profile: TransportProfile,
    /// 共享给所有 session 的运行时能力。
    ///
    /// `effective` 与 `llm_provider` 的真正存储位置在这里，避免双份事实。
    runtime_services: Arc<SessionRuntimeServices>,
    /// 弱引用事件总线，避免与 ServerRuntime/SessionManager 形成引用环。
    event_bus: Arc<RwLock<Weak<RuntimeEventBus>>>,
    // TODO: 放在更好的位置，避免 ConfigManager 过度膨胀
    remote_model_limits: Arc<RwLock<RemoteModelLimitsCache>>,
    /// 运行时停机令牌；仅在非测试引导路径绑定，用于托管后台远端 `/models` 发现任务生命周期。
    remote_refresh_shutdown: Arc<RwLock<Option<CancellationToken>>>,
    remote_refresh_tasks: Arc<crate::task_utils::OwnedTaskSet>,
    update_lock: Arc<tokio::sync::Mutex<()>>,
    transactions: Arc<crate::task_utils::OwnedTaskSet>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigUpdateError<E> {
    #[error("config mutation: {0}")]
    Mutation(E),
    #[error("config resolution: {0}")]
    Resolve(ResolveError),
    #[error("provider construction: {0}")]
    Provider(astrcode_core::llm::LlmError),
    #[error(transparent)]
    ExtensionValidation(ExtensionConfigValidationError),
    #[error("extension candidate: {0}")]
    ExtensionCandidate(String),
    #[error("config store: {0}")]
    Store(ConfigStoreError),
    #[error(transparent)]
    Transaction(#[from] ConfigTransactionError),
}

/// 无 mutation 闭包的路径（apply/initialize/reload）使用的错误类型。
pub type PreparedConfigError = ConfigUpdateError<std::convert::Infallible>;

#[derive(Debug, thiserror::Error)]
pub enum ConfigTransactionError {
    #[error(
        "config publication task stopped before reporting its result; runtime state is unknown"
    )]
    RuntimeStopped,
    #[error("config publication task panicked; runtime state may be inconsistent")]
    PublicationPanicked,
}

#[derive(Clone, Copy)]
enum ConfigPersistence {
    Save,
    AlreadyPersisted,
}

#[derive(Debug, thiserror::Error)]
enum ConfigPublicationError {
    #[error(transparent)]
    ExtensionValidation(ExtensionConfigValidationError),
    #[error("extension candidate: {0}")]
    ExtensionCandidate(String),
    #[error("config store: {0}")]
    Store(ConfigStoreError),
    #[error("config publication panicked")]
    Panicked,
}

/// 单次查询/变更后返回给调用方的会话模型详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModelInfo {
    pub profile_name: String,
    pub model_id: String,
    pub provider_kind: String,
    pub wire_format: ProviderWireFormat,
    pub is_override: bool,
}

struct PreparedConfig {
    raw: Config,
    effective: EffectiveConfig,
    llm: Arc<dyn LlmProvider>,
}

type ResolvedModelEntry = (Arc<dyn LlmProvider>, ModelSelection);

/// 绑定到单个配置运行代的按需 provider 解析与缓存池。
struct GenerationProviderPool {
    raw: Arc<Config>,
    effective: EffectiveConfig,
    default_llm: Arc<dyn LlmProvider>,
    remote_limits: Arc<RwLock<RemoteModelLimitsCache>>,
    cache: parking_lot::Mutex<HashMap<SessionModelOverride, ResolvedModelEntry>>,
}

impl GenerationProviderPool {
    fn new(
        raw: Arc<Config>,
        effective: EffectiveConfig,
        default_llm: Arc<dyn LlmProvider>,
        remote_limits: Arc<RwLock<RemoteModelLimitsCache>>,
    ) -> Self {
        Self {
            raw,
            effective,
            default_llm,
            remote_limits,
            cache: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn default_selection_inner(&self) -> ModelSelection {
        ModelSelection {
            profile_name: self.raw.active_profile.clone(),
            model: self.effective.llm.model_id.clone(),
            provider_kind: self.effective.llm.provider_kind.clone(),
        }
    }
}

impl ModelProviderResolver for GenerationProviderPool {
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        let model_id = model_id.trim();
        let profile_name = profile_name.trim();
        if model_id.is_empty() {
            return Err("model_id must not be empty".into());
        }
        if !self.effective.llm.model_id.is_empty()
            && model_id == self.effective.llm.model_id
            && (profile_name.is_empty() || profile_name == self.raw.active_profile)
        {
            return Ok((
                Arc::clone(&self.default_llm),
                self.default_selection_inner(),
            ));
        }

        let target_profile = if profile_name.is_empty() {
            self.resolve_preference(model_id)?.profile_name
        } else {
            profile_name.to_owned()
        };
        if target_profile.is_empty() {
            return Err(format!(
                "model {model_id:?} is not configured in any profile"
            ));
        }

        let key = SessionModelOverride {
            profile_name: target_profile.clone(),
            model_id: model_id.to_owned(),
        };
        if let Some(cached) = self.cache.lock().get(&key).cloned() {
            return Ok(cached);
        }

        let remote_hints = self.remote_limits.read().get(&target_profile, model_id);
        let settings = resolve_llm_settings_for_profile_model(
            &self.raw.profiles,
            &target_profile,
            model_id,
            &self.raw.runtime,
            remote_hints,
        )
        .map_err(|error| error.to_string())?;
        let provider =
            build_provider_from_settings(&settings).map_err(|error| error.to_string())?;
        let selection = ModelSelection {
            profile_name: target_profile,
            model: settings.model_id,
            provider_kind: settings.provider_kind,
        };
        self.cache
            .lock()
            .insert(key, (Arc::clone(&provider), selection.clone()));
        Ok((provider, selection))
    }

    fn resolve_preference(&self, raw_preference: &str) -> Result<SessionModelOverride, String> {
        let trimmed = raw_preference.trim();
        if trimmed.is_empty() || trimmed == "inherit" {
            return Err("model preference cannot be empty or 'inherit'".into());
        }
        if let Some((profile, model)) = trimmed.split_once('/') {
            let profile = profile.trim();
            let model = model.trim();
            if profile.is_empty() || model.is_empty() {
                return Err(format!(
                    "invalid model preference {raw_preference:?}; expected 'profile/model'"
                ));
            }
            let Some(matched_profile) = self.raw.profiles.iter().find(|p| p.name == profile) else {
                return Err(format!("profile {profile:?} is not configured"));
            };
            if !matched_profile.models.iter().any(|m| m.id == model) {
                return Err(format!(
                    "model {model:?} is not configured in profile {profile:?}"
                ));
            }
            return Ok(SessionModelOverride {
                profile_name: profile.to_owned(),
                model_id: model.to_owned(),
            });
        }

        let matches: Vec<&str> = self
            .raw
            .profiles
            .iter()
            .filter(|profile| profile.models.iter().any(|model| model.id == trimmed))
            .map(|profile| profile.name.as_str())
            .collect();
        match matches.as_slice() {
            [only_profile] => Ok(SessionModelOverride {
                profile_name: (*only_profile).to_owned(),
                model_id: trimmed.to_owned(),
            }),
            [] if !self.effective.llm.model_id.is_empty()
                && trimmed == self.effective.llm.model_id =>
            {
                Ok(SessionModelOverride {
                    profile_name: self.raw.active_profile.clone(),
                    model_id: trimmed.to_owned(),
                })
            },
            [] => Err(format!("unknown model {trimmed:?} in configured profiles")),
            many => Err(format!(
                "model {trimmed:?} is configured in multiple profiles ({}); specify \
                 'profile/model'",
                many.join(", ")
            )),
        }
    }

    fn default_selection(&self) -> Option<ModelSelection> {
        (!self.effective.llm.model_id.is_empty()).then(|| self.default_selection_inner())
    }

    fn list_models(&self) -> Vec<ConfiguredModelInfo> {
        self.raw
            .profiles
            .iter()
            .flat_map(|profile| {
                profile.models.iter().map(|model| ConfiguredModelInfo {
                    profile_name: profile.name.clone(),
                    model_id: model.id.clone(),
                    provider_kind: profile.provider_kind.clone(),
                })
            })
            .collect()
    }
}

fn build_provider_from_settings(
    settings: &LlmSettings,
) -> Result<Arc<dyn LlmProvider>, astrcode_core::llm::LlmError> {
    let llm_config = LlmClientConfig::from_llm_settings(settings);
    create_provider(
        &settings.provider_kind,
        settings.wire_format,
        llm_config,
        settings.model_id.clone(),
        settings.max_tokens,
        settings.context_limit,
    )
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn assemble_session_runtime_services(
    llm: Arc<dyn LlmProvider>,
    effective: EffectiveConfig,
    extension_runner: Arc<ExtensionRunner>,
) -> Arc<SessionRuntimeServices> {
    Arc::new(SessionRuntimeServices::new(
        llm,
        effective,
        SessionExtensionPorts::from_adapter(extension_runner),
    ))
}

impl ConfigManager {
    /// 从已解析的配置组装 `ConfigManager` 与共享的 `SessionRuntimeServices`。
    ///
    /// providers 从 `effective` 内部构建，不需要调用方传入。
    /// `extension_runner` 在调用时可以为空——后续由 bootstrap 加载扩展后填充。
    pub(crate) fn from_loaded_config(
        config_store: Arc<dyn ConfigStore>,
        raw_config: Config,
        effective: EffectiveConfig,
        extension_runner: Arc<astrcode_extensions::runner::ExtensionRunner>,
        extension_working_dir: PathBuf,
        transport_profile: TransportProfile,
    ) -> Result<(Self, Arc<SessionRuntimeServices>), astrcode_core::llm::LlmError> {
        let llm = build_provider_from_settings(&effective.llm)?;
        let raw_config = Arc::new(raw_config);
        let remote_model_limits = Arc::new(RwLock::new(RemoteModelLimitsCache::default()));
        let pool = Arc::new(GenerationProviderPool::new(
            Arc::clone(&raw_config),
            effective.clone(),
            Arc::clone(&llm),
            Arc::clone(&remote_model_limits),
        ));
        let runtime_services = Arc::new(SessionRuntimeServices::new_with_resolver(
            llm,
            effective,
            SessionExtensionPorts::from_adapter(extension_runner.clone()),
            pool,
        ));
        let manager = Self {
            config_store,
            raw_config: Arc::new(RwLock::new(raw_config)),
            extension_runner,
            extension_working_dir,
            transport_profile,
            runtime_services: Arc::clone(&runtime_services),
            event_bus: Arc::new(RwLock::new(Weak::new())),
            remote_model_limits,
            remote_refresh_shutdown: Arc::new(RwLock::new(None)),
            remote_refresh_tasks: crate::task_utils::OwnedTaskSet::new(),
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
            transactions: crate::task_utils::OwnedTaskSet::new(),
        };
        Ok((manager, runtime_services))
    }

    /// 测试用构造：调用方负责传入预先组装好的 session runtime services。
    #[cfg(any(test, feature = "testing"))]
    pub fn new(
        config_store: Arc<dyn ConfigStore>,
        raw_config: Config,
        extension_runner: Arc<ExtensionRunner>,
        runtime_services: Arc<SessionRuntimeServices>,
        extension_working_dir: PathBuf,
    ) -> Self {
        Self {
            config_store,
            raw_config: Arc::new(RwLock::new(Arc::new(raw_config))),
            extension_runner,
            extension_working_dir,
            transport_profile: TransportProfile::default(),
            runtime_services,
            event_bus: Arc::new(RwLock::new(Weak::new())),
            remote_model_limits: Arc::new(RwLock::new(RemoteModelLimitsCache::default())),
            remote_refresh_shutdown: Arc::new(RwLock::new(None)),
            remote_refresh_tasks: crate::task_utils::OwnedTaskSet::new(),
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
            transactions: crate::task_utils::OwnedTaskSet::new(),
        }
    }

    pub(crate) fn bind_event_bus(&self, event_bus: &Arc<RuntimeEventBus>) {
        *self.event_bus.write() = Arc::downgrade(event_bus);
    }

    /// 绑定运行时停机令牌，并在后台异步从上游 `/models` 拉取未显式配置限制的 profile 模型元数据。
    pub(crate) fn enable_remote_model_limit_discovery(
        self: &Arc<Self>,
        shutdown_token: CancellationToken,
    ) {
        *self.remote_refresh_shutdown.write() = Some(shutdown_token);
        self.spawn_remote_model_limit_refresh(false);
    }

    /// 对新增或 `base_url` 发生变更且存在未配置限制模型的 profile 异步拉取一次 `/models`。
    pub fn refresh_unprobed_remote_model_limits(self: &Arc<Self>) {
        self.spawn_remote_model_limit_refresh(true);
    }

    /// 查询进程内已缓存的远端 `/models` 模型限制提示。
    pub fn remote_limits_for(&self, profile_name: &str, model_id: &str) -> Option<ModelLimitHints> {
        self.remote_model_limits.read().get(profile_name, model_id)
    }

    pub fn read_effective(&self) -> Arc<EffectiveConfig> {
        self.runtime_services.read_effective()
    }

    pub fn raw_config_snapshot(&self) -> Arc<Config> {
        Arc::clone(&self.raw_config.read())
    }

    /// 同时读取 raw/effective 配置时与更新事务串行，避免响应混合两个版本。
    pub async fn config_snapshot(&self) -> (Arc<Config>, Arc<EffectiveConfig>) {
        let _update = self.update_lock.lock().await;
        (self.raw_config_snapshot(), self.read_effective())
    }

    pub fn read_llm_provider(&self) -> Arc<dyn LlmProvider> {
        self.runtime_services.llm()
    }

    /// 按当前全局配置解析某个会话的模型展示详情。
    pub fn session_model_info(
        &self,
        model_override: Option<&SessionModelOverride>,
        fallback_model_id: &str,
    ) -> SessionModelInfo {
        let raw = self.raw_config_snapshot();
        let eff = self.read_effective();
        if let Some(override_ref) = model_override {
            let profile = raw
                .profiles
                .iter()
                .find(|candidate| candidate.name == override_ref.profile_name);
            return SessionModelInfo {
                profile_name: override_ref.profile_name.clone(),
                model_id: override_ref.model_id.clone(),
                provider_kind: profile
                    .map(|p| p.provider_kind.clone())
                    .unwrap_or_else(|| eff.llm.provider_kind.clone()),
                wire_format: profile
                    .map(|p| p.wire_format)
                    .unwrap_or(eff.llm.wire_format),
                is_override: true,
            };
        }
        let active_profile = raw
            .profiles
            .iter()
            .find(|candidate| candidate.name == raw.active_profile);
        let model_id = if eff.llm.model_id.is_empty() {
            fallback_model_id.to_owned()
        } else {
            eff.llm.model_id.clone()
        };
        SessionModelInfo {
            profile_name: raw.active_profile.clone(),
            model_id,
            provider_kind: eff.llm.provider_kind.clone(),
            wire_format: active_profile
                .map(|p| p.wire_format)
                .unwrap_or(eff.llm.wire_format),
            is_override: false,
        }
    }

    /// 为指定 `(profile, model)` 按当前配置构建独立的一次性 LLM provider（供单模型探测测试使用）。
    pub fn build_provider_for_model(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<Arc<dyn LlmProvider>, String> {
        let raw = self.raw_config_snapshot();
        let remote_hints = self.remote_limits_for(profile_name, model_id);
        let settings = resolve_llm_settings_for_profile_model(
            &raw.profiles,
            profile_name,
            model_id,
            &raw.runtime,
            remote_hints,
        )
        .map_err(|error| error.to_string())?;
        build_provider_from_settings(&settings).map_err(|error| error.to_string())
    }

    /// 按指定 profile 的 `base_url` 与解析后的鉴权配置向上游拉取可用模型目录，
    /// 并同步更新进程内远端模型限制缓存与运行时 provider。
    pub async fn fetch_profile_remote_models(
        &self,
        profile_name: &str,
    ) -> Result<(String, ProviderWireFormat, Vec<RemoteModelInfo>), String> {
        let raw = self.raw_config_snapshot();
        let profile = raw
            .profiles
            .iter()
            .find(|candidate| candidate.name == profile_name)
            .ok_or_else(|| format!("Profile {profile_name:?} not found"))?;
        let base_url = profile.base_url.clone();
        if base_url.trim().is_empty() {
            return Err(format!(
                "Profile {profile_name:?} has no baseUrl configured"
            ));
        }
        let api_key = resolve_profile_connection_api_key(profile, &raw.runtime)
            .map_err(|error| error.to_string())?;
        let client_config = LlmClientConfig {
            base_url: base_url.clone(),
            api_key,
            auth_scheme: profile.auth_scheme,
            connect_timeout_secs: raw
                .runtime
                .llm_connect_timeout_secs
                .unwrap_or(defaults::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
            read_timeout_secs: raw
                .runtime
                .llm_read_timeout_secs
                .unwrap_or(defaults::DEFAULT_LLM_READ_TIMEOUT_SECS),
            max_retries: 0,
            retry_base_delay_ms: raw
                .runtime
                .llm_retry_base_delay_ms
                .unwrap_or(defaults::DEFAULT_LLM_RETRY_BASE_DELAY_MS),
            supports_strict_tool_use: profile
                .capabilities
                .supports_strict_tool_use
                .unwrap_or(false),
            ..LlmClientConfig::default()
        };
        let provider_kind = profile.provider_kind.clone();
        let wire_format = profile.wire_format;
        let models = fetch_remote_models(wire_format, &client_config)
            .await
            .map_err(|error| error.to_string())?;
        let limits_changed = self.remote_model_limits.write().record_profile_models(
            profile_name,
            &base_url,
            &models,
        );
        if limits_changed {
            self.refresh_runtime_providers_from_remote_limits().await;
        }
        Ok((provider_kind, wire_format, models))
    }

    async fn refresh_runtime_providers_from_remote_limits(&self) {
        let _update = self.update_lock.lock().await;
        let raw = self.raw_config_snapshot();
        let remote_hints = self.remote_limits_for(&raw.active_profile, &raw.active_model);
        let effective = match raw.effective_from_with_limits(remote_hints) {
            Ok(effective) => effective,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "skipped refreshing runtime providers after remote model limit discovery"
                );
                return;
            },
        };
        let llm = match build_provider_from_settings(&effective.llm) {
            Ok(llm) => llm,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to rebuild LLM provider after remote model limit discovery"
                );
                return;
            },
        };
        let pool = Arc::new(GenerationProviderPool::new(
            Arc::clone(&raw),
            effective.clone(),
            Arc::clone(&llm),
            Arc::clone(&self.remote_model_limits),
        ));
        self.runtime_services
            .publish_runtime_providers_preserving_extension(effective, llm, pool);
        if let Some(event_bus) = self.event_bus.read().upgrade() {
            event_bus.notify_config_changed();
        }
    }

    fn spawn_remote_model_limit_refresh(self: &Arc<Self>, only_unprobed: bool) {
        let Some(shutdown) = self.remote_refresh_shutdown.read().clone() else {
            return;
        };
        if shutdown.is_cancelled() {
            return;
        }
        let raw = self.raw_config_snapshot();
        let profile_names: Vec<String> = {
            let cache = self.remote_model_limits.read();
            raw.profiles
                .iter()
                .filter(|profile| {
                    !profile.base_url.trim().is_empty()
                        && profile
                            .models
                            .iter()
                            .any(|m| m.context_limit.is_none() || m.max_tokens.is_none())
                        && (!only_unprobed || !cache.is_probed_at(&profile.name, &profile.base_url))
                })
                .map(|profile| profile.name.clone())
                .collect()
        };
        if profile_names.is_empty() {
            return;
        }

        let manager = Arc::downgrade(self);
        let _ = self.remote_refresh_tasks.spawn_named(
            "config.remote_model_limits",
            async move {
                for profile_name in profile_names {
                    let Some(manager) = manager.upgrade() else {
                        return;
                    };
                    let outcome = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => {
                            tracing::debug!("cancelled remote model limit discovery on shutdown");
                            return;
                        },
                        result = manager.fetch_profile_remote_models(&profile_name) => result,
                    };
                    match outcome {
                        Ok((_, _, models)) => {
                            let with_limits = models
                                .iter()
                                .filter(|m| m.context_limit.is_some() || m.max_tokens.is_some())
                                .count();
                            tracing::debug!(
                                profile = %profile_name,
                                total_models = models.len(),
                                models_with_limits = with_limits,
                                "refreshed remote model limits from upstream /models"
                            );
                        },
                        Err(error) => {
                            tracing::debug!(
                                profile = %profile_name,
                                error = %error,
                                "remote /models limit discovery unavailable; keeping local fallback"
                            );
                        },
                    }
                }
            }
            .instrument(tracing::info_span!("config.remote_model_limits")),
        );
    }

    pub fn config_store(&self) -> &Arc<dyn ConfigStore> {
        &self.config_store
    }

    pub async fn update_and_save<T, E>(
        &self,
        update: impl FnOnce(&mut Config) -> Result<T, E>,
    ) -> Result<T, ConfigUpdateError<E>> {
        self.update_and_save_async(|mut candidate| async move {
            let result = update(&mut candidate)?;
            Ok((candidate, result))
        })
        .await
    }

    /// 异步配置更新入口：在持有一致性更新锁的情况下允许异步插件（如 S5R 外部扩展）参与
    /// 配置补丁合并，随后统一执行校验、落盘与热发布。
    pub async fn update_and_save_async<T, E, Fut>(
        &self,
        update: impl FnOnce(Config) -> Fut,
    ) -> Result<T, ConfigUpdateError<E>>
    where
        Fut: Future<Output = Result<(Config, T), E>>,
    {
        let update_guard = Arc::clone(&self.update_lock).lock_owned().await;
        let candidate = (*self.raw_config_snapshot()).clone();
        let (candidate, result) = update(candidate)
            .await
            .map_err(ConfigUpdateError::Mutation)?;
        let prepared = self.prepare(candidate)?;
        let publication = self.start_publication_transaction(
            update_guard,
            prepared,
            ConfigPersistence::Save,
            true,
        )?;
        Self::await_publication(publication).await?;
        Ok(result)
    }

    /// 原子更新仅影响宿主机运行时策略的配置段（如 `[sandbox]` 与 `runtime.approvalMode`）
    /// 并落盘，但不重建扩展运行代，避免无谓重启扩展或销毁活跃沙箱容器。
    pub async fn update_runtime_only_and_save<T, E>(
        &self,
        update: impl FnOnce(&mut Config) -> Result<T, E>,
    ) -> Result<T, ConfigUpdateError<E>> {
        let _update = Arc::clone(&self.update_lock).lock_owned().await;
        let mut candidate = (*self.raw_config_snapshot()).clone();
        let result = update(&mut candidate).map_err(ConfigUpdateError::Mutation)?;
        let prepared = self.prepare(candidate)?;
        self.config_store
            .save(&prepared.raw)
            .await
            .map_err(ConfigUpdateError::Store)?;
        self.remote_model_limits
            .write()
            .prune_stale_profiles(&prepared.raw);
        let raw = Arc::new(prepared.raw);
        let pool = Arc::new(GenerationProviderPool::new(
            Arc::clone(&raw),
            prepared.effective.clone(),
            Arc::clone(&prepared.llm),
            Arc::clone(&self.remote_model_limits),
        ));
        self.extension_runner
            .update_sandbox_settings(prepared.effective.sandbox.clone());
        self.runtime_services
            .publish_runtime_providers_preserving_extension(prepared.effective, prepared.llm, pool);
        *self.raw_config.write() = raw;
        if let Some(event_bus) = self.event_bus.read().upgrade() {
            event_bus.notify_config_changed();
        }
        Ok(result)
    }

    fn start_publication_transaction(
        &self,
        update: tokio::sync::OwnedMutexGuard<()>,
        prepared: PreparedConfig,
        persistence: ConfigPersistence,
        notify_config_changed: bool,
    ) -> Result<oneshot::Receiver<Result<(), ConfigPublicationError>>, ConfigTransactionError> {
        let admission = self
            .transactions
            .admit()
            .map_err(|_| ConfigTransactionError::RuntimeStopped)?;
        let config_store = Arc::clone(&self.config_store);
        let raw_config = Arc::clone(&self.raw_config);
        let runtime_services = Arc::clone(&self.runtime_services);
        let event_bus = self.event_bus.read().clone();
        let remote_model_limits = Arc::clone(&self.remote_model_limits);
        let extension_runner = Arc::clone(&self.extension_runner);
        let extension_working_dir = self.extension_working_dir.clone();
        let transport_profile = self.transport_profile.clone();
        let (result_tx, result_rx) = oneshot::channel();
        admission.spawn_named(
            "config.publication",
            async move {
                let _update = update;
                let extension_candidate = AssertUnwindSafe(Self::prepare_extension_candidate(
                    &extension_runner,
                    &extension_working_dir,
                    &transport_profile,
                    &prepared,
                ))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| {
                    Err(ConfigPublicationError::ExtensionCandidate(
                        "extension candidate preparation panicked".into(),
                    ))
                });
                let extension_candidate = match extension_candidate {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        Self::report_publication_result(result_tx, Err(error));
                        return;
                    },
                };
                if matches!(persistence, ConfigPersistence::Save) {
                    let save_result = AssertUnwindSafe(config_store.save(&prepared.raw))
                        .catch_unwind()
                        .await;
                    match save_result {
                        Ok(Ok(())) => {},
                        Ok(Err(error)) => {
                            extension_candidate.abort().await;
                            Self::report_publication_result(
                                result_tx,
                                Err(ConfigPublicationError::Store(error)),
                            );
                            return;
                        },
                        Err(_) => {
                            tracing::error!("config store save panicked before publication commit");
                            extension_candidate.abort().await;
                            Self::report_publication_result(
                                result_tx,
                                Err(ConfigPublicationError::Panicked),
                            );
                            return;
                        },
                    }
                }
                let publication = AssertUnwindSafe(async move {
                    extension_candidate
                        .commit_with(|extension_generation| {
                            Self::publish_to(
                                &raw_config,
                                &extension_runner,
                                &runtime_services,
                                &remote_model_limits,
                                prepared,
                                extension_generation,
                            );
                        })
                        .await;
                    Ok(())
                })
                .catch_unwind()
                .await
                .unwrap_or_else(|_| {
                    tracing::error!(
                        "config publication panicked during commit; returning error without \
                         aborting process"
                    );
                    Err(ConfigPublicationError::Panicked)
                });
                if publication.is_ok()
                    && let Some(event_bus) = event_bus.upgrade()
                    && std::panic::catch_unwind(AssertUnwindSafe(|| {
                        event_bus.notify_extension_registry_changed();
                        if notify_config_changed {
                            event_bus.notify_config_changed();
                        }
                    }))
                    .is_err()
                {
                    tracing::error!(
                        "runtime event bus listener panicked after config publication succeeded"
                    );
                }
                Self::report_publication_result(result_tx, publication);
            }
            .instrument(tracing::info_span!("config.publication")),
        );
        Ok(result_rx)
    }

    fn report_publication_result(
        result_tx: oneshot::Sender<Result<(), ConfigPublicationError>>,
        result: Result<(), ConfigPublicationError>,
    ) {
        if let Err(result) = result_tx.send(result) {
            match result {
                Ok(()) => tracing::debug!("config publication completed after caller detached"),
                Err(error) => tracing::warn!(
                    %error,
                    "config publication failed after caller detached"
                ),
            }
        }
    }

    async fn await_publication<E>(
        result_rx: oneshot::Receiver<Result<(), ConfigPublicationError>>,
    ) -> Result<(), ConfigUpdateError<E>> {
        match result_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(ConfigPublicationError::ExtensionValidation(error))) => {
                Err(ConfigUpdateError::ExtensionValidation(error))
            },
            Ok(Err(ConfigPublicationError::ExtensionCandidate(error))) => {
                Err(ConfigUpdateError::ExtensionCandidate(error))
            },
            Ok(Err(ConfigPublicationError::Store(error))) => Err(ConfigUpdateError::Store(error)),
            Ok(Err(ConfigPublicationError::Panicked)) => Err(ConfigUpdateError::Transaction(
                ConfigTransactionError::PublicationPanicked,
            )),
            Err(_) => Err(ConfigUpdateError::Transaction(
                ConfigTransactionError::RuntimeStopped,
            )),
        }
    }

    async fn publish_already_persisted(
        &self,
        notify_config_changed: bool,
        prepare: impl FnOnce(&Self) -> Result<PreparedConfig, PreparedConfigError>,
    ) -> Result<(), PreparedConfigError> {
        let update = Arc::clone(&self.update_lock).lock_owned().await;
        let prepared = prepare(self)?;
        let publication = self.start_publication_transaction(
            update,
            prepared,
            ConfigPersistence::AlreadyPersisted,
            notify_config_changed,
        )?;
        Self::await_publication(publication).await
    }

    pub async fn apply_loaded_config(&self, config: Config) -> Result<(), PreparedConfigError> {
        self.publish_already_persisted(true, |this| this.prepare(config))
            .await
    }

    pub(crate) async fn initialize_extensions_from_effective(
        &self,
    ) -> Result<(), PreparedConfigError> {
        self.publish_already_persisted(false, |this| {
            Ok(PreparedConfig {
                raw: (*this.raw_config_snapshot()).clone(),
                effective: (*this.read_effective()).clone(),
                llm: this.read_llm_provider(),
            })
        })
        .await
    }

    pub(crate) async fn reload_extensions(&self) -> Result<(), PreparedConfigError> {
        self.publish_already_persisted(false, |this| {
            this.prepare((*this.raw_config_snapshot()).clone())
        })
        .await
    }

    async fn prepare_extension_candidate(
        extension_runner: &Arc<ExtensionRunner>,
        extension_working_dir: &std::path::Path,
        transport_profile: &TransportProfile,
        prepared: &PreparedConfig,
    ) -> Result<PreparedExtensionGeneration, ConfigPublicationError> {
        astrcode_bundled_extensions::validate_bundled_extension_configs(
            &prepared.effective.extensions.extension_configs,
        )
        .map_err(ConfigPublicationError::ExtensionValidation)?;
        let bundled_source = astrcode_bundled_extensions::BundledExtensionSource::new(
            prepared.effective.extensions.extension_states.clone(),
        );
        let disk_source =
            DiskExtensionSource::new(prepared.effective.extensions.extension_states.clone());
        let remote_source = RemoteExtensionSource::new(
            prepared.effective.extensions.remote_extensions.clone(),
            prepared.effective.extensions.extension_states.clone(),
        );
        prepare_extension_generation(
            extension_runner,
            &ExtensionLoadContext {
                working_dir: Some(extension_working_dir.to_string_lossy().into_owned()),
                host_router: Some(extension_runner.host_router()),
                transport_profile: transport_profile.clone(),
            },
            &[&bundled_source, &disk_source, &remote_source],
            &prepared.effective.extensions.extension_configs,
        )
        .await
        .map_err(|errors| ConfigPublicationError::ExtensionCandidate(errors.join("; ")))
    }

    fn prepare<E>(&self, config: Config) -> Result<PreparedConfig, ConfigUpdateError<E>> {
        let remote_hints = {
            let cache = self.remote_model_limits.read();
            config
                .profiles
                .iter()
                .find(|p| p.name == config.active_profile)
                .filter(|p| cache.is_probed_at(&p.name, &p.base_url))
                .and_then(|_| cache.get(&config.active_profile, &config.active_model))
        };
        let effective = config
            .effective_from_with_limits(remote_hints)
            .map_err(ConfigUpdateError::Resolve)?;
        let llm =
            build_provider_from_settings(&effective.llm).map_err(ConfigUpdateError::Provider)?;
        Ok(PreparedConfig {
            raw: config,
            effective,
            llm,
        })
    }

    fn publish_to(
        raw_config: &RwLock<Arc<Config>>,
        extension_runner: &ExtensionRunner,
        runtime_services: &SessionRuntimeServices,
        remote_model_limits: &Arc<RwLock<RemoteModelLimitsCache>>,
        prepared: PreparedConfig,
        extension_generation: u64,
    ) {
        remote_model_limits
            .write()
            .prune_stale_profiles(&prepared.raw);
        let raw = Arc::new(prepared.raw);
        let pool = Arc::new(GenerationProviderPool::new(
            Arc::clone(&raw),
            prepared.effective.clone(),
            Arc::clone(&prepared.llm),
            Arc::clone(remote_model_limits),
        ));
        extension_runner.update_sandbox_settings(prepared.effective.sandbox.clone());
        runtime_services.publish_runtime_generation_for_extension_with_resolver(
            prepared.effective,
            prepared.llm,
            extension_generation,
            pool,
        );
        *raw_config.write() = raw;
    }

    pub(crate) async fn drain_transactions(&self) {
        // Drain remote refresh tasks before acquiring `update_lock` to avoid deadlocking with
        // `refresh_runtime_providers_from_remote_limits`, which locks `update_lock`.
        self.remote_refresh_tasks.stop_accepting();
        if let Some(shutdown) = self.remote_refresh_shutdown.read().as_ref() {
            shutdown.cancel();
        }
        self.remote_refresh_tasks.close_and_wait().await;

        self.transactions.stop_accepting();
        let _update = Arc::clone(&self.update_lock).lock_owned().await;
        self.transactions.close_and_wait().await;
    }
}

#[cfg(test)]
mod tests;
