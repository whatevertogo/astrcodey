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
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use astrcode_ai::{RemoteModelInfo, create_provider, fetch_remote_models};
use astrcode_core::{
    config::{
        Config, ConfigStore, ConfigStoreError, EffectiveConfig, LlmSettings, ModelSelection,
        ProviderWireFormat, ResolveError, SessionModelOverride, defaults,
        resolve_llm_settings_for_profile_model, resolve_profile_connection_api_key,
    },
    llm::{
        ConfiguredModelInfo, LlmClientConfig, LlmProvider, ModelProviderResolver, ProviderExtras,
        thinking::ThinkingConfig,
    },
};
use astrcode_extension_sdk::transport::TransportProfile;
use astrcode_extensions::{
    loader::{DiskExtensionSource, ExtensionLoadContext, prepare_extension_generation},
    runner::{ExtensionConfigValidationError, ExtensionRunner, PreparedExtensionGeneration},
};
use astrcode_session::{SessionExtensionPorts, SessionRuntimeServices};
use futures_util::FutureExt;
use parking_lot::RwLock;
use tokio::sync::{Notify, oneshot};
use tracing::Instrument;

use crate::runtime_event_bus::RuntimeEventBus;

pub struct ConfigManager {
    config_store: Arc<dyn ConfigStore>,
    raw_config: Arc<RwLock<Config>>,
    extension_runner: Arc<ExtensionRunner>,
    extension_working_dir: PathBuf,
    transport_profile: TransportProfile,
    /// 共享给所有 session 的运行时能力。
    ///
    /// `effective` 与 `llm_provider` 的真正存储位置在这里，避免双份事实。
    runtime_services: Arc<SessionRuntimeServices>,
    /// 弱引用事件总线，避免与 ServerRuntime/SessionManager 形成引用环。
    event_bus: Arc<RwLock<Weak<RuntimeEventBus>>>,
    update_lock: Arc<tokio::sync::Mutex<()>>,
    transactions: ConfigTransactionTasks,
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
}

#[derive(Default)]
struct ConfigTransactionTasks {
    state: Arc<ConfigTransactionState>,
}

#[derive(Default)]
struct ConfigTransactionState {
    pending: AtomicUsize,
    completed: Notify,
}

struct ConfigTransactionCompletion {
    state: Arc<ConfigTransactionState>,
}

impl Drop for ConfigTransactionCompletion {
    fn drop(&mut self) {
        self.state.pending.fetch_sub(1, Ordering::AcqRel);
        self.state.completed.notify_waiters();
    }
}

impl ConfigTransactionTasks {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.state.pending.fetch_add(1, Ordering::AcqRel);
        let completion = ConfigTransactionCompletion {
            state: Arc::clone(&self.state),
        };
        tokio::spawn(
            async move {
                let _completion = completion;
                task.await;
            }
            .instrument(tracing::info_span!("config.publication")),
        );
    }

    async fn drain(&self) {
        loop {
            let completed = self.state.completed.notified();
            tokio::pin!(completed);
            completed.as_mut().enable();
            if self.state.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            completed.await;
        }
    }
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
    raw: Config,
    effective: EffectiveConfig,
    default_llm: Arc<dyn LlmProvider>,
    cache: parking_lot::Mutex<HashMap<SessionModelOverride, ResolvedModelEntry>>,
}

impl GenerationProviderPool {
    fn new(raw: Config, effective: EffectiveConfig, default_llm: Arc<dyn LlmProvider>) -> Self {
        Self {
            raw,
            effective,
            default_llm,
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

        let settings = resolve_llm_settings_for_profile_model(
            &self.raw.profiles,
            &target_profile,
            model_id,
            &self.raw.runtime,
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
        let pool = Arc::new(GenerationProviderPool::new(
            raw_config.clone(),
            effective.clone(),
            Arc::clone(&llm),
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
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
            transactions: ConfigTransactionTasks::default(),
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
            raw_config: Arc::new(RwLock::new(raw_config)),
            extension_runner,
            extension_working_dir,
            transport_profile: TransportProfile::default(),
            runtime_services,
            event_bus: Arc::new(RwLock::new(Weak::new())),
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
            transactions: ConfigTransactionTasks::default(),
        }
    }

    pub(crate) fn bind_event_bus(&self, event_bus: &Arc<RuntimeEventBus>) {
        *self.event_bus.write() = Arc::downgrade(event_bus);
    }

    pub fn read_effective(&self) -> Arc<EffectiveConfig> {
        self.runtime_services.read_effective()
    }

    pub fn raw_config_snapshot(&self) -> Config {
        self.raw_config.read().clone()
    }

    /// 同时读取 raw/effective 配置时与更新事务串行，避免响应混合两个版本。
    pub async fn config_snapshot(&self) -> (Config, Arc<EffectiveConfig>) {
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
            profile_name: raw.active_profile,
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
        let settings = resolve_llm_settings_for_profile_model(
            &raw.profiles,
            profile_name,
            model_id,
            &raw.runtime,
        )
        .map_err(|error| error.to_string())?;
        build_provider_from_settings(&settings).map_err(|error| error.to_string())
    }

    /// 按指定 profile 的 `base_url` 与解析后的鉴权配置向上游拉取可用模型目录。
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
        if profile.base_url.trim().is_empty() {
            return Err(format!(
                "Profile {profile_name:?} has no baseUrl configured"
            ));
        }
        let api_key = resolve_profile_connection_api_key(profile, &raw.runtime)
            .map_err(|error| error.to_string())?;
        let client_config = LlmClientConfig {
            base_url: profile.base_url.clone(),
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
            extras: ProviderExtras::None,
            extra_headers: std::collections::HashMap::new(),
            thinking: ThinkingConfig::default(),
            thinking_capability: None,
            thinking_configured: false,
        };
        let models = fetch_remote_models(profile.wire_format, &client_config)
            .await
            .map_err(|error| error.to_string())?;
        Ok((profile.provider_kind.clone(), profile.wire_format, models))
    }

    pub fn config_store(&self) -> &Arc<dyn ConfigStore> {
        &self.config_store
    }

    pub async fn update_and_save<T, E>(
        &self,
        update: impl FnOnce(&mut Config) -> Result<T, E>,
    ) -> Result<T, ConfigUpdateError<E>> {
        let update_guard = Arc::clone(&self.update_lock).lock_owned().await;
        let mut candidate = self.raw_config_snapshot();
        let result = update(&mut candidate).map_err(ConfigUpdateError::Mutation)?;
        let prepared = Self::prepare(candidate)?;
        let publication =
            self.start_publication_transaction(update_guard, prepared, ConfigPersistence::Save);
        Self::await_publication(publication).await?;
        Ok(result)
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
        let candidate = self.raw_config_snapshot();
        let (candidate, result) = update(candidate)
            .await
            .map_err(ConfigUpdateError::Mutation)?;
        let prepared = Self::prepare(candidate)?;
        let publication =
            self.start_publication_transaction(update_guard, prepared, ConfigPersistence::Save);
        Self::await_publication(publication).await?;
        Ok(result)
    }

    fn start_publication_transaction(
        &self,
        update: tokio::sync::OwnedMutexGuard<()>,
        prepared: PreparedConfig,
        persistence: ConfigPersistence,
    ) -> oneshot::Receiver<Result<(), ConfigPublicationError>> {
        let config_store = Arc::clone(&self.config_store);
        let raw_config = Arc::clone(&self.raw_config);
        let runtime_services = Arc::clone(&self.runtime_services);
        let event_bus = self.event_bus.read().clone();
        let extension_runner = Arc::clone(&self.extension_runner);
        let extension_working_dir = self.extension_working_dir.clone();
        let transport_profile = self.transport_profile.clone();
        let (result_tx, result_rx) = oneshot::channel();
        self.transactions.spawn(async move {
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
            let publication = AssertUnwindSafe(async move {
                if matches!(persistence, ConfigPersistence::Save)
                    && let Err(error) = config_store.save(&prepared.raw).await
                {
                    extension_candidate.abort().await;
                    return Err(ConfigPublicationError::Store(error));
                }
                extension_candidate
                    .commit_with(|extension_generation| {
                        Self::publish_to(
                            &raw_config,
                            &runtime_services,
                            prepared,
                            extension_generation,
                        );
                    })
                    .await;
                if let Some(event_bus) = event_bus.upgrade() {
                    event_bus.notify_extension_registry_changed();
                }
                Ok(())
            })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                tracing::error!(
                    "config publication panicked after ownership transfer; aborting to avoid \
                     mixed generations"
                );
                std::process::abort();
            });
            Self::report_publication_result(result_tx, publication);
        });
        result_rx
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
            Err(_) => Err(ConfigUpdateError::Transaction(
                ConfigTransactionError::RuntimeStopped,
            )),
        }
    }

    pub async fn apply_loaded_config(&self, config: Config) -> Result<(), PreparedConfigError> {
        let update = Arc::clone(&self.update_lock).lock_owned().await;
        let prepared = Self::prepare(config)?;
        let publication = self.start_publication_transaction(
            update,
            prepared,
            ConfigPersistence::AlreadyPersisted,
        );
        Self::await_publication(publication).await
    }

    pub(crate) async fn initialize_extensions_from_effective(
        &self,
    ) -> Result<(), PreparedConfigError> {
        let update = Arc::clone(&self.update_lock).lock_owned().await;
        let prepared = PreparedConfig {
            raw: self.raw_config_snapshot(),
            effective: (*self.read_effective()).clone(),
            llm: self.read_llm_provider(),
        };
        let publication = self.start_publication_transaction(
            update,
            prepared,
            ConfigPersistence::AlreadyPersisted,
        );
        Self::await_publication(publication).await
    }

    pub(crate) async fn reload_extensions(&self) -> Result<(), PreparedConfigError> {
        let update = Arc::clone(&self.update_lock).lock_owned().await;
        let prepared = Self::prepare(self.raw_config_snapshot())?;
        let publication = self.start_publication_transaction(
            update,
            prepared,
            ConfigPersistence::AlreadyPersisted,
        );
        Self::await_publication(publication).await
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
        prepare_extension_generation(
            extension_runner,
            &ExtensionLoadContext {
                working_dir: Some(extension_working_dir.to_string_lossy().into_owned()),
                host_router: Some(extension_runner.host_router()),
                transport_profile: transport_profile.clone(),
            },
            &[&bundled_source, &disk_source],
            &prepared.effective.extensions.extension_configs,
        )
        .await
        .map_err(|errors| ConfigPublicationError::ExtensionCandidate(errors.join("; ")))
    }

    fn prepare<E>(config: Config) -> Result<PreparedConfig, ConfigUpdateError<E>> {
        let effective = config
            .clone()
            .into_effective()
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
        raw_config: &RwLock<Config>,
        runtime_services: &SessionRuntimeServices,
        prepared: PreparedConfig,
        extension_generation: u64,
    ) {
        let pool = Arc::new(GenerationProviderPool::new(
            prepared.raw.clone(),
            prepared.effective.clone(),
            Arc::clone(&prepared.llm),
        ));
        runtime_services.publish_runtime_generation_for_extension_with_resolver(
            prepared.effective,
            prepared.llm,
            extension_generation,
            pool,
        );
        *raw_config.write() = prepared.raw;
    }

    pub(crate) async fn drain_transactions(&self) {
        let _update = Arc::clone(&self.update_lock).lock_owned().await;
        self.transactions.drain().await;
    }
}

#[cfg(test)]
mod tests;
