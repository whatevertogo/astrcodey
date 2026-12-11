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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    config::EXTENSION_ID,
    consolidation::{self, ConsolidateChunkInput},
    db::UpsertMemoInput,
    engine::{MemoryEngine, RecallQueryInput, db_err},
    model::{
        AccessOp, MemoStatus, MemoryDomain, MemoryKind, MemorySource, MemoryStatus, NamespaceKind,
        OWNER_NAMESPACE, RawRef, RecallMode, TripleInput, TrustLevel, UpsertMemoryInput,
        project_namespace, validate_namespace,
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
        ExtensionError::InvalidInput { message, .. } | ExtensionError::NotFound(message) => {
            HostError::new(WireErrorCode::InvalidInput, message)
        },
        other => HostError::new(WireErrorCode::DispatchFailed, other.to_string()),
    }
}

fn parse_input<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, HostError> {
    serde_json::from_value(input)
        .map_err(|e| HostError::new(WireErrorCode::InvalidInput, e.to_string()))
}

fn to_service_json(value: impl Serialize) -> Result<Value, HostError> {
    serde_json::to_value(value)
        .map_err(|e| HostError::new(WireErrorCode::DispatchFailed, e.to_string()))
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
        let caller = context.caller_extension_id().to_owned();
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
        let proj_ns = project_namespace(&wd);

        let mut authorized_scopes = Vec::new();
        if self
            .engine
            .authorize_namespace(&caller, OWNER_NAMESPACE, AccessOp::Read)
            .is_ok()
        {
            authorized_scopes.push(OWNER_NAMESPACE.to_owned());
        }
        if self
            .engine
            .authorize_namespace(&caller, &proj_ns, AccessOp::Read)
            .is_ok()
        {
            authorized_scopes.push(proj_ns);
        }
        if authorized_scopes.is_empty() {
            return Err(HostError::new(
                WireErrorCode::PermissionDenied,
                format!("extension '{caller}' cannot Read owner or project memory namespaces"),
            ));
        }

        let entries = self
            .engine
            .run_blocking(move |eng| {
                eng.list_memories_for_legacy_display(
                    &authorized_scopes,
                    args.query.as_deref(),
                    limit,
                )
            })
            .await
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
        let kind = validate_namespace(&req.namespace)
            .map_err(|m| HostError::new(WireErrorCode::InvalidInput, m))?;
        if (kind == NamespaceKind::Group || kind.default_trust() == TrustLevel::Untrusted)
            && req.trust_level == Some(TrustLevel::Trusted)
        {
            return Err(HostError::new(
                WireErrorCode::PermissionDenied,
                format!("cannot escalate '{}' to trusted trust level", req.namespace),
            ));
        }
        let caller_owned = caller.to_owned();
        let (info, created) = self
            .engine
            .with_db(move |db| {
                db.ensure_namespace(
                    &req.namespace,
                    &caller_owned,
                    req.display_name.as_deref(),
                    req.trust_level,
                )
            })
            .await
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

        // Enforce host session ownership when inspecting an existing session so a plugin cannot
        // hijack main UI sessions or another extension's sessions.
        if caller != EXTENSION_ID
            && let Some(host) = self.engine.host()
            && let Ok(inspect) = host.session_inspect()
            && let Ok(snap) = inspect.snapshot(&req.session_id).await
            && snap.snapshot.source_extension.as_deref() != Some(caller)
        {
            return Err(HostError::new(
                WireErrorCode::PermissionDenied,
                format!(
                    "extension '{caller}' cannot bind session '{}' owned by {:?}",
                    req.session_id, snap.snapshot.source_extension
                ),
            ));
        }

        let caller_owned = caller.to_owned();
        let binding = self
            .engine
            .run_blocking(move |eng| {
                let db = eng.db()?;
                let binding = db
                    .bind_session(
                        &req.session_id,
                        &req.namespace,
                        &req.overlay_scopes,
                        &req.chat_kind,
                        &req.primary_subject,
                        &caller_owned,
                    )
                    .map_err(db_err)?;
                // Drop any profile preloaded before binding so private `owner` data cannot leak
                // into a newly bound group/external session.
                eng.invalidate_session_profile(&req.session_id);
                Ok(binding)
            })
            .await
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
        let outcome = self
            .engine
            .run_blocking(move |eng| {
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
            .map_err(map_ext_err)?;
        self.workers.request_vector_backfill();
        to_service_json(outcome)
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
        // Require both Read and Write so write-only callers (e.g. read-disabled `owner`) cannot
        // probe contents via `matchPattern` / `deletedIds` / `count` or delete owner memories.
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let (batch_id, deleted) = self
            .engine
            .run_blocking(move |eng| {
                eng.delete_memories(
                    &req.namespace,
                    req.ids.as_deref(),
                    req.match_pattern.as_deref(),
                    req.hard_delete,
                )
            })
            .await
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
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let restored = self
            .engine
            .run_blocking(move |eng| eng.restore_batch(&req.namespace, &req.batch_id))
            .await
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
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let updated = self
            .engine
            .run_blocking(move |eng| eng.set_memory_status(&req.namespace, &req.id, req.status))
            .await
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
            .recall_async(RecallQueryInput {
                namespaces: req.namespaces,
                query: req.query,
                mode: req.mode,
                session_id,
                limit,
                max_chars,
                min_score,
                include_debug: req.include_explain,
            })
            .await
            .map_err(map_ext_err)?;
        to_service_json(output)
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
        let memory_id = req.memory_id.clone();
        let rec = self
            .engine
            .with_db(move |db| db.get_memory(&memory_id))
            .await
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
        let compiled = self
            .engine
            .run_blocking(move |eng| {
                eng.compile_profile_sync(&req.namespace, &req.overlay_scopes, budget)
                    .map_err(db_err)
            })
            .await
            .map_err(map_ext_err)?;
        to_service_json(compiled)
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
        let snaps = self
            .engine
            .with_db(move |db| db.list_profile_snapshots(&req.namespace))
            .await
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
        // Require Read + Write: rollback returns `renderedPrompt` and alters profile state.
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let rolled = self
            .engine
            .with_db(move |db| db.rollback_profile_snapshot(&req.namespace, req.target_version))
            .await
            .map_err(map_ext_err)?;
        to_service_json(rolled)
    }

    async fn handle_soul_get(&self, caller: &str, input: Value) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Req {
            namespace: String,
        }
        let req: Req = parse_input(input)?;
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        let soul = self
            .engine
            .with_db(move |db| db.get_soul(&req.namespace))
            .await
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
        // Require Read + Write: prevents read-disabled extensions from probing `expectedRevision`
        // or overwriting private Soul instructions.
        self.authorize(caller, &req.namespace, AccessOp::Read)?;
        self.authorize(caller, &req.namespace, AccessOp::Write)?;
        let caller_owned = caller.to_owned();
        let soul = self
            .engine
            .run_blocking(move |eng| {
                let db = eng.db()?;
                let soul = db
                    .update_soul(
                        &req.namespace,
                        &req.content,
                        &caller_owned,
                        req.expected_revision,
                    )
                    .map_err(db_err)?;
                eng.maybe_refresh_markdown_view(&db, &req.namespace);
                Ok(soul)
            })
            .await
            .map_err(map_ext_err)?;
        to_service_json(soul)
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
        let memo = self
            .engine
            .run_blocking(move |eng| {
                let db = eng.db()?;
                let memo = db
                    .upsert_memo(UpsertMemoInput {
                        namespace: &req.namespace,
                        id: req.id.as_deref(),
                        title: &req.title,
                        detail: &req.detail,
                        priority: req.priority,
                        due_at: req.due_at.as_deref(),
                        raw_ref: req.raw_ref.as_ref(),
                    })
                    .map_err(db_err)?;
                eng.maybe_refresh_markdown_view(&db, &req.namespace);
                Ok(memo)
            })
            .await
            .map_err(map_ext_err)?;
        to_service_json(memo)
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
        let memos = self
            .engine
            .with_db(move |db| db.list_memos(&req.namespace, req.status, req.limit.clamp(1, 200)))
            .await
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
        let memo = self
            .engine
            .run_blocking(move |eng| {
                let db = eng.db()?;
                let memo = db
                    .set_memo_status(&req.namespace, &req.id, req.status)
                    .map_err(db_err)?;
                eng.maybe_refresh_markdown_view(&db, &req.namespace);
                Ok(memo)
            })
            .await
            .map_err(map_ext_err)?;
        to_service_json(memo)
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
                ConsolidateChunkInput {
                    primary_namespace: &req.namespace,
                    overlay_namespaces: &[],
                    subject_id: req.subject_id.as_deref().unwrap_or(OWNER_NAMESPACE),
                    actor_id: req.actor_id.as_deref(),
                    transcript_chunk: &chunk,
                    raw_ref: None,
                },
                &cfg,
            )
            .await
            .map_err(map_ext_err)?
        } else if let Some(sid) = req.session_id {
            // Authorize read access to the source session's namespace(s) before reading its
            // transcript so callers cannot exfiltrate private sessions into their own namespace.
            let sid_lookup = sid.clone();
            let binding = self
                .engine
                .with_db(move |db| db.get_session_binding(&sid_lookup))
                .await
                .map_err(map_ext_err)?;
            let inspect = host.session_inspect()?;
            if let Some(binding) = binding {
                self.authorize(caller, &binding.namespace, AccessOp::Read)?;
                for extra in &binding.overlay_scopes {
                    self.authorize(caller, extra, AccessOp::Read)?;
                }
            } else {
                self.authorize(caller, OWNER_NAMESPACE, AccessOp::Read)?;
                if caller != EXTENSION_ID
                    && let Ok(snap) = inspect.snapshot(&sid).await
                    && !snap.snapshot.working_dir.trim().is_empty()
                {
                    let proj_ns = project_namespace(&snap.snapshot.working_dir);
                    self.authorize(caller, &proj_ns, AccessOp::Read)?;
                }
            }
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
        to_service_json(summary)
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
        let mut cfg_val = MemoryConfig::default();
        cfg_val
            .service_access_policy
            .push(crate::config::ServiceNamespaceRule {
                extension_id: "client".into(),
                namespace_pattern: "project:*".into(),
                allow_read: true,
                allow_write: false,
            });
        let cfg = Arc::new(RwLock::new(cfg_val));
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

    #[tokio::test]
    async fn cross_plugin_access_control_closes_all_five_security_holes() {
        use astrcode_extension_sdk::{
            extension::ExtensionCapability,
            host::{
                HostOperation,
                internal::{HostInvoker, HostScope, extension_host},
            },
        };

        struct AuthMockHost;

        #[async_trait::async_trait]
        impl HostInvoker for AuthMockHost {
            async fn invoke(
                &self,
                operation: HostOperation,
                input: Value,
            ) -> Result<Value, HostError> {
                match operation {
                    HostOperation::SessionInspectSnapshot => {
                        let sid = input["session_id"].as_str().unwrap_or("");
                        let (source_ext, wd) = if sid == "chan-sess" {
                            (Some("astrcode-channels"), "/workspace")
                        } else {
                            (None, "/owner-repo")
                        };
                        Ok(json!({
                            "snapshot": {
                                "session_id": sid,
                                "cursor": "4",
                                "working_dir": wd,
                                "model_id": "test-model",
                                "phase": "idle",
                                "parent_session_id": null,
                                "source_extension": source_ext,
                                "message_count": 4,
                                "pending_tool_call_ids": [],
                                "agent_session_count": 0
                            }
                        }))
                    },
                    HostOperation::LlmListModels => Ok(json!({ "models": [] })),
                    other => Err(HostError::new(
                        WireErrorCode::DispatchFailed,
                        format!("unexpected host op in auth test: {other:?}"),
                    )),
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let root = tempfile::tempdir().unwrap();
        let mut cfg_val = MemoryConfig::default();
        cfg_val
            .service_access_policy
            .push(crate::config::ServiceNamespaceRule {
                extension_id: "project-reader".into(),
                namespace_pattern: "project:*".into(),
                allow_read: true,
                allow_write: false,
            });
        cfg_val
            .service_access_policy
            .push(crate::config::ServiceNamespaceRule {
                extension_id: "other-group-plugin".into(),
                namespace_pattern: "group:*".into(),
                allow_read: true,
                allow_write: true,
            });
        let cfg = Arc::new(RwLock::new(cfg_val));
        let engine = Arc::new(MemoryEngine::new(cfg));
        let scope = HostScope::new(
            [
                ExtensionCapability::Model,
                ExtensionCapability::SessionInspect,
            ],
            [
                HostOperation::LlmChat,
                HostOperation::LlmListModels,
                HostOperation::SessionInspectSnapshot,
                HostOperation::SessionInspectReadModel,
            ],
            true,
            true,
        );
        let host = extension_host(Arc::new(AuthMockHost), scope);
        engine
            .initialize(root.path().to_path_buf(), Some(host))
            .unwrap();

        // Seed owner private secret, soul, snapshot, and project entry.
        let owner_secret = engine
            .upsert_memory(UpsertMemoryInput {
                namespace: OWNER_NAMESPACE.to_owned(),
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::Health,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: Some("health.secret".to_owned()),
                content: "OWNER_PRIVATE_ALLERGY".to_owned(),
                importance: 10,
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
        let db = engine.db().unwrap();
        db.update_soul(OWNER_NAMESPACE, "OWNER_SOUL_SECRET", EXTENSION_ID, None)
            .unwrap();
        let snap = db
            .save_profile_snapshot(
                OWNER_NAMESPACE,
                "fp1",
                "{}",
                "OWNER_PROFILE_SECRET",
                "initial",
            )
            .unwrap();
        let proj_ns = project_namespace("/proj-a");
        engine
            .upsert_memory(UpsertMemoryInput {
                namespace: proj_ns,
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::ProjectCtx,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: None,
                content: "PROJECT_A_FACT".to_owned(),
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

        let workers = Arc::new(MemoryWorkers::default());
        let make_svc = |key: &'static str| MemoryInfraService {
            key,
            engine: Arc::clone(&engine),
            workers: Arc::clone(&workers),
        };
        let tool = ToolContextBuilder::new("astrcode.memory", "memory_search").build();
        let ctx_as = |caller: &str, wd: Option<&str>| {
            service_context(
                tool.call().clone(),
                caller.to_owned(),
                wd.map(Into::into),
                None,
            )
        };

        // 1. `memory.entries.list@1`: unauthorized caller denied; project-only caller never sees
        //    `owner`.
        let list_svc = MemoryListService {
            engine: Arc::clone(&engine),
        };
        let rogue_list = list_svc
            .invoke(ctx_as("rogue", Some("/proj-a")), json!({ "limit": 10 }))
            .await
            .unwrap_err();
        assert_eq!(rogue_list.code, WireErrorCode::PermissionDenied.as_str());

        let proj_list = list_svc
            .invoke(
                ctx_as("project-reader", Some("/proj-a")),
                json!({ "limit": 10 }),
            )
            .await
            .unwrap();
        let proj_list_str = proj_list.to_string();
        assert!(proj_list_str.contains("PROJECT_A_FACT"));
        assert!(!proj_list_str.contains("OWNER_PRIVATE_ALLERGY"));

        // 2. `memory.namespace.ensure@1`: forbid escalating `group:*` to `trusted`, reject `..`.
        let ensure_svc = make_svc(SVC_NAMESPACE_ENSURE);
        let escalate = ensure_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({ "namespace": "group:qq_1", "trustLevel": "trusted" }),
            )
            .await
            .unwrap_err();
        assert_eq!(escalate.code, WireErrorCode::PermissionDenied.as_str());

        let traversal = ensure_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({ "namespace": "group:..:evil" }),
            )
            .await
            .unwrap_err();
        assert_eq!(traversal.code, WireErrorCode::InvalidInput.as_str());

        // 3. `memory.session.bind@1`: enforce host session ownership, reject hijack, do not
        //    auto-create read-only overlay_scopes, and invalidate preloaded profile_cache.
        let bind_svc = make_svc(SVC_SESSION_BIND);
        let hijack_unowned = bind_svc
            .invoke(
                ctx_as("other-group-plugin", None),
                json!({
                    "sessionId": "chan-sess",
                    "namespace": "group:qq_hijack"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(
            hijack_unowned.code,
            WireErrorCode::PermissionDenied.as_str()
        );

        engine
            .preload_session_profile("chan-sess", Some("/proj-a"))
            .unwrap();
        bind_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({
                    "sessionId": "chan-sess",
                    "namespace": "group:qq_1",
                    "overlayScopes": ["group:readonly_overlay"]
                }),
            )
            .await
            .unwrap();
        assert!(
            !db.list_namespaces()
                .unwrap()
                .iter()
                .any(|n| n.namespace == "group:readonly_overlay"),
            "overlay_scopes must not be auto-created by bind_session"
        );
        let compiled_after_bind = engine
            .compile_frozen_session_profile("chan-sess", Some("/proj-a"))
            .unwrap();
        assert!(
            !compiled_after_bind
                .prompt_text
                .contains("OWNER_PRIVATE_ALLERGY"),
            "binding a session must invalidate preloaded owner profile_cache"
        );

        // 4. `astrcode-channels` (owner Write-only, Read-disabled) denied on blind-oracle ops.
        let del_svc = make_svc(SVC_RECORD_DELETE);
        let soul_svc = make_svc(SVC_SOUL_UPDATE);
        let rollback_svc = make_svc(SVC_PROFILE_ROLLBACK);

        let del_err = del_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({ "namespace": "owner", "ids": [owner_secret.id] }),
            )
            .await
            .unwrap_err();
        assert_eq!(del_err.code, WireErrorCode::PermissionDenied.as_str());

        let soul_err = soul_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({ "namespace": "owner", "content": "hijacked", "expectedRevision": 1 }),
            )
            .await
            .unwrap_err();
        assert_eq!(soul_err.code, WireErrorCode::PermissionDenied.as_str());

        let rb_err = rollback_svc
            .invoke(
                ctx_as("astrcode-channels", None),
                json!({ "namespace": "owner", "targetVersion": snap.version }),
            )
            .await
            .unwrap_err();
        assert_eq!(rb_err.code, WireErrorCode::PermissionDenied.as_str());

        // 5. `memory.consolidate.run@1`: unauthorized caller cannot exfiltrate unbound `owner`
        //    session or another plugin's bound session into its own `custom:*` namespace.
        let consolidate_svc = make_svc(SVC_CONSOLIDATE_RUN);
        let exfil_owner = consolidate_svc
            .invoke(
                ctx_as("rogue", None),
                json!({
                    "namespace": "custom:rogue:dump",
                    "sessionId": "owner-sess"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(exfil_owner.code, WireErrorCode::PermissionDenied.as_str());

        let exfil_group = consolidate_svc
            .invoke(
                ctx_as("rogue", None),
                json!({
                    "namespace": "custom:rogue:dump",
                    "sessionId": "chan-sess"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(exfil_group.code, WireErrorCode::PermissionDenied.as_str());
    }
}
