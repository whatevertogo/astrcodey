#![forbid(unsafe_code)]

//! astrcode-extension-memory — Multi-user, reusable Personal & Coding Agent memory infrastructure.
//!
//! - Single-file SQLite authoritative storage (`memory.db`) with in-memory multi-view indexes
//!   (code-aware BM25, compact u32 CJK2 bigrams, model-isolated vector space, bi-temporal graph
//!   PPR)
//! - First-class objects: Soul, Profile (safety-isolated + snapshots/rollback), Semantic slots,
//!   Episodic timeline with Index-to-Raw pointers, Reflective lessons, and cross-session Memos
//! - Pluggable dual-route Embeddings (OpenAI-compatible/Ollama API + pure-Rust local `potion-i8`)
//! - Reusable versioned Plugin Services (`memory.*@1`) for downstream group/personal plugins
//! - 6-tab self-hosted Workbench Memory Console + Recall Debugger

mod config;
mod consolidation;
mod db;
mod embedding;
mod engine;
mod handlers;
mod http_api;
mod memory_index;
mod model;
mod profile;
mod prompts;
mod service;
mod tokenizer;
mod workers;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::{custom_event, manifest},
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionConfig, ExtensionConfigUpdate,
        ExtensionError, ExtensionHttpMethod, ExtensionHttpRoute, ExtensionManifest,
        ExtensionStartContext, ExtensionStopContext, HookMode, LifecycleEvent, Registrar,
        WorkbenchAsset, WorkbenchView,
    },
};
use engine::MemoryEngine;
use handlers::{
    MemoryDeleteHandler, MemoryMemoHandler, MemoryPostCompactHandler, MemoryPreCompactHandler,
    MemoryPromptBuildHandler, MemoryRealtimeRecallProvider, MemorySaveHandler, MemorySearchHandler,
    MemorySessionStartHandler, MemorySoulHandler, MemoryTraceRawHandler, MemoryTurnEndHandler,
};
use http_api::MemoryHttpHandler;
use parking_lot::RwLock;
use serde_json::Value;

use crate::config::MemoryConfig;

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

/// Returns the memory extension; host capabilities are bound during `start()`.
pub fn extension() -> Arc<dyn Extension> {
    let config = Arc::new(RwLock::new(MemoryConfig::default()));
    let engine = Arc::new(MemoryEngine::new(Arc::clone(&config)));
    Arc::new(MemoryExtension {
        engine,
        workers: Arc::new(workers::MemoryWorkers::default()),
        config,
    })
}

/// Validates a candidate configuration without constructing extension runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    MemoryConfig::from_extension_config(config).map(|_| ())
}

struct MemoryExtension {
    engine: Arc<MemoryEngine>,
    workers: Arc<workers::MemoryWorkers>,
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
            .capability(ExtensionCapability::EmitCustomEvents)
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
        let data_root = data_dir.to_path_buf();
        let host = ctx.host().clone();
        self.engine
            .run_blocking(move |eng| eng.initialize(data_root, Some(host)))
            .await?;
        self.workers.start(
            ctx.tasks(),
            Arc::clone(&self.engine),
            ctx.host().clone(),
            Arc::clone(&self.config),
        )?;
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.workers.stop();
        self.engine.shutdown();
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        // ─── Plugin Services (Legacy + Full Reusable `memory.*@1`) ──────
        reg.service(
            service::MEMORY_LIST_SERVICE,
            Arc::new(service::MemoryListService {
                engine: Arc::clone(&self.engine),
            }),
        );
        for key in [
            service::SVC_NAMESPACE_ENSURE,
            service::SVC_SESSION_BIND,
            service::SVC_RECORD_UPSERT,
            service::SVC_RECORD_DELETE,
            service::SVC_RECORD_RESTORE,
            service::SVC_RECORD_SET_STATUS,
            service::SVC_RECALL,
            service::SVC_RAW_TRACE,
            service::SVC_PROFILE_COMPILE,
            service::SVC_PROFILE_SNAPSHOTS,
            service::SVC_PROFILE_ROLLBACK,
            service::SVC_SOUL_GET,
            service::SVC_SOUL_UPDATE,
            service::SVC_MEMO_UPSERT,
            service::SVC_MEMO_LIST,
            service::SVC_MEMO_SET_STATUS,
            service::SVC_CONSOLIDATE_RUN,
        ] {
            reg.service(
                key,
                Arc::new(service::MemoryInfraService {
                    key,
                    engine: Arc::clone(&self.engine),
                    workers: Arc::clone(&self.workers),
                }),
            );
        }

        // ─── Custom Events ──────────────────────────────────────────────
        reg.declare_custom_event(custom_event(handlers::MEMORY_CREATED_EVENT_TYPE).build());
        reg.declare_custom_event(custom_event(handlers::MEMORY_DELETED_EVENT_TYPE).build());

        // ─── LLM Tools ──────────────────────────────────────────────────
        reg.tool(
            handlers::memory_save_definition(),
            Arc::new(MemorySaveHandler {
                engine: Arc::clone(&self.engine),
                workers: Arc::clone(&self.workers),
                config: Arc::clone(&self.config),
            }),
        );
        reg.tool(
            handlers::memory_delete_definition(),
            Arc::new(MemoryDeleteHandler {
                engine: Arc::clone(&self.engine),
            }),
        );
        let search_handler: Arc<dyn astrcode_extension_sdk::extension::ToolHandler> =
            Arc::new(MemorySearchHandler {
                engine: Arc::clone(&self.engine),
            });
        reg.tool(
            handlers::memory_search_definition(handlers::MEMORY_SEARCH_TOOL),
            Arc::clone(&search_handler),
        );
        reg.tool(
            handlers::memory_search_definition(handlers::MEMORY_LIST_TOOL),
            search_handler,
        );
        reg.tool(
            handlers::memory_trace_raw_definition(),
            Arc::new(MemoryTraceRawHandler {
                engine: Arc::clone(&self.engine),
            }),
        );
        reg.tool(
            handlers::memory_soul_definition(),
            Arc::new(MemorySoulHandler {
                engine: Arc::clone(&self.engine),
            }),
        );
        reg.tool(
            handlers::memory_memo_definition(),
            Arc::new(MemoryMemoHandler {
                engine: Arc::clone(&self.engine),
            }),
        );

        // ─── Lifecycle & Prompt/Provider Hooks ──────────────────────────
        reg.on_prompt_build(
            0,
            Arc::new(MemoryPromptBuildHandler {
                engine: Arc::clone(&self.engine),
            }),
        );
        reg.on_provider_contribution(
            40,
            Arc::new(MemoryRealtimeRecallProvider {
                engine: Arc::clone(&self.engine),
                config: Arc::clone(&self.config),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::TurnEnd,
            HookMode::NonBlocking,
            0,
            Arc::new(MemoryTurnEndHandler {
                engine: Arc::clone(&self.engine),
                workers: Arc::clone(&self.workers),
                config: Arc::clone(&self.config),
            }),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionStart,
            HookMode::NonBlocking,
            0,
            Arc::new(MemorySessionStartHandler {
                engine: Arc::clone(&self.engine),
                workers: Arc::clone(&self.workers),
                config: Arc::clone(&self.config),
            }),
        );
        reg.on_pre_compact(
            0,
            Arc::new(MemoryPreCompactHandler {
                workers: Arc::clone(&self.workers),
                config: Arc::clone(&self.config),
            }),
        );
        reg.on_post_compact(
            0,
            Arc::new(MemoryPostCompactHandler {
                engine: Arc::clone(&self.engine),
            }),
        );

        // ─── Self-Hosted Authenticated HTTP Console Routes ──────────────
        let http: Arc<dyn astrcode_extension_sdk::extension::ExtensionHttpHandler> =
            Arc::new(MemoryHttpHandler {
                engine: Arc::clone(&self.engine),
                workers: Arc::clone(&self.workers),
            });
        for (method, path, desc) in [
            (
                ExtensionHttpMethod::Get,
                "/overview",
                "Memory stats and embedding status",
            ),
            (
                ExtensionHttpMethod::Get,
                "/models",
                "List available host models for helper selection",
            ),
            (
                ExtensionHttpMethod::Get,
                "/namespaces",
                "List memory namespaces",
            ),
            (
                ExtensionHttpMethod::Post,
                "/namespaces",
                "Ensure a memory namespace",
            ),
            (ExtensionHttpMethod::Get, "/records", "List memory records"),
            (
                ExtensionHttpMethod::Post,
                "/records",
                "Create or upsert a memory record",
            ),
            (
                ExtensionHttpMethod::Patch,
                "/records",
                "Update a memory record",
            ),
            (
                ExtensionHttpMethod::Delete,
                "/records",
                "Soft-delete memory records",
            ),
            (
                ExtensionHttpMethod::Post,
                "/records/restore",
                "Restore a soft-deleted batch",
            ),
            (
                ExtensionHttpMethod::Post,
                "/records/status",
                "Change memory governance status",
            ),
            (
                ExtensionHttpMethod::Get,
                "/trash",
                "List undoable deletion batches",
            ),
            (
                ExtensionHttpMethod::Get,
                "/soul",
                "Read Soul document for namespace",
            ),
            (
                ExtensionHttpMethod::Put,
                "/soul",
                "Update Soul document for namespace",
            ),
            (
                ExtensionHttpMethod::Get,
                "/profile",
                "Compile profile and list version snapshots",
            ),
            (
                ExtensionHttpMethod::Post,
                "/profile/rebuild",
                "Rebuild and snapshot profile",
            ),
            (
                ExtensionHttpMethod::Post,
                "/profile/rollback",
                "Rollback profile to a prior version",
            ),
            (
                ExtensionHttpMethod::Get,
                "/memos",
                "List memos for namespace",
            ),
            (
                ExtensionHttpMethod::Post,
                "/memos",
                "Create or update a memo",
            ),
            (ExtensionHttpMethod::Patch, "/memos", "Change memo status"),
            (
                ExtensionHttpMethod::Post,
                "/debug/recall",
                "Run 4-signal recall debugger",
            ),
            (
                ExtensionHttpMethod::Get,
                "/embedding/status",
                "Inspect active embedding backend",
            ),
            (
                ExtensionHttpMethod::Post,
                "/embedding/test",
                "Test API embedding connectivity",
            ),
            (
                ExtensionHttpMethod::Post,
                "/embedding/download",
                "Download and build local potion caches",
            ),
            (
                ExtensionHttpMethod::Delete,
                "/embedding/local",
                "Delete local potion model caches and free disk",
            ),
            (
                ExtensionHttpMethod::Post,
                "/embedding/reindex",
                "Queue vector backfill",
            ),
            (
                ExtensionHttpMethod::Post,
                "/consolidate",
                "Queue incremental consolidation sweep",
            ),
            (
                ExtensionHttpMethod::Get,
                "/export",
                "Export memories as Markdown or JSONL",
            ),
        ] {
            reg.http_route(
                ExtensionHttpRoute::authenticated(method, path).description(desc),
                Arc::clone(&http),
            );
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
    fn memory_extension_registers_workbench_view_services_and_routes() {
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
        assert!(registrations.http_routes().len() >= 20);
    }
}
