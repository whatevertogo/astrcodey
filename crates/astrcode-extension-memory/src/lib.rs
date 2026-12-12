#![forbid(unsafe_code)]

//! `astrcode-extension-memory` (v2) — Unified memory extension for Personal & Coding Agents.
//!
//! Architecture:
//! - `store/`: per-DB SQLite storage (`memory.db` global + lazy `projects/<key>/memory.db`),
//!   forward-only migrations (`PRAGMA user_version`), single-writer queues with OCC, audit log,
//!   hard forget (`PRAGMA secure_delete = ON`), and JSONL export/import.
//! - `embedding/`: pluggable OpenAI/Ollama API + pure-Rust local int8 `potion-multilingual-128M`.
//! - `retrieval/`: two-column FTS5 (`bi` + `uni`, `contentless_delete = 1`, `fts5vocab('col')`),
//!   lazy in-memory int8 `VectorCache`, absolute gating (per-model cosine OR smoothed IDF coverage
//!   with IDF floor), RRF ranking, time-range filtering, and bi-temporal history chains.
//! - `access/`: fail-closed session lineage (`PromptBuild` + lazy `session_inspect.snapshot`),
//!   per-session tool policy, and `ServiceContext` scope ACL.
//! - `pipeline/`: per-scope canonical locking, coalescing extraction + reconciliation, H1
//!   `session_prefix` prompt-cache reuse, idle dream consolidation, and M6 code-ref verification.
//! - `policy/`: deterministic sectioned profiles (`manual` read-only), L1/L1.5/L2 formatting,
//!   and prompts.
//! - `surface/`: LLM tools, hooks, `memory.*@2` plugin services, and Workbench HTTP console.

mod access;
mod config;
mod embedding;
#[cfg(feature = "eval")]
pub mod eval;
mod model;
mod pipeline;
mod policy;
mod retrieval;
mod store;
mod surface;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionConfig, ExtensionConfigUpdate,
        ExtensionError, ExtensionManifest, ExtensionStartContext, ExtensionStopContext, HookMode,
        LifecycleEvent, Registrar, WorkbenchAsset, WorkbenchView,
    },
};
use parking_lot::RwLock;
use serde_json::Value;

use crate::{
    config::MemoryConfig,
    pipeline::MemoryRuntime,
    surface::{
        hooks::{
            MemoryBeforeProviderRequestHandler, MemoryPostCompactHandler,
            MemoryProjectDeletedHandler, MemoryPromptBuildHandler,
            MemoryProviderContributionHandler, MemorySessionDeletedHandler,
            MemorySessionShutdownHandler, MemoryTurnEndHandler,
        },
        http_api::{MemoryHttpHandler, console_routes},
        service::{ALL_V2_SERVICES, MemoryV2Service},
        tools::{
            HistorySearchHandler, MemoryForgetHandler, MemorySaveHandler, MemorySearchHandler,
            history_search_definition, memory_forget_definition, memory_save_definition,
            memory_search_definition,
        },
    },
};

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

/// Returns the Memory v2 extension; storage and workers bind during `start()`.
pub fn extension() -> Arc<dyn Extension> {
    let config = Arc::new(RwLock::new(MemoryConfig::default()));
    let runtime = Arc::new(MemoryRuntime::new(Arc::clone(&config)));
    Arc::new(MemoryExtension { runtime, config })
}

/// Validates candidate configuration without constructing runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    MemoryConfig::from_extension_config(config).map(|_| ())
}

struct MemoryExtension {
    runtime: Arc<MemoryRuntime>,
    config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl Extension for MemoryExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(config::EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::Model)
            .capability(ExtensionCapability::SessionHistory)
            .capability(ExtensionCapability::SessionInspect)
            .capability(ExtensionCapability::ProviderRequest)
            .capability(ExtensionCapability::NetworkClient)
            .capability(ExtensionCapability::AuthenticatedHttp)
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
        let model_available = ctx.host().models()?.available()?;
        if !model_available {
            return Err(ExtensionError::Internal(
                "memory extension requires a configured model provider".into(),
            ));
        }
        *self.config.write() = MemoryConfig::from_extension_config(ctx.config())?;
        self.runtime
            .start(data_dir.to_path_buf(), ctx.host().clone(), ctx.tasks())?;
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.runtime.stop().await;
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        // ─── Versioned Plugin Services (`memory.*@2`) ───────────────────
        for &key in ALL_V2_SERVICES {
            reg.service(
                key,
                Arc::new(MemoryV2Service {
                    key,
                    runtime: Arc::clone(&self.runtime),
                }),
            );
        }

        // ─── LLM Tools ──────────────────────────────────────────────────
        reg.tool(
            memory_save_definition(),
            Arc::new(MemorySaveHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.tool(
            memory_search_definition(),
            Arc::new(MemorySearchHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.tool(
            memory_forget_definition(),
            Arc::new(MemoryForgetHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.tool(
            history_search_definition(),
            Arc::new(HistorySearchHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );

        // ─── Prompt / Provider / Lifecycle Hooks ────────────────────────
        reg.on_prompt_build(
            0,
            Arc::new(MemoryPromptBuildHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_before_provider_request(
            HookMode::Blocking,
            10,
            Arc::new(MemoryBeforeProviderRequestHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_provider_contribution(
            40,
            Arc::new(MemoryProviderContributionHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::TurnEnd,
            HookMode::NonBlocking,
            0,
            Arc::new(MemoryTurnEndHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_post_compact(
            0,
            Arc::new(MemoryPostCompactHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionShutdown,
            HookMode::NonBlocking,
            0,
            Arc::new(MemorySessionShutdownHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionDeleted,
            HookMode::NonBlocking,
            0,
            Arc::new(MemorySessionDeletedHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::ProjectDeleted,
            HookMode::NonBlocking,
            0,
            Arc::new(MemoryProjectDeletedHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );

        // ─── Authenticated HTTP Console Routes ──────────────────────────
        let http: Arc<dyn astrcode_extension_sdk::extension::ExtensionHttpHandler> =
            Arc::new(MemoryHttpHandler {
                runtime: Arc::clone(&self.runtime),
            });
        for route in console_routes() {
            reg.http_route(route, Arc::clone(&http));
        }

        // ─── Workbench Console View & Assets ────────────────────────────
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
    fn memory_v2_extension_registers_services_tools_hooks_routes_and_workbench() {
        let ext = extension();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar.finish(ext.manifest()).unwrap();

        assert_eq!(registrations.services().len(), 5);
        assert_eq!(registrations.tools().len(), 4);
        assert_eq!(registrations.workbench_views().len(), 1);
        assert_eq!(registrations.workbench_views()[0].id, "memory");
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|a| a.path == "/index.html")
        );
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|a| a.path == "/app.js")
        );
        assert!(registrations.http_routes().len() >= 20);
    }
}
