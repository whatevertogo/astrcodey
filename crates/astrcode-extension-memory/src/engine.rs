//! Central runtime facade coordinating SQLite storage, in-memory multi-view indexes,
//! pluggable embeddings, frozen session profiles, and per-session recall cooldowns.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use astrcode_extension_sdk::{
    extension::ExtensionError,
    host::{ExtensionHost, HostError},
    wire::WireErrorCode,
};
use parking_lot::{Mutex, RwLock};

use crate::{
    config::{MemoryConfig, ServiceNamespaceRule},
    db::{DbResult, MemoryDb, MemoryDbError},
    embedding::{EmbeddingHub, EmbeddingStatusView},
    memory_index::{MultiNamespaceIndexCache, RecallRequest, execute_recall},
    model::{
        AccessOp, MemoryKind, MemoryRecord, OWNER_NAMESPACE, RecallMode, RecallOutput,
        SessionBinding, UpsertMemoryInput, UpsertMemoryOutcome, check_namespace_access,
        project_namespace, validate_namespace,
    },
    profile::{
        CompiledProfile, SessionProfileFreezeCache, compile_live_resident_profile,
        compile_resident_profile,
    },
};

const BASE_COOLDOWN_SECS: u64 = 30;
const LONG_REFLECTIVE_COOLDOWN_SECS: u64 = 150;
const MAX_TRACKED_SESSIONS: usize = 256;
const MAX_PENDING_DELIVERIES: usize = 256;
const PENDING_DELIVERY_TTL_SECS: u64 = 300;

pub(crate) struct RecallQueryInput {
    pub namespaces: Vec<String>,
    pub query: String,
    pub mode: RecallMode,
    pub session_id: Option<String>,
    pub limit: usize,
    pub max_chars: usize,
    pub min_score: f32,
    pub include_debug: bool,
}

struct PendingDelivery {
    session_id: String,
    entries: Vec<(String, bool)>,
    created_at: Instant,
}

#[derive(Default)]
struct SessionRecallTracker {
    /// Pending contribution ID -> staged delivery metadata.
    pending: HashMap<String, PendingDelivery>,
    /// Delivered memories per session: memory_id -> expiry timestamp (or permanent until compact).
    delivered: HashMap<String, HashMap<String, Instant>>,
    /// Unconsolidated turn count since last extraction trigger per session.
    turns_since_consolidate: HashMap<String, usize>,
    /// Last activity timestamp per session for bounded LRU eviction.
    last_seen: HashMap<String, Instant>,
}

impl SessionRecallTracker {
    fn touch_and_prune(&mut self, session_id: &str, now: Instant) {
        self.last_seen.insert(session_id.to_owned(), now);
        let ttl = Duration::from_secs(PENDING_DELIVERY_TTL_SECS);
        self.pending
            .retain(|_, item| now.saturating_duration_since(item.created_at) <= ttl);
        while self.pending.len() > MAX_PENDING_DELIVERIES {
            let Some(oldest_id) = self
                .pending
                .iter()
                .min_by_key(|(_, item)| item.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.pending.remove(&oldest_id);
        }
        while self.last_seen.len() > MAX_TRACKED_SESSIONS {
            let Some(oldest_sid) = self
                .last_seen
                .iter()
                .filter(|(k, _)| k.as_str() != session_id)
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.last_seen.remove(&oldest_sid);
            self.delivered.remove(&oldest_sid);
            self.turns_since_consolidate.remove(&oldest_sid);
        }
    }
}

/// Shared memory engine owned by one extension generation.
pub(crate) struct MemoryEngine {
    db: RwLock<Option<Arc<MemoryDb>>>,
    embeddings: RwLock<Option<Arc<EmbeddingHub>>>,
    host: RwLock<Option<ExtensionHost>>,
    index_cache: Arc<MultiNamespaceIndexCache>,
    profile_cache: Arc<SessionProfileFreezeCache>,
    recall_tracker: Mutex<SessionRecallTracker>,
    config: Arc<RwLock<MemoryConfig>>,
    backfill_running: Arc<std::sync::atomic::AtomicBool>,
}

impl MemoryEngine {
    pub(crate) fn new(config: Arc<RwLock<MemoryConfig>>) -> Self {
        Self {
            db: RwLock::new(None),
            embeddings: RwLock::new(None),
            host: RwLock::new(None),
            index_cache: Arc::new(MultiNamespaceIndexCache::default()),
            profile_cache: Arc::new(SessionProfileFreezeCache::default()),
            recall_tracker: Mutex::new(SessionRecallTracker::default()),
            config,
            backfill_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn initialize(
        &self,
        data_root: PathBuf,
        host: Option<ExtensionHost>,
    ) -> Result<(), ExtensionError> {
        let db = Arc::new(MemoryDb::open(&data_root).map_err(db_err)?);
        *self.db.write() = Some(db);

        let embed_cfg = self.config.read().embedding.clone();
        let hub = Arc::new(EmbeddingHub::new(&data_root, &embed_cfg));
        let active_model_id = hub.active_backend().map(|b| b.model_id().to_owned());
        self.index_cache.set_active_model_id(active_model_id);
        *self.embeddings.write() = Some(hub);

        *self.host.write() = host;
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        self.reset_runtime_caches();
        *self.host.write() = None;
        *self.embeddings.write() = None;
        *self.db.write() = None;
    }

    pub(crate) fn db(&self) -> Result<Arc<MemoryDb>, ExtensionError> {
        self.db
            .read()
            .as_ref()
            .cloned()
            .ok_or_else(|| ExtensionError::Internal("memory database is not initialized".into()))
    }

    pub(crate) fn embeddings(&self) -> Result<Arc<EmbeddingHub>, ExtensionError> {
        self.embeddings.read().as_ref().cloned().ok_or_else(|| {
            ExtensionError::Internal("memory embedding hub is not initialized".into())
        })
    }

    pub(crate) fn host(&self) -> Option<ExtensionHost> {
        self.host.read().clone()
    }

    pub(crate) fn config(&self) -> MemoryConfig {
        self.config.read().clone()
    }

    pub(crate) fn index_cache(&self) -> &Arc<MultiNamespaceIndexCache> {
        &self.index_cache
    }

    pub(crate) async fn run_blocking<T, F>(self: &Arc<Self>, f: F) -> Result<T, ExtensionError>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> Result<T, ExtensionError> + Send + 'static,
    {
        let eng = Arc::clone(self);
        tokio::task::spawn_blocking(move || f(&eng))
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?
    }

    pub(crate) async fn with_db<T, F>(&self, f: F) -> Result<T, ExtensionError>
    where
        T: Send + 'static,
        F: FnOnce(&MemoryDb) -> DbResult<T> + Send + 'static,
    {
        let db = self.db()?;
        tokio::task::spawn_blocking(move || f(&db).map_err(db_err))
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?
    }

    pub(crate) fn resolve_deduped_scopes(
        &self,
        session_id: Option<&str>,
        working_dir: Option<&str>,
    ) -> Result<Vec<String>, ExtensionError> {
        let (primary_ns, overlays, _) = self.resolve_session_scopes(session_id, working_dir)?;
        let mut scopes = vec![primary_ns];
        for overlay in overlays {
            if !scopes.contains(&overlay) {
                scopes.push(overlay);
            }
        }
        Ok(scopes)
    }

    pub(crate) fn maybe_refresh_markdown_view(&self, db: &MemoryDb, namespace: &str) {
        if self.config.read().export_markdown_view {
            let _ = db.write_markdown_view(namespace);
        }
    }

    pub(crate) fn delete_memories(
        &self,
        namespace: &str,
        ids: Option<&[String]>,
        match_pattern: Option<&str>,
        hard_delete: bool,
    ) -> Result<(Option<String>, Vec<MemoryRecord>), ExtensionError> {
        let db = self.db()?;
        let res = db
            .soft_delete_memories(namespace, ids, match_pattern, hard_delete)
            .map_err(db_err)?;
        self.index_cache.invalidate(namespace);
        if !res.1.is_empty() {
            self.maybe_refresh_markdown_view(&db, namespace);
        }
        Ok(res)
    }

    pub(crate) fn restore_batch(
        &self,
        namespace: &str,
        batch_id: &str,
    ) -> Result<Vec<String>, ExtensionError> {
        let db = self.db()?;
        let ids = db
            .restore_deletion_batch(namespace, batch_id)
            .map_err(db_err)?;
        self.index_cache.invalidate(namespace);
        self.maybe_refresh_markdown_view(&db, namespace);
        Ok(ids)
    }

    pub(crate) fn set_memory_status(
        &self,
        namespace: &str,
        id: &str,
        status: crate::model::MemoryStatus,
    ) -> Result<MemoryRecord, ExtensionError> {
        let db = self.db()?;
        let rec = db
            .set_memory_status(namespace, id, status)
            .map_err(db_err)?;
        self.index_cache.invalidate(namespace);
        self.maybe_refresh_markdown_view(&db, namespace);
        Ok(rec)
    }

    pub(crate) fn update_memory_content(
        &self,
        namespace: &str,
        id: &str,
        content: &str,
        domain: Option<crate::model::MemoryDomain>,
        importance: Option<u8>,
    ) -> Result<MemoryRecord, ExtensionError> {
        let db = self.db()?;
        let rec = db
            .update_memory_content(namespace, id, content, domain, importance)
            .map_err(db_err)?;
        self.index_cache.invalidate(namespace);
        self.maybe_refresh_markdown_view(&db, namespace);
        Ok(rec)
    }

    pub(crate) fn backfill_flag(&self) -> &Arc<std::sync::atomic::AtomicBool> {
        &self.backfill_running
    }

    pub(crate) fn reconfigure_embeddings(&self) {
        let hub = self.embeddings.read().as_ref().cloned();
        if let Some(hub) = hub {
            let embed_cfg = self.config.read().embedding.clone();
            hub.reconfigure(&embed_cfg);
            let active_id = hub.active_backend().map(|b| b.model_id().to_owned());
            self.index_cache.set_active_model_id(active_id);
        }
    }

    pub(crate) fn embedding_status(
        &self,
    ) -> Result<(EmbeddingStatusView, usize, usize), ExtensionError> {
        let hub = self.embeddings()?;
        let status = hub.status();
        let db = self.db()?;
        let (indexed, total) = match status.active_model_id.as_deref() {
            Some(mid) => db.count_vector_coverage(mid).map_err(db_err)?,
            None => (0, db.count_recallable_memories().map_err(db_err)?),
        };
        Ok((status, indexed, total))
    }

    pub(crate) fn reset_runtime_caches(&self) {
        self.profile_cache.reset();
        self.index_cache.invalidate_all();
        let mut tracker = self.recall_tracker.lock();
        tracker.pending.clear();
        tracker.delivered.clear();
        tracker.turns_since_consolidate.clear();
        tracker.last_seen.clear();
    }

    pub(crate) fn invalidate_session_profile(&self, session_id: &str) {
        self.profile_cache.invalidate_session(session_id);
        self.recall_tracker.lock().delivered.remove(session_id);
    }

    /// Resolves `(primary_namespace, read_overlay_namespaces)` for a session:
    /// - Uses explicit `session_bindings` when present (e.g. group/person channel bindings).
    /// - Otherwise defaults to `owner` + `project:<working_dir>` when a workspace is given.
    pub(crate) fn resolve_session_scopes(
        &self,
        session_id: Option<&str>,
        working_dir: Option<&str>,
    ) -> Result<(String, Vec<String>, Option<SessionBinding>), ExtensionError> {
        let db = self.db()?;
        if let Some(sid) = session_id
            && let Some(binding) = db.get_session_binding(sid).map_err(db_err)?
        {
            return Ok((
                binding.namespace.clone(),
                binding.overlay_scopes.clone(),
                Some(binding),
            ));
        }

        let mut overlays = Vec::new();
        if let Some(dir) = working_dir
            && !dir.trim().is_empty()
        {
            let proj_ns = project_namespace(dir);
            let _ = db.ensure_namespace(&proj_ns, crate::config::EXTENSION_ID, Some(dir), None);
            overlays.push(proj_ns);
        }
        Ok((OWNER_NAMESPACE.to_owned(), overlays, None))
    }

    pub(crate) fn authorize_namespace(
        &self,
        caller_extension: &str,
        namespace: &str,
        op: AccessOp,
    ) -> Result<(), ExtensionError> {
        validate_namespace(namespace).map_err(|msg| ExtensionError::invalid_input(msg, None))?;
        let policy: Vec<ServiceNamespaceRule> = self.config.read().service_access_policy.clone();
        if !check_namespace_access(caller_extension, namespace, op, &policy) {
            return Err(ExtensionError::Host(HostError::new(
                WireErrorCode::PermissionDenied,
                format!(
                    "extension '{caller_extension}' cannot {:?} namespace '{namespace}'",
                    op
                ),
            )));
        }
        Ok(())
    }

    pub(crate) fn upsert_memory(
        &self,
        input: UpsertMemoryInput,
    ) -> Result<UpsertMemoryOutcome, ExtensionError> {
        let db = self.db()?;
        let ns = input.namespace.clone();
        let outcome = db.upsert_memory(input).map_err(db_err)?;
        self.index_cache.invalidate(&ns);
        self.maybe_refresh_markdown_view(&db, &ns);
        Ok(outcome)
    }

    pub(crate) async fn recall_async(
        &self,
        input: RecallQueryInput,
    ) -> Result<RecallOutput, ExtensionError> {
        let RecallQueryInput {
            namespaces,
            query,
            mode,
            session_id,
            limit,
            max_chars,
            min_score,
            include_debug,
        } = input;
        let db = self.db()?;
        let cfg = self.config();
        let query_vector = if let Ok(hub) = self.embeddings()
            && let Some(backend) = hub.active_backend()
        {
            match backend.embed_query(&query).await {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => None,
                Err(error) => {
                    tracing::debug!(%error, "memory: query embedding failed, falling back to lexical+graph");
                    None
                },
            }
        } else {
            None
        };

        let cooled_down = match (mode, session_id.as_deref()) {
            (RecallMode::Auto, Some(sid)) => self.active_cooldown_ids(sid),
            _ => HashSet::new(),
        };

        let cache = Arc::clone(&self.index_cache);
        let min_q_chars = cfg.min_recall_query_chars;
        let output = tokio::task::spawn_blocking(move || {
            execute_recall(
                &db,
                &cache,
                RecallRequest {
                    namespaces: &namespaces,
                    query: &query,
                    query_vector: query_vector.as_deref(),
                    mode,
                    limit,
                    max_chars,
                    min_query_chars: min_q_chars,
                    min_score,
                    cooled_down_ids: &cooled_down,
                    include_debug,
                },
            )
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .map_err(db_err)?;

        // Reinforce explicitly recalled records (does not alter Prefix Cache fingerprint).
        if mode == RecallMode::Explicit && !output.items.is_empty() {
            let ids: Vec<String> = output.items.iter().map(|i| i.id.clone()).collect();
            let db_reinf = self.db()?;
            let _ = tokio::task::spawn_blocking(move || {
                db_reinf.record_access_reinforcement(&ids, true)
            })
            .await;
        }
        Ok(output)
    }

    pub(crate) fn compile_profile_sync(
        &self,
        primary_namespace: &str,
        overlay_namespaces: &[String],
        budget_chars: usize,
    ) -> DbResult<CompiledProfile> {
        let db = self.db.read().clone().ok_or_else(|| {
            MemoryDbError::InvalidInput("memory database is not initialized".to_owned())
        })?;
        compile_resident_profile(
            &db,
            &self.index_cache,
            primary_namespace,
            overlay_namespaces,
            budget_chars,
        )
    }

    pub(crate) fn compile_live_profile_sync(
        &self,
        primary_namespace: &str,
        overlay_namespaces: &[String],
        budget_chars: usize,
    ) -> DbResult<CompiledProfile> {
        let db = self.db.read().clone().ok_or_else(|| {
            MemoryDbError::InvalidInput("memory database is not initialized".to_owned())
        })?;
        compile_live_resident_profile(
            &db,
            &self.index_cache,
            primary_namespace,
            overlay_namespaces,
            budget_chars,
        )
    }

    pub(crate) fn compile_frozen_session_profile(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Result<CompiledProfile, ExtensionError> {
        let (primary, overlays, _) = self.resolve_session_scopes(Some(session_id), working_dir)?;
        let budget = self.config.read().profile_budget_chars;
        self.profile_cache
            .get_or_compile(session_id, || {
                self.compile_profile_sync(&primary, &overlays, budget)
            })
            .map_err(db_err)
    }

    pub(crate) fn preload_session_profile(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Result<(), ExtensionError> {
        let (primary, overlays, _) = self.resolve_session_scopes(Some(session_id), working_dir)?;
        let budget = self.config.read().profile_budget_chars;
        self.profile_cache
            .preload(session_id, || {
                self.compile_profile_sync(&primary, &overlays, budget)
            })
            .map_err(db_err)
    }

    // ─── Per-Session Recall Cooldown & Compact Lifecycle ────────────────

    pub(crate) fn stage_pending_delivery(
        &self,
        contribution_id: String,
        session_id: String,
        items: &[crate::model::RecallItem],
    ) {
        let entries = items
            .iter()
            .map(|item| {
                let long_reflective =
                    item.kind == MemoryKind::Reflective && item.content.chars().count() > 180;
                (item.id.clone(), long_reflective)
            })
            .collect();
        let now = Instant::now();
        let mut tracker = self.recall_tracker.lock();
        tracker.touch_and_prune(&session_id, now);
        tracker.pending.insert(
            contribution_id,
            PendingDelivery {
                session_id,
                entries,
                created_at: now,
            },
        );
    }

    pub(crate) fn acknowledge_delivery(&self, contribution_id: &str) -> Vec<String> {
        let mut tracker = self.recall_tracker.lock();
        let Some(pending) = tracker.pending.remove(contribution_id) else {
            return Vec::new();
        };
        let now = Instant::now();
        tracker.touch_and_prune(&pending.session_id, now);
        let delivered = tracker.delivered.entry(pending.session_id).or_default();
        let mut acked_ids = Vec::with_capacity(pending.entries.len());
        for (id, long_reflective) in pending.entries {
            let secs = if long_reflective {
                LONG_REFLECTIVE_COOLDOWN_SECS
            } else {
                BASE_COOLDOWN_SECS
            };
            delivered.insert(id.clone(), now + Duration::from_secs(secs));
            acked_ids.push(id);
        }
        acked_ids
    }

    pub(crate) fn active_cooldown_ids(&self, session_id: &str) -> HashSet<String> {
        let now = Instant::now();
        let mut tracker = self.recall_tracker.lock();
        let ids = {
            let Some(map) = tracker.delivered.get_mut(session_id) else {
                return HashSet::new();
            };
            map.retain(|_, exp| *exp > now);
            map.keys().cloned().collect::<HashSet<_>>()
        };
        if ids.is_empty() {
            tracker.delivered.remove(session_id);
        } else {
            tracker.touch_and_prune(session_id, now);
        }
        ids
    }

    pub(crate) fn on_session_compacted(&self, session_id: &str) {
        self.profile_cache.advance_epoch(session_id);
        let now = Instant::now();
        let mut tracker = self.recall_tracker.lock();
        tracker.touch_and_prune(session_id, now);
        tracker.delivered.remove(session_id);
        tracker
            .turns_since_consolidate
            .insert(session_id.to_owned(), 0);
    }

    pub(crate) fn record_turn_and_check_threshold(
        &self,
        session_id: &str,
        threshold: usize,
    ) -> bool {
        let now = Instant::now();
        let mut tracker = self.recall_tracker.lock();
        tracker.touch_and_prune(session_id, now);
        let count = tracker
            .turns_since_consolidate
            .entry(session_id.to_owned())
            .or_insert(0);
        *count += 1;
        if *count >= threshold {
            *count = 0;
            true
        } else {
            false
        }
    }

    pub(crate) fn list_memories_for_legacy_display(
        &self,
        scopes: &[String],
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, ExtensionError> {
        let db = self.db()?;
        if scopes.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            let output = execute_recall(
                &db,
                &self.index_cache,
                RecallRequest {
                    namespaces: scopes,
                    query: q,
                    query_vector: None,
                    mode: RecallMode::Explicit,
                    limit,
                    max_chars: usize::MAX,
                    min_query_chars: 1,
                    min_score: 0.0,
                    cooled_down_ids: &HashSet::new(),
                    include_debug: false,
                },
            )
            .map_err(db_err)?;
            return Ok(output
                .items
                .into_iter()
                .map(|item| {
                    let prefix = if item.namespace == OWNER_NAMESPACE {
                        "user"
                    } else {
                        "project"
                    };
                    format!("[{prefix}] [{}] {}", item.domain.as_str(), item.content)
                })
                .collect());
        }

        let mut out = Vec::new();
        for ns in scopes {
            let prefix = if ns == OWNER_NAMESPACE {
                "user"
            } else {
                "project"
            };
            let recs: Vec<MemoryRecord> = db.load_recallable_memories(ns).map_err(db_err)?;
            for rec in recs {
                out.push(format!(
                    "[{prefix}] [{}] - {}",
                    rec.domain.as_str(),
                    rec.content
                ));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }
}

pub(crate) fn db_err(error: MemoryDbError) -> ExtensionError {
    match error {
        MemoryDbError::InvalidInput(msg) => ExtensionError::invalid_input(msg, None),
        MemoryDbError::NotFound(msg) => ExtensionError::NotFound(msg),
        MemoryDbError::PermissionDenied(msg) => {
            ExtensionError::Host(HostError::new(WireErrorCode::PermissionDenied, msg))
        },
        other => ExtensionError::Internal(other.to_string()),
    }
}
