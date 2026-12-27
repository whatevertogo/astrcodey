//! 服务器引导模块 — 从配置组装所有服务。
//!
//! 负责在启动时初始化所有核心组件：LLM 提供者、提示词组装器、
//! 会话管理器、扩展运行器和上下文窗口设置。

use std::{path::PathBuf, sync::Arc, time::Duration};

use astrcode_core::{
    config::{Config, ConfigStore, EffectiveConfig, merge_overlay},
    runtime_ports::{
        HostSandboxConfigError, HostSandboxConfigPort, HostSandboxConfigSnapshot,
        HostSandboxConfigUpdate,
    },
    sandbox::{DEFAULT_DENIED_READ_PATH_SPECS, DEFAULT_PROTECTED_SUBPATHS, SandboxSection},
    tool::SessionOperations,
    transport::TransportProfile,
};
use astrcode_extensions::{
    host_router::{HostBackends, build_host_router_with_public_http_dispatcher},
    runner::ExtensionRunner,
};
use astrcode_session::SessionRuntimeServices;
use astrcode_storage::{EventReader, SessionReader, SessionStore, config_store::FileConfigStore};

use crate::session_manager::SessionResourceCleanup;

mod config_resolve;
mod runtime_app;

pub use runtime_app::RuntimeApp;

fn apply_approval_mode_bootstrap_options(
    config: &mut astrcode_core::config::Config,
    opts: &BootstrapOptions,
) {
    if let Some(mode) = opts.approval_mode_override {
        config.runtime.approval_mode = Some(mode.as_str().into());
        return;
    }
    if config.runtime.approval_mode.is_none()
        && let Some(mode) = opts.default_approval_mode_if_unset
    {
        config.runtime.approval_mode = Some(mode.as_str().into());
    }
}

/// 加载全局配置、合并项目 overlay、应用启动选项（与 [`bootstrap_with`] / 热重载共用）。
pub async fn load_merged_config(
    config_store: &dyn ConfigStore,
    opts: &BootstrapOptions,
) -> Result<astrcode_core::config::Config, astrcode_core::config::ConfigStoreError> {
    let mut config = config_store.load().await?;
    let cwd = opts
        .working_dir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if let Some(overlay) = config_store.load_overlay(&cwd.to_string_lossy()).await? {
        config = merge_overlay(config, overlay);
    }
    apply_approval_mode_bootstrap_options(&mut config, opts);
    Ok(config)
}

use crate::{
    config_manager::{ConfigManager, ConfigUpdateError},
    session_manager::SessionManager,
    session_operations::ServerSessionOperations,
    turn_scheduler::TurnScheduler,
};

// ─── ServerRuntime ───────────────────────────────────────────────────────

/// 启动时组装的所有服务集合，按领域分组。
///
/// 这是服务器运行时的核心容器，持有所有共享服务的引用。
/// 各组件通过 `Arc` 共享，支持并发访问。
pub struct ServerRuntime {
    pub(crate) event_store: Arc<dyn SessionStore>,
    pub(crate) uses_in_memory_store: bool,
    pub(crate) config_manager: Arc<ConfigManager>,
    pub(crate) session_manager: Arc<SessionManager>,
    pub(crate) scheduler: Arc<TurnScheduler>,
    pub(crate) extension_runner: Arc<ExtensionRunner>,
    pub(crate) runtime_services: Arc<SessionRuntimeServices>,
    pub(crate) transport_profile: TransportProfile,
    pub(crate) startup_working_dir: PathBuf,
    pub(crate) shutdown_token: tokio_util::sync::CancellationToken,
}

impl ServerRuntime {
    pub fn event_store(&self) -> &Arc<dyn SessionStore> {
        &self.event_store
    }

    /// 显式返回本运行时是否使用注入的测试/内存事件存储，避免依赖 `#[cfg(feature = "testing")]`
    /// 静默切换持久化后端。
    pub fn uses_in_memory_store(&self) -> bool {
        self.uses_in_memory_store
    }

    pub fn config_manager(&self) -> &Arc<ConfigManager> {
        &self.config_manager
    }

    pub fn session_manager(&self) -> &Arc<SessionManager> {
        &self.session_manager
    }

    pub fn scheduler(&self) -> &Arc<TurnScheduler> {
        &self.scheduler
    }

    pub fn extension_runner(&self) -> &Arc<ExtensionRunner> {
        &self.extension_runner
    }

    pub fn runtime_services(&self) -> &Arc<SessionRuntimeServices> {
        &self.runtime_services
    }

    pub fn transport_profile(&self) -> &TransportProfile {
        &self.transport_profile
    }

    pub fn startup_working_dir(&self) -> &PathBuf {
        &self.startup_working_dir
    }

    pub fn shutdown_token(&self) -> &tokio_util::sync::CancellationToken {
        &self.shutdown_token
    }
}

// ─── Bootstrap ───────────────────────────────────────────────────────────

/// 引导选项，支持自定义配置路径和工作目录，主要用于测试。
#[derive(Default)]
pub struct BootstrapOptions {
    /// 自定义配置文件路径，为 None 时使用默认路径
    pub config_path: Option<std::path::PathBuf>,
    /// 自定义工作目录，为 None 时使用当前目录
    pub working_dir: Option<std::path::PathBuf>,
    /// 当 `runtime.approvalMode` 未设置时使用的审批模式（CLI/TUI 进程内启动默认为 Yolo）。
    pub default_approval_mode_if_unset: Option<astrcode_core::permission::ApprovalMode>,
    /// 强制覆盖 `runtime.approvalMode`（如 CLI `--yolo` / `--manual`）。
    pub approval_mode_override: Option<astrcode_core::permission::ApprovalMode>,
    /// 当前 host transport 实际提供的 ingress features。
    pub transport_profile: TransportProfile,
    /// 可选注入的事件存储（主要用于测试指定 `InMemoryEventStore`）；为 `None` 时始终使用磁盘仓库。
    pub event_store: Option<Arc<dyn SessionStore>>,
}

/// 使用指定选项引导服务器运行时。
///
/// 这个函数只负责“把长期共享服务装起来”，不会为某个会话创建工具表。
/// 工具表现在是 session 级快照，由 `SessionManager` 在创建/恢复 session 时
/// 按对应 working_dir 单独构建。
///
/// 启动顺序：
/// 1. 加载并解析配置
/// 2. 确定启动工作目录
/// 3. 初始化存储后端
/// 4. 创建空的扩展运行器
/// 5. 组装 ConfigManager（内部构建 providers 与 context assembler）
/// 6. 创建 turn scheduler 与 session ops
/// 7. 加载扩展（从 runtime services 获取 LLM 与 session ops）
/// 8. 返回共享运行时容器
pub async fn bootstrap_with(opts: BootstrapOptions) -> Result<ServerRuntime, BootstrapError> {
    // 1. 读取配置并解析成 EffectiveConfig。
    //
    // `config_path` 只在测试或嵌入式启动时传入；正常运行使用默认配置路径。
    // `into_effective()` 会把默认值、用户配置和环境变量等合并成最终只读配置。
    let config_store = if let Some(ref path) = opts.config_path {
        FileConfigStore::new(path.clone())
    } else {
        FileConfigStore::default_path()
    };
    let config = load_merged_config(&config_store, &opts).await?;

    // 2. 确定当前项目工作目录（用于项目级 config 覆盖与扩展发现）。
    let cwd = opts
        .working_dir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let effective = config_resolve::resolve_effective_config(&config_store, &config).await;

    // 3. 初始化事件存储：除非调用方显式注入（如测试传入 `InMemoryEventStore`），始终使用磁盘仓库。
    let uses_in_memory_store = opts.event_store.is_some();
    let event_store: Arc<dyn SessionStore> = opts.event_store.unwrap_or_else(|| {
        Arc::new(astrcode_storage::session_repo::FileSystemSessionRepository::new())
    });

    // 4. 创建空的扩展运行器。
    //
    // 先创建空 runner，后续加载 extensions 填充它。
    // ConfigManager 持有 Arc 引用，加载后的扩展对已创建的 session 立即可见。
    let extension_runner = Arc::new(ExtensionRunner::new(Duration::from_secs(30)));

    // 5. 组装 ConfigManager 与 session runtime services。
    //
    // ConfigManager 内部从 effective 构建 providers，不需要外部注入。
    // 二者共享同一份 effective/llm_provider 存储，配置写入直接更新 runtime services。
    let (config_manager, runtime_services) =
        crate::config_manager::ConfigManager::from_loaded_config(
            Arc::new(config_store),
            config,
            effective,
            Arc::clone(&extension_runner),
            cwd.clone(),
            opts.transport_profile.clone(),
        )?;
    let config_manager = Arc::new(config_manager);

    // 6. 创建 session manager、turn scheduler 与 session ops。
    let session_manager = Arc::new(SessionManager::new(
        Arc::clone(&event_store),
        Arc::clone(&runtime_services),
        vec![Arc::new(HostResourceCleanup {
            runner: Arc::downgrade(&extension_runner),
        })],
    ));
    config_manager.bind_event_bus(session_manager.event_bus());
    bind_extension_runtime_change_publisher(&extension_runner, &runtime_services, &session_manager);

    let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
    let session_ops: Arc<dyn SessionOperations> = Arc::new(ServerSessionOperations {
        session_manager: Arc::clone(&session_manager),
        scheduler: Arc::clone(&scheduler),
    });
    extension_runner.bind_session_ops(Arc::clone(&session_ops));

    // 7. 加载扩展。
    // Weak reference avoids an `ExtensionRunner -> HostRouter -> ConfigManager -> ExtensionRunner`
    // Arc cycle during `RuntimeApp` shutdown.
    let sandbox_config: Arc<dyn HostSandboxConfigPort> = Arc::new(
        ConfigManagerSandboxConfigPort::new(Arc::downgrade(&config_manager)),
    );
    bind_extension_host_router(
        &extension_runner,
        &runtime_services,
        Arc::clone(&event_store),
        &cwd,
        Some(sandbox_config),
    );
    config_manager
        .initialize_extensions_from_effective()
        .await
        .map_err(|error| BootstrapError::Extension(error.to_string()))?;

    // 8. 返回运行时容器（非测试引导路径在后台按停机令牌拉取上游 `/models` 限制，不阻塞启动）。
    let shutdown_token = tokio_util::sync::CancellationToken::new();
    if opts.config_path.is_none() {
        config_manager.enable_remote_model_limit_discovery(shutdown_token.child_token());
    }
    Ok(ServerRuntime {
        event_store,
        uses_in_memory_store,
        config_manager,
        session_manager,
        scheduler,
        extension_runner,
        runtime_services,
        transport_profile: opts.transport_profile,
        startup_working_dir: cwd,
        shutdown_token,
    })
}

/// 引导过程中可能出现的错误。
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("Config: {0}")]
    Config(#[from] astrcode_core::config::ConfigStoreError),
    #[error("LLM provider: {0}")]
    Llm(#[from] astrcode_core::llm::LlmError),
    #[error("Extension runtime: {0}")]
    Extension(String),
}

impl ServerRuntime {
    /// 停止所有扩展运行态任务。可重复调用。
    pub(crate) async fn shutdown_extensions(&self) {
        self.config_manager().drain_transactions().await;
        for error in self.extension_runner().shutdown().await {
            tracing::warn!("extension shutdown error: {error}");
        }
    }

    /// 按当前配置重载扩展集合；新 turn 会直接解析新的工具快照。
    pub async fn reload_extensions(&self) -> Vec<String> {
        self.config_manager()
            .reload_extensions()
            .await
            .err()
            .map(|error| vec![error.to_string()])
            .unwrap_or_default()
    }
}

fn bind_extension_runtime_change_publisher(
    extension_runner: &ExtensionRunner,
    runtime_services: &Arc<SessionRuntimeServices>,
    session_manager: &SessionManager,
) {
    let services = Arc::downgrade(runtime_services);
    let notifications = Arc::downgrade(session_manager.event_bus());
    extension_runner.bind_runtime_change_publisher(move |generation| {
        if let Some(services) = services.upgrade() {
            services.publish_extension_generation(generation);
        }
        if let Some(notifications) = notifications.upgrade() {
            notifications.notify_extension_registry_changed();
        }
    });
}

/// Mirrors the production runtime-change publisher wiring for integration tests.
#[cfg(any(test, feature = "testing"))]
pub fn bind_runtime_change_publisher_for_test(
    extension_runner: &ExtensionRunner,
    runtime_services: &Arc<SessionRuntimeServices>,
    session_manager: &SessionManager,
) {
    bind_extension_runtime_change_publisher(extension_runner, runtime_services, session_manager);
}

/// 将扩展加载到已有的 runner 中。
pub(crate) fn bind_extension_host_router(
    runner: &Arc<ExtensionRunner>,
    runtime_services: &SessionRuntimeServices,
    session_store: Arc<dyn SessionStore>,
    cwd: &std::path::Path,
    sandbox_config: Option<Arc<dyn HostSandboxConfigPort>>,
) {
    let working_dir = cwd.to_string_lossy().into_owned();
    let event_reader: Arc<dyn EventReader> = session_store.clone();
    let session_reader: Arc<dyn SessionReader> = session_store;
    let outbound_network = runner
        .outbound_network_service()
        .unwrap_or_else(astrcode_extensions::host_router::default_outbound_network_service);
    let host_router = build_host_router_with_public_http_dispatcher(
        HostBackends {
            default_llm: Some(runtime_services.live_llm()),
            model_resolver: Some(runtime_services.live_model_resolver()),
            event_reader: Some(event_reader),
            session_reader: Some(session_reader),
            default_working_dir: Some(working_dir.clone()),
            global_store_dir: Some(astrcode_core::config::defaults::astrcode_dir()),
            outbound_network: Some(outbound_network),
        },
        runner.public_http_dispatcher(),
    );
    host_router.update_sandbox_settings(runtime_services.read_effective().sandbox.clone());
    if let Some(sandbox_config) = sandbox_config {
        host_router.bind_sandbox_config(sandbox_config);
    }
    runner.bind_host_router(Arc::clone(&host_router));
}

struct ConfigManagerSandboxConfigPort {
    config_manager: std::sync::Weak<ConfigManager>,
}

impl ConfigManagerSandboxConfigPort {
    fn new(config_manager: std::sync::Weak<ConfigManager>) -> Self {
        Self { config_manager }
    }
}

fn build_sandbox_config_snapshot(
    raw: &Config,
    effective: &EffectiveConfig,
) -> HostSandboxConfigSnapshot {
    let section = raw.sandbox.as_ref();
    let writable_roots = section
        .and_then(|s| s.writable_roots.clone())
        .unwrap_or_default();
    let protected_subpaths = section
        .and_then(|s| s.protected_subpaths.clone())
        .unwrap_or_else(|| effective.sandbox.protected_subpaths.clone());
    let denied_read_paths = section
        .and_then(|s| s.denied_read_paths.clone())
        .unwrap_or_else(|| {
            DEFAULT_DENIED_READ_PATH_SPECS
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        });
    HostSandboxConfigSnapshot {
        approval_mode: effective.agent.approval_mode,
        mode: effective.sandbox.mode,
        network: effective.sandbox.network,
        escalation: effective.sandbox.escalation,
        writable_roots,
        protected_subpaths,
        denied_read_paths,
        fail_closed: effective.sandbox.fail_closed,
    }
}

fn matches_default_list(values: &[String], defaults: &[&str]) -> bool {
    values.len() == defaults.len()
        && values
            .iter()
            .zip(defaults.iter())
            .all(|(actual, expected)| actual == expected)
}

#[async_trait::async_trait]
impl HostSandboxConfigPort for ConfigManagerSandboxConfigPort {
    async fn snapshot(&self) -> Option<HostSandboxConfigSnapshot> {
        let config_manager = self.config_manager.upgrade()?;
        let (raw, effective) = config_manager.config_snapshot().await;
        Some(build_sandbox_config_snapshot(&raw, &effective))
    }

    async fn update(
        &self,
        patch: HostSandboxConfigUpdate,
    ) -> Result<HostSandboxConfigSnapshot, HostSandboxConfigError> {
        let config_manager = self.config_manager.upgrade().ok_or_else(|| {
            HostSandboxConfigError::Unavailable(
                "config manager is unavailable during runtime shutdown".to_owned(),
            )
        })?;
        config_manager
            .update_runtime_only_and_save::<(), std::convert::Infallible>(|candidate| {
                if let Some(approval_mode) = patch.approval_mode {
                    candidate.runtime.approval_mode = Some(approval_mode.as_str().to_owned());
                }
                let has_sandbox_patch = patch.mode.is_some()
                    || patch.network.is_some()
                    || patch.escalation.is_some()
                    || patch.writable_roots.is_some()
                    || patch.protected_subpaths.is_some()
                    || patch.denied_read_paths.is_some()
                    || patch.fail_closed.is_some();
                if has_sandbox_patch {
                    let section = candidate
                        .sandbox
                        .get_or_insert_with(SandboxSection::default);
                    if let Some(mode) = patch.mode {
                        section.mode = Some(mode);
                    }
                    if let Some(network) = patch.network {
                        section.network = Some(network);
                    }
                    if let Some(escalation) = patch.escalation {
                        section.escalation = Some(escalation);
                    }
                    if let Some(fail_closed) = patch.fail_closed {
                        section.fail_closed = Some(fail_closed);
                    }
                    if let Some(roots) = patch.writable_roots {
                        section.writable_roots = (!roots.is_empty()).then_some(roots);
                    }
                    if let Some(subpaths) = patch.protected_subpaths {
                        section.protected_subpaths =
                            (!matches_default_list(&subpaths, DEFAULT_PROTECTED_SUBPATHS))
                                .then_some(subpaths);
                    }
                    if let Some(denied) = patch.denied_read_paths {
                        section.denied_read_paths =
                            (!matches_default_list(&denied, DEFAULT_DENIED_READ_PATH_SPECS))
                                .then_some(denied);
                    }
                }
                Ok(())
            })
            .await
            .map_err(|error| match error {
                ConfigUpdateError::Mutation(infallible) => match infallible {},
                ConfigUpdateError::Resolve(_) | ConfigUpdateError::ExtensionValidation(_) => {
                    HostSandboxConfigError::InvalidInput(error.to_string())
                },
                ConfigUpdateError::Store(_) => HostSandboxConfigError::Io(error.to_string()),
                ConfigUpdateError::Provider(_)
                | ConfigUpdateError::ExtensionCandidate(_)
                | ConfigUpdateError::Transaction(_) => {
                    HostSandboxConfigError::Internal(error.to_string())
                },
            })?;
        let (raw, effective) = config_manager.config_snapshot().await;
        Ok(build_sandbox_config_snapshot(&raw, &effective))
    }
}

// ─── SessionResourceCleanup 实现 ────────────────────────────────────────

/// Session durable close 后统一释放 Extension Runtime 持有的瞬态资源。
struct HostResourceCleanup {
    runner: std::sync::Weak<ExtensionRunner>,
}

impl SessionResourceCleanup for HostResourceCleanup {
    fn cleanup(&self, session_id: &astrcode_core::types::SessionId) {
        if let Some(runner) = self.runner.upgrade() {
            runner.cleanup_session_resources(session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use astrcode_storage::config_store::FileConfigStore;

    use super::*;

    #[tokio::test]
    async fn load_merged_config_applies_toml_project_overlay() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        let config_path = home.join(".astrcode").join("config.toml");
        let overlay_path = workspace.join(".astrcode").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(overlay_path.parent().unwrap()).unwrap();
        std::fs::write(
            &config_path,
            r#"version = "1"
activeProfile = "base"
activeModel = "base-model"

[[profiles]]
name = "base"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "bearer"
baseUrl = "https://example.com"
apiKey = "test-key"

[[profiles.models]]
id = "base-model"
"#,
        )
        .unwrap();
        std::fs::write(
            &overlay_path,
            r#"activeProfile = "overlay"
activeModel = "overlay-model"

[[profiles]]
name = "overlay"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "bearer"
baseUrl = "https://overlay.example.com"
apiKey = "overlay-key"

[[profiles.models]]
id = "overlay-model"
"#,
        )
        .unwrap();
        let store = FileConfigStore::new(config_path);
        let opts = BootstrapOptions {
            working_dir: Some(workspace),
            ..BootstrapOptions::default()
        };

        let config = load_merged_config(&store, &opts).await.unwrap();

        assert_eq!(config.active_profile, "overlay");
        assert_eq!(config.active_model, "overlay-model");
        assert_eq!(config.profiles[0].name, "overlay");
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn bootstrap_with_falls_back_when_raw_config_is_unresolvable() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let config_path = root.path().join("config.toml");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            &config_path,
            r#"version = "1"
activeProfile = "missing-profile"
activeModel = "missing-model"
"#,
        )
        .unwrap();

        let runtime = bootstrap_with(BootstrapOptions {
            config_path: Some(config_path),
            working_dir: Some(workspace),
            event_store: Some(Arc::new(
                astrcode_storage::in_memory::InMemoryEventStore::new(),
            )),
            ..BootstrapOptions::default()
        })
        .await
        .expect("bootstrap should succeed using fallback effective config");

        assert_eq!(
            runtime
                .config_manager()
                .raw_config_snapshot()
                .active_profile,
            "missing-profile"
        );
        assert_eq!(
            runtime.config_manager().read_effective().llm.provider_kind,
            astrcode_core::config::LlmSettings::unconfigured().provider_kind
        );
        assert!(
            !runtime
                .extension_runner()
                .registry_snapshot()
                .await
                .extensions
                .is_empty()
        );

        runtime.shutdown_extensions().await;
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn runtime_app_shutdown_releases_extension_runner_and_event_bus_cycles() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let config_path = root.path().join("config.toml");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(&config_path, "version = \"1\"\n").unwrap();

        let runtime = bootstrap_with(BootstrapOptions {
            config_path: Some(config_path),
            working_dir: Some(workspace),
            event_store: Some(Arc::new(
                astrcode_storage::in_memory::InMemoryEventStore::new(),
            )),
            ..BootstrapOptions::default()
        })
        .await
        .expect("bootstrap should succeed");
        let runner_weak = Arc::downgrade(runtime.extension_runner());
        let event_bus_weak = Arc::downgrade(runtime.session_manager().event_bus());

        let app = RuntimeApp::new(Arc::new(runtime));
        app.shutdown().await;
        drop(app);

        assert!(
            runner_weak.upgrade().is_none(),
            "ExtensionRunner must be released after RuntimeApp shutdown and drop"
        );
        assert!(
            event_bus_weak.upgrade().is_none(),
            "RuntimeEventBus must be released after RuntimeApp shutdown and drop"
        );
    }
}
