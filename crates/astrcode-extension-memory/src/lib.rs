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

#[doc(hidden)]
#[cfg(feature = "testing")]
pub mod bench_support {
    use std::{collections::HashSet, path::Path};

    use crate::{
        db::MemoryDb,
        memory_index::{MultiNamespaceIndexCache, NamespaceIndex, RecallRequest, execute_recall},
        model::{
            MemoryDomain, MemoryKind, MemorySource, OWNER_NAMESPACE, RecallMode, UpsertMemoryInput,
        },
    };

    pub struct BenchFixture {
        db: MemoryDb,
        cache: MultiNamespaceIndexCache,
        ids: Vec<String>,
        query_vector: Vec<f32>,
    }

    impl BenchFixture {
        pub fn seed(dir: &Path, count: usize, with_vectors: bool, dims: usize) -> Self {
            let db = MemoryDb::open(dir).expect("open bench memory db");
            let topics = [
                "rust compiler borrow checker lifetime inference optimization",
                "sqlite wal checkpoint busy timeout prepared statement cache",
                "typescript react virtualized timeline scroll memoization",
                "distributed consensus raft leader election heartbeat latency",
                "数据库索引查询优化与事务并发控制策略",
                "前端渲染性能分析与增量流式状态归约设计",
                "内存管理零拷贝序列化和分块压缩算法",
                "异步运行时任务调度通道批处理与背压控制",
            ];
            let mut ids = Vec::with_capacity(count);
            for i in 0..count {
                let topic = topics[i % topics.len()];
                let content = format!(
                    "note #{i:04} module_{m} {topic} variant_{v} details about component_{c}",
                    m = i % 37,
                    v = i % 13,
                    c = i % 53,
                );
                let outcome = db
                    .upsert_memory(UpsertMemoryInput {
                        namespace: OWNER_NAMESPACE.to_owned(),
                        kind: MemoryKind::Episodic,
                        domain: MemoryDomain::ProjectCtx,
                        subject_id: OWNER_NAMESPACE.to_owned(),
                        actor_id: None,
                        memory_key: None,
                        content,
                        importance: ((i % 9) + 1) as u8,
                        confidence: 0.9,
                        source: MemorySource::Manual,
                        soft_inferred: false,
                        occurred_at: None,
                        raw_ref: None,
                        replaces: None,
                        entities: vec![format!("component_{}", i % 53)],
                        triples: Vec::new(),
                    })
                    .expect("seed memory");
                ids.push(outcome.id);
            }
            let mut query_vector = vec![0.0_f32; dims];
            if with_vectors && dims > 0 {
                let model_id = "bench-embed-v1";
                for (i, id) in ids.iter().enumerate() {
                    let v = synthetic_unit_vec(i, dims);
                    db.upsert_vector(id, model_id, &v).expect("seed vector");
                }
                query_vector = synthetic_unit_vec(0, dims);
            }
            let cache = MultiNamespaceIndexCache::default();
            if with_vectors {
                cache.set_active_model_id(Some("bench-embed-v1".to_owned()));
            }
            Self {
                db,
                cache,
                ids,
                query_vector,
            }
        }

        pub fn upsert_distinct(&self, seq: usize) -> String {
            self.db
                .upsert_memory(UpsertMemoryInput {
                    namespace: OWNER_NAMESPACE.to_owned(),
                    kind: MemoryKind::Episodic,
                    domain: MemoryDomain::ProjectCtx,
                    subject_id: OWNER_NAMESPACE.to_owned(),
                    actor_id: None,
                    memory_key: None,
                    content: format!(
                        "unique bench observation {seq} covering bespoke_subsystem_{seq} telemetry"
                    ),
                    importance: 6,
                    confidence: 0.9,
                    source: MemorySource::Manual,
                    soft_inferred: false,
                    occurred_at: None,
                    raw_ref: None,
                    replaces: None,
                    entities: Vec::new(),
                    triples: Vec::new(),
                })
                .expect("upsert distinct")
                .id
        }

        pub fn upsert_exact_duplicate(&self) -> String {
            self.db
                .upsert_memory(UpsertMemoryInput {
                    namespace: OWNER_NAMESPACE.to_owned(),
                    kind: MemoryKind::Episodic,
                    domain: MemoryDomain::ProjectCtx,
                    subject_id: OWNER_NAMESPACE.to_owned(),
                    actor_id: None,
                    memory_key: None,
                    content: "note #0000 module_0 rust compiler borrow checker lifetime inference \
                              optimization variant_0 details about component_0"
                        .to_owned(),
                    importance: 6,
                    confidence: 0.9,
                    source: MemorySource::Manual,
                    soft_inferred: false,
                    occurred_at: None,
                    raw_ref: None,
                    replaces: None,
                    entities: Vec::new(),
                    triples: Vec::new(),
                })
                .expect("upsert duplicate")
                .id
        }

        pub fn hard_delete(&self, id: &str) {
            let _ = self
                .db
                .soft_delete_memories(OWNER_NAMESPACE, Some(&[id.to_owned()]), None, true)
                .expect("hard delete bench memory");
        }

        pub fn write_vector_batch(&self, batch_size: usize, dims: usize) {
            let model_id = "bench-backfill-v1";
            let count = batch_size.min(self.ids.len());
            let vec = synthetic_unit_vec(7, dims);
            let pairs: Vec<(String, Vec<f32>)> = self.ids[..count]
                .iter()
                .map(|id| (id.clone(), vec.clone()))
                .collect();
            self.db
                .upsert_vectors_batch(model_id, &pairs)
                .expect("upsert vector batch");
        }

        pub fn warm_index(&self) {
            let _ = self
                .cache
                .get_or_load(&self.db, OWNER_NAMESPACE)
                .expect("warm index");
        }

        pub fn build_cold_index(&self, with_vectors: bool) -> usize {
            let model = with_vectors.then_some("bench-embed-v1");
            NamespaceIndex::build(&self.db, OWNER_NAMESPACE, model)
                .expect("build cold index")
                .slot_notes
                .len()
        }

        pub fn recall_auto(&self, query: &str, use_vector: bool) -> usize {
            let namespaces = [OWNER_NAMESPACE.to_owned()];
            let cooled = HashSet::new();
            let out = execute_recall(
                &self.db,
                &self.cache,
                RecallRequest {
                    namespaces: &namespaces,
                    query,
                    query_vector: use_vector.then_some(self.query_vector.as_slice()),
                    mode: RecallMode::Auto,
                    limit: 8,
                    max_chars: 4_000,
                    min_query_chars: 2,
                    min_score: 0.15,
                    cooled_down_ids: &cooled,
                    include_debug: false,
                },
            )
            .expect("auto recall");
            out.items.len()
        }

        pub fn recall_explicit(&self, query: &str, use_vector: bool) -> usize {
            let namespaces = [OWNER_NAMESPACE.to_owned()];
            let cooled = HashSet::new();
            let out = execute_recall(
                &self.db,
                &self.cache,
                RecallRequest {
                    namespaces: &namespaces,
                    query,
                    query_vector: use_vector.then_some(self.query_vector.as_slice()),
                    mode: RecallMode::Explicit,
                    limit: 12,
                    max_chars: 0,
                    min_query_chars: 1,
                    min_score: 0.0,
                    cooled_down_ids: &cooled,
                    include_debug: false,
                },
            )
            .expect("explicit recall");
            out.items.len()
        }
    }

    fn synthetic_unit_vec(seed: usize, dims: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(dims);
        let mut norm_sq = 0.0_f32;
        for d in 0..dims {
            let val = (((seed * 31 + d * 17) % 97) as f32 - 48.0) / 48.0;
            norm_sq += val * val;
            v.push(val);
        }
        let inv = norm_sq.sqrt().max(1e-6).recip();
        for x in &mut v {
            *x *= inv;
        }
        v
    }
}

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::manifest,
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
    MemorySessionDeletedHandler, MemorySessionStartHandler, MemorySoulHandler,
    MemoryTraceRawHandler, MemoryTurnEndHandler,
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
        // ─── Plugin Services (Reusable `memory.*@1`) ────────────────────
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
        reg.tool(
            handlers::memory_search_definition(),
            Arc::new(MemorySearchHandler {
                engine: Arc::clone(&self.engine),
            }),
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
        reg.on_lifecycle(
            LifecycleEvent::SessionDeleted,
            HookMode::NonBlocking,
            0,
            Arc::new(MemorySessionDeletedHandler {
                engine: Arc::clone(&self.engine),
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
