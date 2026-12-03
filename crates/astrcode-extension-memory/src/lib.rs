//! astrcode-extension-memory — 持久化记忆扩展。
//!
//! - **用户记忆**（跨项目）：runtime 归属的 extension data 根目录（`user_pref`）
//! - **项目记忆**：同一根目录下的 `projects/<key>/`
//! - `memory_index.json`：结构化索引（BM25/子串搜索；相似条目 upsert）
//! - **SessionStart** / **`memory_save` 后**：从有变化的 rollout 批量提取，更新 MEMORY.md
//! - **PromptBuild**：全量用户偏好（SessionStart 预加载快照，session 内只读）
//! - **TurnEnd**：按当轮对话召回项目事实；下一 turn 首次 LLM 请求时注入
//! - LLM 工具：`memory_save` / `memory_delete`

mod config;
mod handlers;
mod index;
mod pipeline;
mod prompts;
mod scope;
mod service;
mod store;
mod turn_recall;
mod workers;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::{custom_event, manifest},
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionConfig, ExtensionConfigUpdate,
        ExtensionError, ExtensionManifest, ExtensionStartContext, ExtensionStopContext, HookMode,
        LifecycleEvent, Registrar, WorkbenchAsset, WorkbenchView,
    },
};
use handlers::{
    MemoryDeleteHandler, MemoryListHandler, MemoryRecallHandler, MemorySaveHandler,
    MemorySessionStartHandler,
};
use parking_lot::RwLock;
use serde_json::Value;
use store::MemoryStorePool;
use turn_recall::{
    MemoryProjectRecallDeliveryProvider, MemoryProjectRecallTurnEndHandler, SessionPrefsCache,
};

use crate::config::MemoryConfig;

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

/// 返回记忆扩展；所需宿主能力在标准 `start()` 生命周期中取得。
pub fn extension() -> Arc<dyn Extension> {
    let store_pool = Arc::new(MemoryStorePool::new());
    let session_prefs = Arc::new(SessionPrefsCache::default());
    Arc::new(MemoryExtension {
        store_pool,
        workers: Arc::new(workers::MemoryWorkers::default()),
        session_prefs,
        config: Arc::new(RwLock::new(MemoryConfig::default())),
    })
}

/// Validate a candidate configuration without constructing extension runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    MemoryConfig::from_extension_config(config).map(|_| ())
}

struct MemoryExtension {
    store_pool: Arc<MemoryStorePool>,
    workers: Arc<workers::MemoryWorkers>,
    session_prefs: Arc<SessionPrefsCache>,
    config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl Extension for MemoryExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(config::EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::Model)
            .capability(ExtensionCapability::SessionInspect)
            .capability(ExtensionCapability::EmitCustomEvents)
            .capability(ExtensionCapability::ProviderRequest)
            .build()
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        Some(config::config_view(raw, enabled))
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        Some(config::apply_config_update(
            current,
            patch,
            currently_enabled,
        ))
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let data_dir = ctx.paths().global_data_dir().ok_or_else(|| {
            ExtensionError::Internal("memory extension data directory is unavailable".into())
        })?;
        self.store_pool
            .set_root(data_dir.to_path_buf())
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        let model_available = ctx.host().models()?.available()?;
        if !model_available {
            return Err(ExtensionError::Internal(
                "memory extension requires a configured model provider".into(),
            ));
        }
        *self.config.write() = MemoryConfig::from_extension_config(ctx.config())?;
        self.workers.start(
            ctx.tasks(),
            self.store_pool.clone(),
            ctx.host().clone(),
            self.config.clone(),
            self.session_prefs.clone(),
        )?;
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.session_prefs.reset();
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        reg.service(
            service::MEMORY_LIST_SERVICE,
            Arc::new(service::MemoryListService {
                store_pool: self.store_pool.clone(),
            }),
        );
        reg.declare_custom_event(custom_event(handlers::MEMORY_CREATED_EVENT_TYPE).build());
        reg.declare_custom_event(custom_event(handlers::MEMORY_DELETED_EVENT_TYPE).build());

        reg.tool(
            handlers::memory_save_definition(),
            Arc::new(MemorySaveHandler {
                workers: self.workers.clone(),
                config: self.config.clone(),
            }),
        );
        reg.tool(
            handlers::memory_delete_definition(),
            Arc::new(MemoryDeleteHandler {
                workers: self.workers.clone(),
            }),
        );
        reg.tool(
            handlers::memory_list_definition(),
            Arc::new(MemoryListHandler {
                store_pool: self.store_pool.clone(),
            }),
        );
        reg.on_prompt_build(
            0,
            Arc::new(MemoryRecallHandler {
                store_pool: self.store_pool.clone(),
                session_prefs: self.session_prefs.clone(),
            }),
        );
        reg.on_provider_contribution(
            40,
            Arc::new(MemoryProjectRecallDeliveryProvider {
                config: self.config.clone(),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::TurnEnd,
            HookMode::NonBlocking,
            0,
            Arc::new(MemoryProjectRecallTurnEndHandler {
                store_pool: self.store_pool.clone(),
                config: self.config.clone(),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionStart,
            HookMode::NonBlocking,
            0,
            Arc::new(MemorySessionStartHandler {
                workers: self.workers.clone(),
                config: self.config.clone(),
            }),
        );
        reg.workbench_view(
            WorkbenchView::webview("memory", "持久化记忆", "/index.html")
                .icon("spark")
                .order(40),
        );
        reg.workbench_asset(WorkbenchAsset::html("/index.html", UI_INDEX_HTML));
        reg.workbench_asset(WorkbenchAsset::js("/app.js", UI_APP_JS));
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::Registrar;

    use super::*;

    #[test]
    fn memory_extension_registers_workbench_view_and_assets() {
        let ext = extension();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar.finish(ext.manifest()).unwrap();
        assert_eq!(registrations.workbench_views().len(), 1);
        assert_eq!(registrations.workbench_views()[0].id, "memory");
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|asset| asset.path == "/index.html")
        );
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|asset| asset.path == "/app.js")
        );
    }
}
