//! Versioned Plugin Services (`memory.*@1`) exposing multi-user reusable memory infrastructure
//! to downstream Rust and Python extensions.
//!
//! Caller identity is strictly sourced from `ServiceContext::caller_extension_id()`, never
//! from business JSON payloads.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{ExtensionError, ServiceContext, ServiceHandler},
    host::HostError,
    wire::WireErrorCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    consolidation,
    engine::{MemoryEngine, db_err},
    model::{
        AccessOp, MemoStatus, MemoryDomain, MemoryKind, MemorySource, MemoryStatus,
        OWNER_NAMESPACE, RawRef, RecallMode, TripleInput, TrustLevel, UpsertMemoryInput,
        validate_namespace,
    },
    workers::MemoryWorkers,
};

pub(crate) const MEMORY_LIST_SERVICE: &str = "memory.entries.list@1";
pub(crate) const SVC_NAMESPACE_ENSURE: &str = "memory.namespace.ensure@1";
pub(crate) const SVC_SESSION_BIND: &str = "memory.session.bind@1";
pub(crate) const SVC_RECORD_UPSERT: &str = "memory.record.upsert@1";
pub(crate) const SVC_RECORD_DELETE: &str = "memory.record.delete@1";
pub(crate) const SVC_RECORD_RESTORE: &str = "memory.record.restore@1";
pub(crate) const SVC_RECORD_SET_STATUS: &str = "memory.record.set_status@1";
pub(crate) const SVC_RECALL: &str = "memory.recall@1";
pub(crate) const SVC_RAW_TRACE: &str = "memory.raw.trace@1";
pub(crate) const SVC_PROFILE_COMPILE: &str = "memory.profile.compile@1";
pub(crate) const SVC_PROFILE_SNAPSHOTS: &str = "memory.profile.snapshots@1";
pub(crate) const SVC_PROFILE_ROLLBACK: &str = "memory.profile.rollback@1";
pub(crate) const SVC_SOUL_GET: &str = "memory.soul.get@1";
pub(crate) const SVC_SOUL_UPDATE: &str = "memory.soul.update@1";
pub(crate) const SVC_MEMO_UPSERT: &str = "memory.memo.upsert@1";
pub(crate) const SVC_MEMO_LIST: &str = "memory.memo.list@1";
pub(crate) const SVC_MEMO_SET_STATUS: &str = "memory.memo.set_status@1";
pub(crate) const SVC_CONSOLIDATE_RUN: &str = "memory.consolidate.run@1";

fn map_ext_err(err: ExtensionError) -> HostError {
    match err {
        ExtensionError::Host(h) => h,
        ExtensionError::InvalidInput { message, .. } => {
            HostError::new(WireErrorCode::InvalidInput, message)
        },
        other => HostError::new(WireErrorCode::DispatchFailed, other.to_string()),
    }
}

fn parse_input<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, HostError> {
    serde_json::from_value(input)
        .map_err(|e| HostError::new(WireErrorCode::InvalidInput, e.to_string()))
}

// ─── Legacy Compatible `memory.entries.list@1` ──────────────────────────

pub(crate) struct MemoryListService {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
struct LegacyListArgs {
    query: Option<String>,
    #[serde(default = "default_legacy_limit")]
    limit: usize,
}

const fn default_legacy_limit() -> usize {
    20
}

#[async_trait::async_trait]
impl ServiceHandler for MemoryListService {
    async fn invoke(&self, context: ServiceContext, input: Value) -> Result<Value, HostError> {
        let working_dir = context.working_dir().ok_or_else(|| {
            HostError::new(
                WireErrorCode::ContextUnavailable,
                "memory listing requires a workspace",
            )
        })?;
        if !input
            .as_object()
            .is_some_and(|fields| fields.keys().all(|key| key == "query" || key == "limit"))
        {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "expected query and limit only",
            ));
        }
        let args: LegacyListArgs = parse_input(input)?;
        let limit = args.limit.clamp(1, 50);
        let wd = working_dir.to_string_lossy().into_owned();
        let eng = Arc::clone(&self.engine);
        let entries = tokio::task::spawn_blocking(move || {
            eng.list_memories_for_legacy_display(&wd, args.query.as_deref(), limit)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "entries": entries }))
    }
}

// ─── Reusable `memory.*@1` Dispatcher ───────────────────────────────────

pub(crate) struct MemoryInfraService {
    pub key: &'static str,
    pub engine: Arc<MemoryEngine>,
    pub workers: Arc<MemoryWorkers>,
}

#[async_trait::async_trait]
impl ServiceHandler for MemoryInfraService {
    async fn invoke(&self, ctx: ServiceContext, input: Value) -> Result<Value, HostError> {
        let caller = ctx.caller_extension_id().to_owned();
        match self.key {
            SVC_NAMESPACE_ENSURE => self.handle_namespace_ensure(&caller, input).await,
            SVC_SESSION_BIND => self.handle_session_bind(&caller, input).await,
            SVC_RECORD_UPSERT => self.handle_record_upsert(&caller, input).await,
            SVC_RECORD_DELETE => self.handle_record_delete(&caller, input).await,
            SVC_RECORD_RESTORE => self.handle_record_restore(&caller, input).await,
            SVC_RECORD_SET_STATUS => self.handle_record_set_status(&caller, input).await,
            SVC_RECALL => self.handle_recall(&caller, &ctx, input).await,
            SVC_RAW_TRACE => self.handle_raw_trace(&caller, input).await,
            SVC_PROFILE_COMPILE => self.handle_profile_compile(&caller, input).await,
            SVC_PROFILE_SNAPSHOTS => self.handle_profile_snapshots(&caller, input).await,
            SVC_PROFILE_ROLLBACK => self.handle_profile_rollback(&caller, input).await,
            SVC_SOUL_GET => self.handle_soul_get(&caller, input).await,
            SVC_SOUL_UPDATE => self.handle_soul_update(&caller, input).await,
            SVC_MEMO_UPSERT => self.handle_memo_upsert(&caller, input).await,
            SVC_MEMO_LIST => self.handle_memo_list(&caller, input).await,
            SVC_MEMO_SET_STATUS => self.handle_memo_set_status(&caller, input).await,
            SVC_CONSOLIDATE_RUN => self.handle_consolidate_run(&caller, input).await,
            other => Err(HostError::new(
                WireErrorCode::DispatchFailed,
                format!("unhandled service key {other}"),
            )),
        }
    }
}

impl MemoryInfraService {
    fn authorize(&self, caller: &str, ns: &str, op: AccessOp) -> Result<(), HostError> {
        self.engine
            .authorize_namespace(caller, ns, op)
            .map_err(map_ext_err)
    }

    async fn handle_namespace_ensure(
        &self,
        caller: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            display_name: Option<String>,
            #[serde(default)]
            trust_level: Option<TrustLevel>,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let caller_owned = caller.to_owned();
        let (info, created) = tokio::task::spawn_blocking(move || {
            db.ensure_namespace(
                &req.namespace,
                &caller_owned,
                req.display_name.as_deref(),
                req.trust_level,
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "namespace": info, "created": created }))
    }

    async fn handle_session_bind(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            session_id: String,
            namespace: String,
            #[serde(default)]
            overlay_scopes: Vec<String>,
            #[serde(default = "default_chat_kind")]
            chat_kind: String,
            #[serde(default = "default_primary_subject")]
            primary_subject: String,
        }
        fn default_chat_kind() -> String {
            "direct".to_owned()
        }
        fn default_primary_subject() -> String {
            OWNER_NAMESPACE.to_owned()
        }

        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        for extra in &req.overlay_scopes {
            self.authorize(caller, extra, AccessOp::Read)?;
        }
        let db = self.engine.db().map_err(map_ext_err)?;
        let caller_owned = caller.to_owned();
        let binding = tokio::task::spawn_blocking(move || {
            db.bind_session(
                &req.session_id,
                &req.namespace,
                &req.overlay_scopes,
                &req.chat_kind,
                &req.primary_subject,
                &caller_owned,
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "bound": true, "binding": binding }))
    }

    async fn handle_record_upsert(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            kind: Option<MemoryKind>,
            #[serde(default)]
            domain: Option<String>,
            #[serde(default)]
            subject_id: Option<String>,
            #[serde(default)]
            actor_id: Option<String>,
            #[serde(default)]
            memory_key: Option<String>,
            content: String,
            #[serde(default)]
            importance: Option<u8>,
            #[serde(default)]
            confidence: Option<f32>,
            #[serde(default)]
            soft_inferred: bool,
            #[serde(default)]
            occurred_at: Option<String>,
            #[serde(default)]
            replaces: Option<String>,
            #[serde(default)]
            entities: Vec<String>,
            #[serde(default)]
            triples: Vec<TripleInput>,
            #[serde(default)]
            raw_ref: Option<RawRef>,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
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
                subject_id: req.subject_id.unwrap_or_else(|| OWNER_NAMESPACE.to_owned()),
                actor_id: req.actor_id,
                memory_key: req.memory_key,
                content: req.content,
                importance: req.importance.unwrap_or(6),
                confidence: req.confidence.unwrap_or(0.9),
                source: MemorySource::Service,
                soft_inferred: req.soft_inferred,
                occurred_at: req.occurred_at,
                raw_ref: req.raw_ref,
                replaces: req.replaces,
                entities: req.entities,
                triples: req.triples,
            })
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        self.workers.request_vector_backfill();
        serde_json::to_value(outcome)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_record_delete(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            ids: Option<Vec<String>>,
            #[serde(default)]
            match_pattern: Option<String>,
            #[serde(default)]
            hard_delete: bool,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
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
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        let deleted_ids: Vec<String> = deleted.into_iter().map(|r| r.id).collect();
        Ok(json!({
            "batchId": batch_id,
            "deletedIds": deleted_ids,
            "count": deleted_ids.len(),
        }))
    }

    async fn handle_record_restore(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            batch_id: String,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let eng = Arc::clone(&self.engine);
        let restored = tokio::task::spawn_blocking(move || {
            let ids = db
                .restore_deletion_batch(&req.namespace, &req.batch_id)
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(ids)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "restoredIds": restored }))
    }

    async fn handle_record_set_status(
        &self,
        caller: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            id: String,
            status: MemoryStatus,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let eng = Arc::clone(&self.engine);
        let updated = tokio::task::spawn_blocking(move || {
            let rec = db
                .set_memory_status(&req.namespace, &req.id, req.status)
                .map_err(db_err)?;
            eng.index_cache().invalidate(&req.namespace);
            Ok::<_, ExtensionError>(rec)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "id": updated.id, "status": updated.status }))
    }

    async fn handle_recall(
        &self,
        caller: &str,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespaces: Vec<String>,
            query: String,
            #[serde(default = "default_recall_mode")]
            mode: RecallMode,
            #[serde(default)]
            session_id: Option<String>,
            #[serde(default)]
            limit: Option<usize>,
            #[serde(default)]
            max_chars: Option<usize>,
            #[serde(default)]
            min_score: Option<f32>,
            #[serde(default)]
            include_explain: bool,
        }
        fn default_recall_mode() -> RecallMode {
            RecallMode::Explicit
        }
        let req: Req = parse_input(input)?;
        if req.namespaces.is_empty() {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "namespaces cannot be empty",
            ));
        }
        for ns in &req.namespaces {
            self.authorize(caller, ns, AccessOp::Read)?;
        }
        let cfg = self.engine.config();
        let limit = req
            .limit
            .unwrap_or(if req.mode == RecallMode::Auto {
                cfg.auto_recall_max_items
            } else {
                16
            })
            .clamp(1, 32);
        let max_chars = req.max_chars.unwrap_or(if req.mode == RecallMode::Auto {
            cfg.auto_recall_max_chars
        } else {
            usize::MAX
        });
        let min_score = req.min_score.unwrap_or(if req.mode == RecallMode::Auto {
            cfg.min_project_memory_score as f32
        } else {
            0.0
        });
        let session_id = req
            .session_id
            .or_else(|| ctx.session_id().map(str::to_owned));
        let output = self
            .engine
            .recall_async(
                req.namespaces,
                req.query,
                req.mode,
                session_id,
                limit,
                max_chars,
                min_score,
                req.include_explain,
            )
            .await
            .map_err(map_ext_err)?;
        serde_json::to_value(output)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_raw_trace(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            memory_id: String,
            #[serde(default = "default_win")]
            context_window: usize,
        }
        const fn default_win() -> usize {
            2
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let rec = db
            .get_memory(&req.memory_id)
            .map_err(db_err)
            .map_err(map_ext_err)?
            .filter(|r| r.namespace == req.namespace)
            .ok_or_else(|| HostError::new(WireErrorCode::InvalidInput, "memory not found"))?;
        let Some(raw_ref) = rec.raw_ref else {
            return Ok(json!({ "memoryId": rec.id, "messages": [] }));
        };
        let host = self
            .engine
            .host()
            .ok_or_else(|| HostError::new(WireErrorCode::ContextUnavailable, "host unavailable"))?;
        let inspect = host.session_inspect()?;
        let messages =
            consolidation::trace_raw_messages(&inspect, &raw_ref, req.context_window.min(10))
                .await
                .map_err(map_ext_err)?;
        Ok(json!({
            "memoryId": rec.id,
            "sessionId": raw_ref.session_id,
            "seqFrom": raw_ref.seq_from,
            "seqTo": raw_ref.seq_to,
            "messages": messages
        }))
    }

    async fn handle_profile_compile(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            overlay_scopes: Vec<String>,
            #[serde(default)]
            max_chars: Option<usize>,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        for extra in &req.overlay_scopes {
            self.authorize(caller, extra, AccessOp::Read)?;
        }
        let budget = req
            .max_chars
            .unwrap_or_else(|| self.engine.config().profile_budget_chars)
            .max(200);
        let eng = Arc::clone(&self.engine);
        let compiled = tokio::task::spawn_blocking(move || {
            eng.compile_profile_sync(&req.namespace, &req.overlay_scopes, budget)
                .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        serde_json::to_value(compiled)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_profile_snapshots(
        &self,
        caller: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let snaps = tokio::task::spawn_blocking(move || {
            db.list_profile_snapshots(&req.namespace).map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "snapshots": snaps }))
    }

    async fn handle_profile_rollback(
        &self,
        caller: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            target_version: u64,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let rolled = tokio::task::spawn_blocking(move || {
            db.rollback_profile_snapshot(&req.namespace, req.target_version)
                .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        serde_json::to_value(rolled)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_soul_get(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let soul = tokio::task::spawn_blocking(move || db.get_soul(&req.namespace).map_err(db_err))
            .await
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
            .map_err(map_ext_err)?;
        Ok(json!({ "soul": soul }))
    }

    async fn handle_soul_update(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            content: String,
            #[serde(default)]
            expected_revision: Option<u64>,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let caller_owned = caller.to_owned();
        let soul = tokio::task::spawn_blocking(move || {
            db.update_soul(
                &req.namespace,
                &req.content,
                &caller_owned,
                req.expected_revision,
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        serde_json::to_value(soul)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_memo_upsert(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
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
            #[serde(default)]
            raw_ref: Option<RawRef>,
        }
        const fn default_prio() -> u8 {
            5
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let memo = tokio::task::spawn_blocking(move || {
            db.upsert_memo(
                &req.namespace,
                req.id.as_deref(),
                &req.title,
                &req.detail,
                req.priority,
                req.due_at.as_deref(),
                req.raw_ref.as_ref(),
            )
            .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        serde_json::to_value(memo)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_memo_list(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            status: Option<MemoStatus>,
            #[serde(default = "default_memo_limit")]
            limit: usize,
        }
        const fn default_memo_limit() -> usize {
            50
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let memos = tokio::task::spawn_blocking(move || {
            db.list_memos(&req.namespace, req.status, req.limit.clamp(1, 200))
                .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        Ok(json!({ "memos": memos }))
    }

    async fn handle_memo_set_status(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            id: String,
            status: MemoStatus,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let db = self.engine.db().map_err(map_ext_err)?;
        let memo = tokio::task::spawn_blocking(move || {
            db.set_memo_status(&req.namespace, &req.id, req.status)
                .map_err(db_err)
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))?
        .map_err(map_ext_err)?;
        serde_json::to_value(memo)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }

    async fn handle_consolidate_run(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
            #[serde(default)]
            session_id: Option<String>,
            #[serde(default)]
            transcript_chunk: Option<String>,
            #[serde(default)]
            subject_id: Option<String>,
            #[serde(default)]
            actor_id: Option<String>,
        }
        let req: Req = parse_input(input)?;
        validate_namespace(&req.namespace)
            .map_err(|m| HostError::new(WireErrorCode::InvalidInput, m))?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;

        let host = self
            .engine
            .host()
            .ok_or_else(|| HostError::new(WireErrorCode::ContextUnavailable, "host unavailable"))?;
        let model = host.models()?;
        let cfg = self.engine.config();

        let summary = if let Some(chunk) = req.transcript_chunk {
            consolidation::consolidate_chunk(
                &self.engine,
                &model,
                &req.namespace,
                &[],
                req.subject_id.as_deref().unwrap_or(OWNER_NAMESPACE),
                req.actor_id.as_deref(),
                &chunk,
                None,
                &cfg,
            )
            .await
            .map_err(map_ext_err)?
        } else if let Some(sid) = req.session_id {
            let inspect = host.session_inspect()?;
            consolidation::consolidate_session(
                &self.engine,
                &inspect,
                &model,
                &sid,
                Some(&req.namespace),
                None,
                &cfg,
            )
            .await
            .map_err(map_ext_err)?
        } else {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "provide either `sessionId` or `transcriptChunk`",
            ));
        };

        self.workers.request_vector_backfill();
        serde_json::to_value(summary)
            .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        extension::{ExtensionCall, internal::service_context},
        testing::ToolContextBuilder,
    };
    use parking_lot::RwLock;

    use super::*;
    use crate::config::MemoryConfig;

    #[tokio::test]
    async fn memory_service_uses_host_workspace_and_rejects_input_paths() {
        let root = tempfile::tempdir().unwrap();
        let cfg = Arc::new(RwLock::new(MemoryConfig::default()));
        let engine = Arc::new(MemoryEngine::new(cfg));
        engine.initialize(root.path().to_path_buf(), None).unwrap();

        let ns_a = crate::model::project_namespace("/project-a");
        let ns_b = crate::model::project_namespace("/project-b");
        engine
            .upsert_memory(UpsertMemoryInput {
                namespace: ns_a,
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::General,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: None,
                content: "alpha project".into(),
                importance: 6,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: Vec::new(),
                triples: Vec::new(),
            })
            .unwrap();
        engine
            .upsert_memory(UpsertMemoryInput {
                namespace: ns_b,
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::General,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: None,
                content: "beta project".into(),
                importance: 6,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: Vec::new(),
                triples: Vec::new(),
            })
            .unwrap();

        let service = MemoryListService { engine };
        let tool = ToolContextBuilder::new("astrcode.memory", "memory_list").build();
        let context = || {
            service_context(
                tool.call().clone(),
                "client".into(),
                Some("/project-a".into()),
                None,
            )
        };
        let output = service
            .invoke(context(), json!({"limit": 10}))
            .await
            .unwrap();
        assert!(output.to_string().contains("alpha project"));
        assert!(!output.to_string().contains("beta project"));
        assert_eq!(
            service
                .invoke(context(), json!({"working_dir": "/project-b"}))
                .await
                .unwrap_err()
                .code,
            WireErrorCode::InvalidInput.as_str()
        );
        let unscoped = service_context(tool.call().clone(), "client".into(), None, None);
        assert_eq!(
            service.invoke(unscoped, json!({})).await.unwrap_err().code,
            WireErrorCode::ContextUnavailable.as_str()
        );
    }

    #[tokio::test]
    async fn multi_user_services_isolate_custom_and_group_plugins_from_owner() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg_val = MemoryConfig::default();
        cfg_val
            .service_access_policy
            .push(crate::config::ServiceNamespaceRule {
                extension_id: "astrcode.memory.group".into(),
                namespace_pattern: "group:*".into(),
                allow_read: true,
                allow_write: true,
            });
        let cfg = Arc::new(RwLock::new(cfg_val));
        let engine = Arc::new(MemoryEngine::new(cfg));
        engine.initialize(root.path().to_path_buf(), None).unwrap();
        let workers = Arc::new(MemoryWorkers::default());

        let upsert_svc = MemoryInfraService {
            key: SVC_RECORD_UPSERT,
            engine: Arc::clone(&engine),
            workers: Arc::clone(&workers),
        };
        let recall_svc = MemoryInfraService {
            key: SVC_RECALL,
            engine: Arc::clone(&engine),
            workers,
        };
        let tool = ToolContextBuilder::new("astrcode.memory", "memory_search").build();

        // Group plugin can write & read `group:qq_999`.
        let group_ctx = || {
            service_context(
                tool.call().clone(),
                "astrcode.memory.group".into(),
                None,
                None,
            )
        };
        upsert_svc
            .invoke(
                group_ctx(),
                json!({
                    "namespace": "group:qq_999",
                    "kind": "episodic",
                    "domain": "general",
                    "actorId": "alice",
                    "content": "群友约定周六晚上一起开黑打球"
                }),
            )
            .await
            .unwrap();
        let recalled = recall_svc
            .invoke(
                group_ctx(),
                json!({
                    "namespaces": ["group:qq_999"],
                    "query": "周六晚上开黑",
                    "mode": "explicit"
                }),
            )
            .await
            .unwrap();
        assert_eq!(recalled["items"].as_array().unwrap().len(), 1);
        assert_eq!(recalled["items"][0]["trustLevel"], "untrusted");

        // Group plugin is strictly denied reading or writing `owner` private namespace.
        let denied = recall_svc
            .invoke(
                group_ctx(),
                json!({
                    "namespaces": ["owner"],
                    "query": "allergy",
                    "mode": "explicit"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, WireErrorCode::PermissionDenied.as_str());

        // Arbitrary third-party plugin automatically owns `custom:<ext>:*` without extra rules.
        let custom_ctx = service_context(tool.call().clone(), "my.npc".into(), None, None);
        upsert_svc
            .invoke(
                custom_ctx,
                json!({
                    "namespace": "custom:my.npc:tavern",
                    "content": "旅店老板记得冒险者偏爱黑麦酒"
                }),
            )
            .await
            .unwrap();
    }
}
