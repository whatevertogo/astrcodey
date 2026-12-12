//! Runtime orchestration for Memory v2: per-scope canonical locking, coalescing extraction queue,
//! idle sweeper, vector backfill + old-model cleanup, dream scheduling, L2 dedup/settlement, and
//! clean shutdown (§5.3, §7, §8).

pub(crate) mod dream;
pub(crate) mod extract;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks},
    host::ExtensionHost,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, OwnedMutexGuard};

use crate::{
    access::AccessController,
    config::{EXTENSION_ID, MemoryConfig},
    embedding::{EmbeddingBackend, EmbeddingHub, quantize_i8},
    model::Scope,
    pipeline::{
        dream::{CodeRefVerifier, DreamReport, run_dream},
        extract::{ExtractionJob, ExtractionSummary, run_extraction_job},
    },
    store::{
        DbHandle, StoreManager,
        reader::{has_vectors_for_other_models, list_records_missing_vector},
        writer::WriteCommand,
    },
};

const PIPELINE_TICK_INTERVAL: Duration = Duration::from_secs(15);
const PROJECT_IDLE_EVICT_DURATION: Duration = Duration::from_secs(600);
const VECTOR_BACKFILL_BATCH_SIZE: usize = 32;
const PENDING_L2_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
struct DirtySession {
    project_key: Option<String>,
    last_turn_at: Instant,
}

struct PendingL2Entry {
    created_at: Instant,
    /// `(is_project_db, optional_project_key, record_ids)`
    by_db: Vec<(Option<String>, Vec<String>)>,
}

/// Active initialized state created in `Extension::start()` and torn down in `Extension::stop()`.
pub(crate) struct MemoryState {
    pub store: Arc<StoreManager>,
    pub embedding: Arc<EmbeddingHub>,
    pub access: Arc<AccessController>,
    pub code_verifier: Arc<CodeRefVerifier>,
    pub host: ExtensionHost,
    pub tasks: ExtensionTasks,
    pub config: Arc<RwLock<MemoryConfig>>,
    scope_locks: Mutex<HashMap<Scope, Arc<tokio::sync::Mutex<()>>>>,
    /// Keyed by `(session_id, caller_extension_id)` so internal `astrcode.memory` jobs never
    /// coalesce with external service callers (`astrcode-channels`) and trust surfaces never mix.
    pending_extractions: Mutex<HashMap<(String, String), ExtractionJob>>,
    dirty_sessions: Mutex<HashMap<String, DirtySession>>,
    last_provider_at: Mutex<HashMap<String, Instant>>,
    /// Session-local set of record IDs already durably injected via L2 (prevents repeat injection).
    injected_l2_ids: Mutex<HashMap<String, HashSet<String>>>,
    /// Prepared L2 contributions awaiting `acknowledge()` after durable provider commit.
    pending_l2: Mutex<HashMap<(String, String), PendingL2Entry>>,
    /// Pending workspace code-ref verification jobs drained by the lifecycle-managed worker.
    pending_code_ref_checks: Mutex<HashMap<String, PathBuf>>,
    writes_since_dream: AtomicUsize,
    last_activity_at: Mutex<Instant>,
    wake_notify: Notify,
}

impl MemoryState {
    pub(crate) fn config_snapshot(&self) -> MemoryConfig {
        self.config.read().clone()
    }

    pub(crate) fn active_embedding(&self) -> Option<Arc<dyn EmbeddingBackend>> {
        self.embedding.active_backend()
    }

    pub(crate) fn record_write_activity(&self, count: usize) {
        if count > 0 {
            self.writes_since_dream.fetch_add(count, Ordering::Relaxed);
            *self.last_activity_at.lock() = Instant::now();
            self.wake_notify.notify_one();
        }
    }

    pub(crate) fn record_provider_activity(&self, session_id: &str) {
        let now = Instant::now();
        self.last_provider_at
            .lock()
            .insert(session_id.to_owned(), now);
        *self.last_activity_at.lock() = now;
    }

    pub(crate) fn is_prefix_cache_warm(&self, session_id: &str, ttl_secs: u64) -> bool {
        self.last_provider_at
            .lock()
            .get(session_id)
            .is_some_and(|ts| ts.elapsed() < Duration::from_secs(ttl_secs))
    }

    pub(crate) fn mark_session_dirty(&self, session_id: &str, project_key: Option<String>) {
        let now = Instant::now();
        self.dirty_sessions.lock().insert(
            session_id.to_owned(),
            DirtySession {
                project_key,
                last_turn_at: now,
            },
        );
        *self.last_activity_at.lock() = now;
    }

    pub(crate) fn clear_session_runtime_state(&self, session_id: &str) {
        self.dirty_sessions.lock().remove(session_id);
        self.last_provider_at.lock().remove(session_id);
        self.injected_l2_ids.lock().remove(session_id);
        self.pending_l2
            .lock()
            .retain(|(sid, _), _| sid != session_id);
        self.access.evict_session(session_id);
    }

    pub(crate) fn already_injected_l2_ids(&self, session_id: &str) -> HashSet<String> {
        self.injected_l2_ids
            .lock()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn stage_l2_contribution(
        &self,
        session_id: &str,
        contribution_id: &str,
        records: &[(Scope, String)],
    ) {
        let mut grouped: HashMap<Option<String>, Vec<String>> = HashMap::new();
        for (scope, id) in records {
            let db_key = scope.kind.lives_in_project_db().then(|| scope.id.clone());
            grouped.entry(db_key).or_default().push(id.clone());
        }
        let mut guard = self.pending_l2.lock();
        guard.retain(|_, v| v.created_at.elapsed() < PENDING_L2_TTL);
        guard.insert(
            (session_id.to_owned(), contribution_id.to_owned()),
            PendingL2Entry {
                created_at: Instant::now(),
                by_db: grouped.into_iter().collect(),
            },
        );
    }

    pub(crate) async fn acknowledge_l2_contribution(
        &self,
        session_id: &str,
        contribution_id: &str,
    ) {
        let entry = self
            .pending_l2
            .lock()
            .remove(&(session_id.to_owned(), contribution_id.to_owned()));
        let Some(entry) = entry else {
            return;
        };

        let mut all_ids = Vec::new();
        for (project_key, ids) in entry.by_db {
            all_ids.extend(ids.iter().cloned());
            match project_key {
                None => {
                    self.store
                        .global()
                        .writer()
                        .try_send_fire_and_forget(WriteCommand::BumpUsage { record_ids: ids });
                },
                Some(pk) => {
                    if let Ok(Some(handle)) = self.store.open_project_if_exists(&pk).await {
                        handle
                            .writer()
                            .try_send_fire_and_forget(WriteCommand::BumpUsage { record_ids: ids });
                    }
                },
            }
        }
        if !all_ids.is_empty() {
            self.injected_l2_ids
                .lock()
                .entry(session_id.to_owned())
                .or_default()
                .extend(all_ids);
        }
    }

    /// Enqueues an extraction job, coalescing with any already-queued job for the same session (§5.3).
    pub(crate) fn enqueue_extraction(&self, job: ExtractionJob) {
        let mut queue = self.pending_extractions.lock();
        let key = (job.session_id.clone(), job.caller_extension_id.clone());
        if let Some(existing) = queue.get_mut(&key) {
            coalesce_jobs(existing, job);
        } else {
            queue.insert(key, job);
        }
        drop(queue);
        self.wake_notify.notify_one();
    }

    /// Acquires per-scope async locks in canonical `Scope` order (`Owner < Project < Person < Group`)
    /// so concurrent multi-scope extractions can never deadlock (§5.3).
    pub(crate) async fn acquire_scope_locks(&self, scopes: &[Scope]) -> Vec<OwnedMutexGuard<()>> {
        let mut canonical = scopes.to_vec();
        canonical.sort();
        canonical.dedup();

        let mutexes: Vec<Arc<tokio::sync::Mutex<()>>> = {
            let mut pool = self.scope_locks.lock();
            canonical
                .into_iter()
                .map(|s| {
                    Arc::clone(
                        pool.entry(s)
                            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
                    )
                })
                .collect()
        };

        let mut guards = Vec::with_capacity(mutexes.len());
        for mtx in mutexes {
            guards.push(mtx.lock_owned().await);
        }
        guards
    }

    /// Runs one extraction job immediately under canonical per-scope locks (used by `memory.ingest@2`
    /// and by the background worker).
    pub(crate) async fn execute_extraction(
        &self,
        job: &ExtractionJob,
    ) -> Result<ExtractionSummary, String> {
        let _guards = self.acquire_scope_locks(&job.target_scopes).await;
        let cfg = self.config_snapshot();
        let emb = self.active_embedding();
        let summary = run_extraction_job(&self.store, emb.as_ref(), &self.host, &cfg, job).await?;
        if summary.ops_applied > 0 {
            self.record_write_activity(summary.ops_applied);
        }
        if summary.has_more_turns && job.caller_extension_id == EXTENSION_ID {
            let project_key = job
                .target_scopes
                .iter()
                .find(|s| s.kind == crate::model::ScopeKind::Project)
                .map(|s| s.id.clone());
            self.mark_session_dirty(&job.session_id, project_key);
        }
        Ok(summary)
    }

    pub(crate) async fn run_dream_now(
        &self,
        target_scope: Option<&Scope>,
    ) -> Result<DreamReport, String> {
        let cfg = self.config_snapshot();
        let report = run_dream(&self.store, Some(&self.host), &cfg, target_scope).await?;
        if target_scope.is_none() {
            self.writes_since_dream.store(0, Ordering::Relaxed);
        }
        Ok(report)
    }

    pub(crate) fn wake_workers(&self) {
        self.wake_notify.notify_one();
    }

    pub(crate) fn schedule_code_ref_check(&self, project_key: String, working_dir: PathBuf) {
        self.pending_code_ref_checks
            .lock()
            .insert(project_key, working_dir);
        self.wake_notify.notify_one();
    }
}

/// Top-level facade shared across all extension hooks, tools, services, and HTTP routes.
pub(crate) struct MemoryRuntime {
    config: Arc<RwLock<MemoryConfig>>,
    state: RwLock<Option<Arc<MemoryState>>>,
}

impl MemoryRuntime {
    pub(crate) fn new(config: Arc<RwLock<MemoryConfig>>) -> Self {
        Self {
            config,
            state: RwLock::new(None),
        }
    }

    pub(crate) fn start(
        &self,
        data_root: PathBuf,
        host: ExtensionHost,
        tasks: &ExtensionTasks,
    ) -> Result<Arc<MemoryState>, ExtensionError> {
        let cfg_snapshot = self.config.read().clone();
        let store = Arc::new(StoreManager::open(data_root.clone()).map_err(|e| {
            ExtensionError::Internal(format!("failed to initialize memory v2 store: {e}"))
        })?);
        let embedding = Arc::new(EmbeddingHub::new(&data_root, &cfg_snapshot.embedding));

        let state = Arc::new(MemoryState {
            store,
            embedding,
            access: Arc::new(AccessController::default()),
            code_verifier: Arc::new(CodeRefVerifier::default()),
            host,
            tasks: tasks.clone(),
            config: Arc::clone(&self.config),
            scope_locks: Mutex::new(HashMap::new()),
            pending_extractions: Mutex::new(HashMap::new()),
            dirty_sessions: Mutex::new(HashMap::new()),
            last_provider_at: Mutex::new(HashMap::new()),
            injected_l2_ids: Mutex::new(HashMap::new()),
            pending_l2: Mutex::new(HashMap::new()),
            pending_code_ref_checks: Mutex::new(HashMap::new()),
            writes_since_dream: AtomicUsize::new(0),
            last_activity_at: Mutex::new(Instant::now()),
            wake_notify: Notify::new(),
        });

        *self.state.write() = Some(Arc::clone(&state));

        let worker_state = Arc::clone(&state);
        let cancel = tasks.cancellation();
        tasks.spawn("memory-v2-pipeline", async move {
            run_background_pipeline(worker_state, cancel).await;
        });

        Ok(state)
    }

    pub(crate) fn state(&self) -> Result<Arc<MemoryState>, ExtensionError> {
        self.state.read().clone().ok_or_else(|| {
            ExtensionError::Internal("memory extension has not been started yet".into())
        })
    }

    pub(crate) fn state_opt(&self) -> Option<Arc<MemoryState>> {
        self.state.read().clone()
    }

    pub(crate) async fn stop(&self) {
        let state = self.state.write().take();
        if let Some(state) = state {
            // Drain any already-queued extraction jobs only if quick? No — stop() must shut down
            // promptly; cancel background download and drain SQLite writers cleanly.
            if let Some(ctrl) = state.embedding.cancel_download() {
                ctrl.wait_finished().await;
            }
            state.embedding.release_active_backend();
            state.store.shutdown().await;
        }
    }
}

async fn run_background_pipeline(
    state: Arc<MemoryState>,
    cancel: tokio_util::sync::CancellationToken,
) {
    tracing::debug!("memory v2 background pipeline worker started");
    state.store.rebuild_pending_fts_indices().await;
    let mut ticker = tokio::time::interval(PIPELINE_TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::debug!("memory v2 background pipeline worker stopping");
                return;
            }
            _ = state.wake_notify.notified() => {}
            _ = ticker.tick() => {}
        }

        if cancel.is_cancelled() {
            return;
        }

        // 0. Rebuild FTS5 indexes on any DB whose tokenizer version changed (§5.2).
        state.store.rebuild_pending_fts_indices().await;

        // 1. Drain queued coalesced extraction jobs.
        while !cancel.is_cancelled() {
            let next_job = {
                let mut q = state.pending_extractions.lock();
                q.keys().next().cloned().and_then(|k| q.remove(&k))
            };
            let Some(job) = next_job else {
                break;
            };
            if let Err(error) = state.execute_extraction(&job).await {
                tracing::warn!(
                    session_id = %job.session_id,
                    trigger = %job.trigger,
                    %error,
                    "background memory extraction failed"
                );
            }
        }

        // 2. Sweep idle dirty user sessions (primary extraction path, §8.1).
        let cfg = state.config_snapshot();
        if cfg.auto_extract {
            let idle_threshold = Duration::from_secs(cfg.idle_extract_secs);
            let due_sessions: Vec<(String, DirtySession)> = {
                let mut dirty = state.dirty_sessions.lock();
                let due_keys: Vec<String> = dirty
                    .iter()
                    .filter(|(_, info)| info.last_turn_at.elapsed() >= idle_threshold)
                    .map(|(k, _)| k.clone())
                    .collect();
                due_keys
                    .into_iter()
                    .filter_map(|k| dirty.remove(&k).map(|v| (k, v)))
                    .collect()
            };

            for (session_id, info) in due_sessions {
                if cancel.is_cancelled() {
                    return;
                }
                let mut scopes = vec![Scope::owner()];
                if let Some(pk) = info.project_key {
                    scopes.push(Scope::project(pk));
                }
                let warm = state.is_prefix_cache_warm(&session_id, cfg.prefix_cache_ttl_secs);
                let job = ExtractionJob {
                    session_id,
                    target_scopes: scopes,
                    seq_from: None,
                    seq_to: None,
                    filter_message_ids: None,
                    prefix_cursor: None,
                    speakers: HashMap::new(),
                    custom_instructions: None,
                    surface: None,
                    caller_extension_id: EXTENSION_ID.to_owned(),
                    trigger: "idle_sweep".to_owned(),
                    prefix_cache_warm: warm,
                };
                if let Err(error) = state.execute_extraction(&job).await {
                    tracing::warn!(
                        session_id = %job.session_id,
                        %error,
                        "idle sweep memory extraction failed"
                    );
                }
            }
        }

        // 3. Vector backfill + old-model vector cleanup (§5.2).
        if let Some(backend) = state.active_embedding() {
            run_vector_backfill_pass(&state, &backend).await;
        }

        // 4. Idle dream consolidation (§8.6).
        let writes = state.writes_since_dream.load(Ordering::Relaxed);
        let idle_elapsed = state.last_activity_at.lock().elapsed();
        if cfg.auto_extract
            && writes >= cfg.dream_min_writes
            && idle_elapsed >= Duration::from_secs(cfg.dream_idle_secs)
            && !cancel.is_cancelled()
        {
            match state.run_dream_now(None).await {
                Ok(_) => {},
                Err(error) => {
                    tracing::warn!(%error, "idle dream consolidation failed");
                },
            }
        }

        // 5. Drain pending M6 project code-reference verifications.
        let code_checks: Vec<(String, PathBuf)> =
            state.pending_code_ref_checks.lock().drain().collect();
        for (project_key, working_dir) in code_checks {
            if cancel.is_cancelled() {
                return;
            }
            let budget = cfg.l1_project_token_budget;
            state
                .code_verifier
                .verify_project_records(&state.store, &project_key, &working_dir, budget)
                .await;
        }

        // 6. Evict idle project SQLite handles so Windows directory locks don't linger (§5.4).
        let active_projects: HashSet<String> = state
            .dirty_sessions
            .lock()
            .values()
            .filter_map(|d| d.project_key.clone())
            .collect();
        state
            .store
            .evict_idle_projects(PROJECT_IDLE_EVICT_DURATION, &active_projects)
            .await;
    }
}

async fn run_vector_backfill_pass(state: &MemoryState, backend: &Arc<dyn EmbeddingBackend>) {
    let model_id = backend.model_id().to_owned();
    let global = Arc::clone(state.store.global());
    backfill_one_db(state, &global, backend, &model_id).await;

    if let Ok(keys) = state.store.list_project_keys() {
        for key in keys {
            if let Ok(Some(handle)) = state.store.open_project_if_exists(&key).await {
                backfill_one_db(state, &handle, backend, &model_id).await;
            }
        }
    }
}

async fn backfill_one_db(
    state: &MemoryState,
    handle: &Arc<DbHandle>,
    backend: &Arc<dyn EmbeddingBackend>,
    model_id: &str,
) {
    let m = model_id.to_owned();
    let missing = match state
        .store
        .read(handle, move |conn| {
            list_records_missing_vector(conn, &m, VECTOR_BACKFILL_BATCH_SIZE)
        })
        .await
    {
        Ok(items) => items,
        Err(error) => {
            tracing::debug!(%error, "vector backfill scan failed");
            return;
        },
    };

    if missing.is_empty() {
        // Backfill finished for this DB -> delete vectors belonging to retired models (§5.2).
        let m_keep = model_id.to_owned();
        let has_stale = state
            .store
            .read(handle, move |conn| {
                has_vectors_for_other_models(conn, &m_keep)
            })
            .await
            .unwrap_or(false);
        if has_stale {
            let keep = model_id.to_owned();
            if let Ok(removed) = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::DeleteStaleModelVectors {
                    keep_model_id: keep,
                    reply,
                })
                .await
                && removed > 0
            {
                tracing::info!(
                    model_id,
                    removed,
                    "purged retired embedding model vectors after backfill completion"
                );
            }
        }
        return;
    }

    let texts: Vec<String> = missing
        .iter()
        .map(|(_, content, topic)| match topic.as_deref() {
            Some(t) if !t.trim().is_empty() => format!("{t}: {content}"),
            _ => content.clone(),
        })
        .collect();

    let embeddings = match backend.embed_passages(&texts).await {
        Ok(v) if v.len() == missing.len() => v,
        Ok(_) => return,
        Err(error) => {
            tracing::debug!(%error, "vector backfill embedding call failed");
            return;
        },
    };

    let mut entries = Vec::with_capacity(missing.len());
    for ((id, _, _), vec_f32) in missing.into_iter().zip(embeddings) {
        if vec_f32.is_empty() {
            continue;
        }
        let dim = vec_f32.len();
        let (scale, bytes) = quantize_i8(&vec_f32);
        entries.push((id, dim, scale, bytes));
    }
    if entries.is_empty() {
        return;
    }

    let mid = model_id.to_owned();
    if let Err(error) = handle
        .writer()
        .send_and_wait(|reply| WriteCommand::UpsertVectors {
            model_id: mid,
            entries,
            reply,
        })
        .await
    {
        tracing::debug!(%error, "vector backfill write failed");
    } else if texts.len() == VECTOR_BACKFILL_BATCH_SIZE {
        // More records may remain; nudge loop for next pass.
        state.wake_notify.notify_one();
    }
}

fn coalesce_jobs(existing: &mut ExtractionJob, incoming: ExtractionJob) {
    for scope in incoming.target_scopes {
        if !existing.target_scopes.contains(&scope) {
            existing.target_scopes.push(scope);
        }
    }
    existing.target_scopes.sort();
    existing.seq_from = match (existing.seq_from, incoming.seq_from) {
        (Some(a), Some(b)) => Some(a.min(b)),
        _ => None,
    };
    existing.seq_to = match (existing.seq_to, incoming.seq_to) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    };
    if let Some(incoming_ids) = incoming.filter_message_ids {
        // When `existing.filter_message_ids` is `None`, the unfiltered range already covers everything.
        if let Some(set) = &mut existing.filter_message_ids {
            set.extend(incoming_ids);
        }
    } else {
        existing.filter_message_ids = None;
    }
    existing.speakers.extend(incoming.speakers);
    // Monotonically preserve the strictest surface: once `Group` is present, never downgrade back
    // to `Direct`/`None` so the §8.4 group-chat trust gate cannot be bypassed by coalescing.
    if incoming.surface == Some(crate::model::SurfaceKind::Group) {
        existing.surface = Some(crate::model::SurfaceKind::Group);
    } else if existing.surface.is_none() {
        existing.surface = incoming.surface;
    }
    if incoming.prefix_cursor.is_some() {
        existing.prefix_cursor = incoming.prefix_cursor;
    }
    existing.prefix_cache_warm |= incoming.prefix_cache_warm;
    if incoming.custom_instructions.is_some() {
        existing.custom_instructions = incoming.custom_instructions;
    }
}
