//! Authenticated self-hosted HTTP routes for the `astrcode.memory` 6-tab Workbench console:
//! overview, records CRUD/undo/status, Soul/Profile/Snapshots/Memos, recall debugger,
//! helper model discovery, embedding test/download/reindex, and exports.

use std::{collections::HashMap, sync::Arc};

use astrcode_extension_sdk::extension::{
    ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse, HttpContext,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    config::{EmbeddingConfig, EmbeddingMode},
    consolidation,
    embedding::{
        ApiEmbeddingBackend, EmbeddingBackend, LocalModelDownloadState, delete_local_potion_assets,
    },
    engine::{MemoryEngine, db_err},
    model::{
        MemoStatus, MemoryDomain, MemoryKind, MemorySource, MemoryStatus, OWNER_NAMESPACE,
        RecallMode, UpsertMemoryInput, validate_namespace,
    },
    workers::MemoryWorkers,
};

pub(crate) struct MemoryHttpHandler {
    pub engine: Arc<MemoryEngine>,
    pub workers: Arc<MemoryWorkers>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for MemoryHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let req = ctx.request();
        let query = parse_query(req.query.as_deref());
        let body = req.body.clone();

        match (req.method, req.path.as_str()) {
            (ExtensionHttpMethod::Get, "/overview") => self.handle_overview().await,
            (ExtensionHttpMethod::Get, "/models") => self.handle_models().await,
            (ExtensionHttpMethod::Get, "/namespaces") => self.handle_list_namespaces().await,
            (ExtensionHttpMethod::Post, "/namespaces") => self.handle_create_namespace(body).await,
            (ExtensionHttpMethod::Get, "/records") => self.handle_list_records(&query).await,
            (ExtensionHttpMethod::Post, "/records") => self.handle_create_record(body).await,
            (ExtensionHttpMethod::Patch, "/records") => self.handle_update_record(body).await,
            (ExtensionHttpMethod::Delete, "/records") => self.handle_delete_records(body).await,
            (ExtensionHttpMethod::Post, "/records/restore") => {
                self.handle_restore_batch(body).await
            },
            (ExtensionHttpMethod::Post, "/records/status") => self.handle_set_status(body).await,
            (ExtensionHttpMethod::Get, "/trash") => self.handle_list_trash(&query).await,
            (ExtensionHttpMethod::Get, "/soul") => self.handle_get_soul(&query).await,
            (ExtensionHttpMethod::Put, "/soul") => self.handle_put_soul(body).await,
            (ExtensionHttpMethod::Get, "/profile") => self.handle_get_profile(&query).await,
            (ExtensionHttpMethod::Post, "/profile/rebuild") => {
                self.handle_rebuild_profile(body).await
            },
            (ExtensionHttpMethod::Post, "/profile/rollback") => {
                self.handle_rollback_profile(body).await
            },
            (ExtensionHttpMethod::Get, "/memos") => self.handle_list_memos(&query).await,
            (ExtensionHttpMethod::Post, "/memos") => self.handle_upsert_memo(body).await,
            (ExtensionHttpMethod::Patch, "/memos") => self.handle_memo_status(body).await,
            (ExtensionHttpMethod::Post, "/debug/recall") => self.handle_debug_recall(body).await,
            (ExtensionHttpMethod::Get, "/embedding/status") => self.handle_embedding_status().await,
            (ExtensionHttpMethod::Post, "/embedding/test") => {
                self.handle_embedding_test(body).await
            },
            (ExtensionHttpMethod::Post, "/embedding/download") => {
                self.handle_embedding_download(body).await
            },
            (ExtensionHttpMethod::Delete, "/embedding/local") => {
                self.handle_embedding_delete_local().await
            },
            (ExtensionHttpMethod::Post, "/embedding/reindex") => {
                self.handle_embedding_reindex().await
            },
            (ExtensionHttpMethod::Post, "/consolidate") => self.handle_consolidate(body).await,
            (ExtensionHttpMethod::Get, "/export") => self.handle_export(&query).await,
            _ => Ok(ExtensionHttpResponse::error(
                404,
                "not_found",
                format!("unknown memory route: {:?} {}", req.method, req.path),
            )),
        }
    }
}

impl MemoryHttpHandler {
    async fn handle_overview(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.engine.db()?;
        let stats = tokio::task::spawn_blocking(move || db.overview_stats().map_err(db_err))
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        let (embed_status, indexed, total) = self.engine.embedding_status()?;
        let backfill_running = self
            .engine
            .backfill_flag()
            .load(std::sync::atomic::Ordering::Relaxed);
        ok_json(json!({
            "stats": stats,
            "embedding": embed_status,
            "vectorCoverage": {
                "indexed": indexed,
                "total": total,
                "backfillRunning": backfill_running,
            }
        }))
    }

    async fn handle_models(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let Some(host) = self.engine.host() else {
            return ok_json(json!({ "models": [] }));
        };
        let models = match host.models() {
            Ok(client) => client
                .list_models()
                .await
                .map(|o| o.models)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let annotated: Vec<Value> = models
            .into_iter()
            .map(|m| {
                let lower = m.model_id.to_ascii_lowercase();
                let recommended_lightweight = lower.contains("flash")
                    || lower.contains("mini")
                    || lower.contains("haiku")
                    || lower.contains("nano")
                    || lower.contains("lite")
                    || lower.contains("small")
                    || lower.contains("3b")
                    || lower.contains("7b")
                    || lower.contains("8b");
                json!({
                    "profileName": m.profile_name,
                    "modelId": m.model_id,
                    "providerKind": m.provider_kind,
                    "recommendedLightweight": recommended_lightweight,
                })
            })
            .collect();
        ok_json(json!({ "models": annotated }))
    }

    async fn handle_list_namespaces(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.engine.db()?;
        let namespaces = tokio::task::spawn_blocking(move || db.list_namespaces().map_err(db_err))
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "namespaces": namespaces }))
    }

    async fn handle_create_namespace(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            #[serde(default)]
            display_name: Option<String>,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        if let Err(msg) = validate_namespace(&req.namespace) {
            return bad_request(msg);
        }
        let db = self.engine.db()?;
        let (info, created) = tokio::task::spawn_blocking(move || {
            db.ensure_namespace(
                &req.namespace,
                crate::config::EXTENSION_ID,
                req.display_name.as_deref(),
                None,
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "namespace": info, "created": created }))
    }

    async fn handle_list_records(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let ns = query
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
        let kind = query.get("kind").and_then(|s| MemoryKind::parse(s));
        let status = query.get("status").and_then(|s| MemoryStatus::parse(s));
        let include_invalid = query
            .get("includeInvalid")
            .is_some_and(|v| v == "true" || v == "1");
        let limit = query
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100)
            .clamp(1, 500);

        let db = self.engine.db()?;
        let records = tokio::task::spawn_blocking(move || {
            db.list_memories(&ns, kind, status, include_invalid, limit)
                .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "records": records }))
    }

    async fn handle_create_record(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default = "default_owner")]
            namespace: String,
            #[serde(default)]
            kind: Option<MemoryKind>,
            #[serde(default)]
            domain: Option<String>,
            #[serde(default)]
            memory_key: Option<String>,
            content: String,
            #[serde(default)]
            importance: Option<u8>,
            #[serde(default)]
            entities: Vec<String>,
        }
        fn default_owner() -> String {
            OWNER_NAMESPACE.to_owned()
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let eng = Arc::clone(&self.engine);
        let outcome = tokio::task::spawn_blocking(move || {
            eng.upsert_memory(UpsertMemoryInput {
                namespace: req.namespace,
                kind: req.kind.unwrap_or(MemoryKind::Semantic),
                domain: req
                    .domain
                    .as_deref()
                    .map(MemoryDomain::parse_or_legacy)
                    .unwrap_or(MemoryDomain::General),
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: req.memory_key,
                content: req.content,
                importance: req.importance.unwrap_or(7),
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: req.entities,
                triples: Vec::new(),
            })
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        self.workers.request_vector_backfill();
        ok_json(serde_json::to_value(outcome).unwrap_or_default())
    }

    async fn handle_update_record(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            id: String,
            content: String,
            #[serde(default)]
            domain: Option<String>,
            #[serde(default)]
            importance: Option<u8>,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let eng = Arc::clone(&self.engine);
        let updated = tokio::task::spawn_blocking(move || {
            let domain = req.domain.as_deref().map(MemoryDomain::parse_or_legacy);
            let rec = db
                .update_memory_content(
                    &req.namespace,
                    &req.id,
                    &req.content,
                    domain,
                    req.importance,
                )
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(rec)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        self.workers.request_vector_backfill();
        ok_json(json!({ "record": updated }))
    }

    async fn handle_delete_records(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            #[serde(default)]
            ids: Option<Vec<String>>,
            #[serde(default)]
            match_pattern: Option<String>,
            #[serde(default)]
            hard_delete: bool,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let eng = Arc::clone(&self.engine);
        let (batch_id, deleted) = tokio::task::spawn_blocking(move || {
            let res = db
                .soft_delete_memories(
                    &req.namespace,
                    req.ids.as_deref(),
                    req.match_pattern.as_deref(),
                    req.hard_delete,
                )
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(res)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({
            "batchId": batch_id,
            "deletedCount": deleted.len(),
        }))
    }

    async fn handle_restore_batch(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            batch_id: String,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let eng = Arc::clone(&self.engine);
        let restored = tokio::task::spawn_blocking(move || {
            let ids = db
                .restore_deletion_batch(&req.namespace, &req.batch_id)
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(ids)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "restoredIds": restored }))
    }

    async fn handle_set_status(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            id: String,
            status: MemoryStatus,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let eng = Arc::clone(&self.engine);
        let updated = tokio::task::spawn_blocking(move || {
            let rec = db
                .set_memory_status(&req.namespace, &req.id, req.status)
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(rec)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        if updated.status == MemoryStatus::Usable {
            self.workers.request_vector_backfill();
        }
        ok_json(json!({ "record": updated }))
    }

    async fn handle_list_trash(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let ns = query
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
        let db = self.engine.db()?;
        let batches =
            tokio::task::spawn_blocking(move || db.list_deletion_batches(&ns).map_err(db_err))
                .await
                .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "batches": batches }))
    }

    async fn handle_get_soul(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let ns = query
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
        let db = self.engine.db()?;
        let soul = tokio::task::spawn_blocking(move || db.get_soul(&ns).map_err(db_err))
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "soul": soul }))
    }

    async fn handle_put_soul(&self, body: Value) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default = "default_owner")]
            namespace: String,
            content: String,
        }
        fn default_owner() -> String {
            OWNER_NAMESPACE.to_owned()
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let soul = tokio::task::spawn_blocking(move || {
            db.update_soul(&req.namespace, &req.content, "webui", None)
                .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "soul": soul }))
    }

    async fn handle_get_profile(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let ns = query
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
        let eng = Arc::clone(&self.engine);
        let budget = self.engine.config().profile_budget_chars;
        let (compiled, snapshots) = tokio::task::spawn_blocking(move || {
            let db = eng.db()?;
            let compiled = eng.compile_profile_sync(&ns, &[], budget).map_err(db_err)?;
            let snaps = db.list_profile_snapshots(&ns).map_err(db_err)?;
            Ok::<_, ExtensionError>((compiled, snaps))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({
            "compiled": compiled,
            "snapshots": snapshots,
        }))
    }

    async fn handle_rebuild_profile(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default = "default_owner")]
            namespace: String,
            #[serde(default = "default_use_llm")]
            use_llm: bool,
        }
        fn default_owner() -> String {
            OWNER_NAMESPACE.to_owned()
        }
        const fn default_use_llm() -> bool {
            true
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let cfg = self.engine.config();
        let model = if req.use_llm {
            self.engine.host().and_then(|h| h.models().ok())
        } else {
            None
        };
        let snap = consolidation::rebuild_profile_snapshot(
            &self.engine,
            model.as_ref(),
            &req.namespace,
            "manual_rebuild",
            &cfg,
        )
        .await?;
        ok_json(json!({ "snapshot": snap }))
    }

    async fn handle_rollback_profile(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            target_version: u64,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let snap = tokio::task::spawn_blocking(move || {
            db.rollback_profile_snapshot(&req.namespace, req.target_version)
                .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "snapshot": snap }))
    }

    async fn handle_list_memos(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let ns = query
            .get("namespace")
            .cloned()
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());
        let status = query.get("status").and_then(|s| MemoStatus::parse(s));
        let db = self.engine.db()?;
        let memos =
            tokio::task::spawn_blocking(move || db.list_memos(&ns, status, 100).map_err(db_err))
                .await
                .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "memos": memos }))
    }

    async fn handle_upsert_memo(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default = "default_owner")]
            namespace: String,
            #[serde(default)]
            id: Option<String>,
            title: String,
            #[serde(default)]
            detail: String,
            #[serde(default = "default_prio")]
            priority: u8,
            #[serde(default)]
            due_at: Option<String>,
        }
        fn default_owner() -> String {
            OWNER_NAMESPACE.to_owned()
        }
        const fn default_prio() -> u8 {
            5
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let memo = tokio::task::spawn_blocking(move || {
            db.upsert_memo(
                &req.namespace,
                req.id.as_deref(),
                &req.title,
                &req.detail,
                req.priority,
                req.due_at.as_deref(),
                None,
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "memo": memo }))
    }

    async fn handle_memo_status(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespace: String,
            id: String,
            status: MemoStatus,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let db = self.engine.db()?;
        let memo = tokio::task::spawn_blocking(move || {
            db.set_memo_status(&req.namespace, &req.id, req.status)
                .map_err(db_err)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "memo": memo }))
    }

    async fn handle_debug_recall(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            namespaces: Vec<String>,
            query: String,
            #[serde(default = "default_mode")]
            mode: RecallMode,
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            min_score: Option<f32>,
        }
        fn default_mode() -> RecallMode {
            RecallMode::Auto
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let cfg = self.engine.config();
        let limit = req
            .limit
            .unwrap_or(if req.mode == RecallMode::Auto {
                cfg.auto_recall_max_items
            } else {
                16
            })
            .clamp(1, 32);
        let min_score = req.min_score.unwrap_or(cfg.min_project_memory_score as f32);
        let output = self
            .engine
            .recall_async(
                req.namespaces,
                req.query,
                req.mode,
                None,
                limit,
                cfg.auto_recall_max_chars,
                min_score,
                true,
            )
            .await?;
        ok_json(serde_json::to_value(output).unwrap_or_default())
    }

    async fn handle_embedding_status(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let (status, indexed, total) = self.engine.embedding_status()?;
        let backfill_running = self
            .engine
            .backfill_flag()
            .load(std::sync::atomic::Ordering::Relaxed);
        ok_json(json!({
            "status": status,
            "indexed": indexed,
            "total": total,
            "backfillRunning": backfill_running,
        }))
    }

    async fn handle_embedding_test(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default)]
            api_base_url: Option<String>,
            #[serde(default)]
            api_key: Option<String>,
            #[serde(default)]
            api_key_env: Option<String>,
            #[serde(default)]
            api_model: Option<String>,
        }
        let req: Req = match serde_json::from_value(body) {
            Ok(r) => r,
            Err(e) => return bad_request(e.to_string()),
        };
        let mut cfg: EmbeddingConfig = self.engine.config().embedding;
        cfg.mode = EmbeddingMode::Api;
        if let Some(u) = req.api_base_url.filter(|s| !s.trim().is_empty()) {
            cfg.api_base_url = Some(u);
        }
        if let Some(k) = req.api_key.filter(|s| !s.trim().is_empty()) {
            cfg.api_key = Some(k);
        }
        if let Some(e) = req.api_key_env.filter(|s| !s.trim().is_empty()) {
            cfg.api_key_env = Some(e);
        }
        if let Some(m) = req.api_model.filter(|s| !s.trim().is_empty()) {
            cfg.api_model = Some(m);
        }
        let backend = match ApiEmbeddingBackend::from_config(&cfg) {
            Ok(b) => b,
            Err(e) => {
                return ok_json(json!({ "ok": false, "message": e.to_string() }));
            },
        };
        match backend
            .embed_query("astrcode memory connectivity check")
            .await
        {
            Ok(vec) => ok_json(json!({
                "ok": true,
                "modelId": backend.model_id(),
                "dims": vec.len(),
                "message": format!("Connected to {} ({} dims)", backend.model_id(), vec.len()),
            })),
            Err(e) => ok_json(json!({ "ok": false, "message": e.to_string() })),
        }
    }

    async fn handle_embedding_download(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default)]
            base_url: Option<String>,
        }
        let req: Req = serde_json::from_value(body).unwrap_or_default();
        let cfg = self.engine.config();
        let hub = self.engine.embeddings()?;
        let target_dir = hub.local_dir_for(&cfg.embedding);
        let base_url = req
            .base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.embedding.local_download_base_url.clone());

        let parsed = match url::Url::parse(base_url.trim()) {
            Ok(p) => p,
            Err(e) => return bad_request(format!("invalid baseUrl: {e}")),
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return bad_request("baseUrl must use http or https");
        }

        let started = self.workers.spawn_local_potion_download(
            Arc::clone(&self.engine),
            base_url,
            target_dir,
        )?;
        let status = hub.status();
        ok_json(json!({
            "ok": true,
            "started": started,
            "message": if started {
                "已启动后台下载与流式 int8 量化构建，可在下方查看实时进度。"
            } else {
                "本地模型下载任务正在运行中。"
            },
            "status": status,
        }))
    }

    async fn handle_embedding_delete_local(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let cfg = self.engine.config();
        let hub = self.engine.embeddings()?;
        let target_dir = hub.local_dir_for(&cfg.embedding);

        // Cancel any in-flight download, wait briefly for open file handles to drop, and release
        // the active backend before deleting local cache files (required on Windows).
        if let Some(ctrl) = hub.cancel_download() {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(3), ctrl.wait_finished()).await;
        }
        hub.release_active_backend();

        let (deleted_files, freed_bytes) =
            tokio::task::spawn_blocking(move || delete_local_potion_assets(&target_dir))
                .await
                .map_err(|e| ExtensionError::Internal(e.to_string()))?
                .map_err(|e| ExtensionError::Internal(e.to_string()))?;

        hub.set_download_state(LocalModelDownloadState::idle());
        self.engine.reconfigure_embeddings();
        let status = hub.status();
        let message = if deleted_files.is_empty() {
            "本地目录中未找到已下载的 potion-multilingual-128M 模型文件。".to_owned()
        } else {
            format!(
                "已删除 {} 个本地模型文件，释放 {:.2} MB，后端已自动切换为 {}。",
                deleted_files.len(),
                freed_bytes as f64 / 1_048_576.0,
                status.active_kind
            )
        };
        ok_json(json!({
            "ok": true,
            "deletedFiles": deleted_files,
            "freedBytes": freed_bytes,
            "message": message,
            "status": status,
        }))
    }

    async fn handle_embedding_reindex(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        self.engine.reconfigure_embeddings();
        self.workers.request_vector_backfill();
        ok_json(json!({ "ok": true, "message": "Vector backfill queued." }))
    }

    async fn handle_consolidate(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Req {
            #[serde(default)]
            working_dir: Option<String>,
        }
        let req: Req = serde_json::from_value(body).unwrap_or_default();
        self.workers
            .request_workspace_sweep(req.working_dir.unwrap_or_default());
        ok_json(json!({ "ok": true, "message": "Incremental consolidation sweep queued." }))
    }

    async fn handle_export(
        &self,
        query: &HashMap<String, String>,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let format = query
            .get("format")
            .map(String::as_str)
            .unwrap_or("markdown");
        let ns = query
            .get("namespace")
            .filter(|s| !s.trim().is_empty() && *s != "all")
            .cloned();
        let db = self.engine.db()?;
        let fmt_owned = format.to_owned();
        let content = tokio::task::spawn_blocking(move || match fmt_owned.as_str() {
            "jsonl" => db.export_jsonl(ns.as_deref()).map_err(db_err),
            _ => db.export_markdown(ns.as_deref()).map_err(db_err),
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;
        ok_json(json!({ "format": format, "content": content }))
    }
}

fn ok_json(payload: Value) -> Result<ExtensionHttpResponse, ExtensionError> {
    Ok(ExtensionHttpResponse::json(200, payload))
}

fn bad_request(message: impl Into<String>) -> Result<ExtensionHttpResponse, ExtensionError> {
    Ok(ExtensionHttpResponse::error(400, "invalid_input", message))
}

fn parse_query(raw: Option<&str>) -> HashMap<String, String> {
    let Some(q) = raw else {
        return HashMap::new();
    };
    url::form_urlencoded::parse(q.as_bytes())
        .into_owned()
        .collect()
}
