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
    access::{AccessController, project_key_opt},
    config::{EXTENSION_ID, ExtractMode, MemoryConfig},
    embedding::{EmbeddingBackend, EmbeddingHub, quantize_i8},
    model::{Scope, now_rfc3339},
    pipeline::{
        dream::{CodeRefVerifier, DreamReport, run_dream},
        extract::{ExtractionJob, ExtractionSummary, run_extraction_job},
    },
    store::{
        DbHandle, StoreManager,
        reader::{
            get_extraction_cursor, get_meta_value, has_vectors_for_other_models,
            list_records_missing_vector, list_user_root_session_bindings, open_read_only,
        },
        writer::WriteCommand,
    },
};

pub(crate) const META_KEY_LAST_DAILY_EXTRACT_AT: &str = "last_daily_extract_at";
const PIPELINE_TICK_INTERVAL: Duration = Duration::from_secs(15);
const PROJECT_IDLE_EVICT_DURATION: Duration = Duration::from_secs(600);
const VECTOR_BACKFILL_BATCH_SIZE: usize = 32;
const PENDING_L2_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default)]
pub(crate) struct DailyConsolidationReport {
    pub sessions_scanned: usize,
    pub sessions_extracted: usize,
    pub ops_applied: usize,
    pub ops_dropped: usize,
    pub superseded: usize,
    pub dream_scopes_run: usize,
    pub last_daily_extract_at: String,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DailyScheduleInput {
    pub now: jiff::Timestamp,
    pub local_hour: u8,
    pub last_daily_extract_at: Option<jiff::Timestamp>,
    pub interval_hours: u32,
    pub preferred_hour_local: Option<u8>,
    pub idle_elapsed: Duration,
    pub min_idle_secs: u64,
    pub has_backlog: bool,
}

/// Pure predicate deciding whether `daily` consolidation should trigger on the current worker tick.
///
/// Rules:
/// - Always requires user/provider inactivity of at least `min_idle_secs`.
/// - When `last_daily_extract_at` is absent (fresh DB or never ran): triggers once idle whenever
///   there is backlog (and local hour matches `preferred_hour_local` if configured).
/// - When `last_daily_extract_at` is present:
///   - Without `preferred_hour_local`: triggers once `elapsed >= interval_hours`.
///   - With `preferred_hour_local`: triggers during that local hour once at least
///     `max(1h, interval_hours - 1h)` has passed, OR as an overdue catch-up once
///     `elapsed >= interval_hours + 1h` (e.g. after machine sleep / daemon restart).
pub(crate) fn should_trigger_daily_consolidation(input: DailyScheduleInput) -> bool {
    if input.idle_elapsed < Duration::from_secs(input.min_idle_secs) {
        return false;
    }
    let interval_secs = i64::from(input.interval_hours.max(1)) * 3600;
    match input.last_daily_extract_at {
        None => {
            if !input.has_backlog {
                return false;
            }
            match input.preferred_hour_local {
                Some(pref_h) => input.local_hour == pref_h,
                None => true,
            }
        },
        Some(last) => {
            let elapsed_secs = input.now.as_second() - last.as_second();
            match input.preferred_hour_local {
                None => elapsed_secs >= interval_secs,
                Some(pref_h) => {
                    let window_min_secs = (interval_secs - 3600).max(3600);
                    let in_preferred_window =
                        input.local_hour == pref_h && elapsed_secs >= window_min_secs;
                    let overdue_catchup = elapsed_secs >= interval_secs + 3600;
                    in_preferred_window || overdue_catchup
                },
            }
        },
    }
}

#[derive(Debug, Clone)]
struct DirtySession {
    project_key: Option<String>,
    last_turn_at: Instant,
}

struct PendingL2Entry {
    created_at: Instant,
    records: Vec<(Scope, String)>,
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
    /// Sessions flagged for the next `daily` consolidation batch (survives `SessionShutdown`;
    /// cleared only upon `SessionDeleted` or successful extraction).
    pending_daily_sessions: Mutex<HashMap<String, Option<String>>>,
    /// Cached RFC3339 timestamp of the last completed daily batch (`meta.last_daily_extract_at`).
    last_daily_extract_at: Mutex<Option<String>>,
    /// Prevents concurrent daily consolidation batches from overlapping.
    daily_consolidation_lock: tokio::sync::Mutex<()>,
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
                project_key: project_key.clone(),
                last_turn_at: now,
            },
        );
        self.pending_daily_sessions
            .lock()
            .insert(session_id.to_owned(), project_key);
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

    pub(crate) fn remove_pending_daily_session(&self, session_id: &str) {
        self.pending_daily_sessions.lock().remove(session_id);
    }

    pub(crate) fn last_daily_extract_at(&self) -> Option<String> {
        self.last_daily_extract_at.lock().clone()
    }

    pub(crate) fn pending_daily_session_count(&self) -> usize {
        self.pending_daily_sessions.lock().len()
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
        records: Vec<(Scope, String)>,
    ) {
        let mut guard = self.pending_l2.lock();
        guard.retain(|_, v| v.created_at.elapsed() < PENDING_L2_TTL);
        guard.insert(
            (session_id.to_owned(), contribution_id.to_owned()),
            PendingL2Entry {
                created_at: Instant::now(),
                records,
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

        let mut grouped: HashMap<Option<String>, Vec<String>> = HashMap::new();
        let mut all_ids = Vec::with_capacity(entry.records.len());
        for (scope, record_id) in entry.records {
            let db_key = scope.kind.lives_in_project_db().then(|| scope.id.clone());
            grouped.entry(db_key).or_default().push(record_id.clone());
            all_ids.push(record_id);
        }

        for (project_key, ids) in grouped {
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

    /// Runs one Daily Consolidation pass:
    /// 1. Discovers pending/unextracted root user sessions (from in-memory backlog, host
    ///    `session_inspect.list_sessions()`, and persisted `session_bindings` after restarts).
    /// 2. Extracts each session chronologically using plain snippet calls (NO stale H1 session
    ///    prefix) so every session in the batch shares the exact same static system prefix cache.
    /// 3. Immediately runs `dream` on every modified scope (and sweeps deterministic expiry).
    /// 4. Persists `last_daily_extract_at` in global DB `meta` so restarts accurately resume.
    pub(crate) async fn run_daily_consolidation(
        &self,
        trigger: &str,
        run_dream_on_changed: bool,
    ) -> Result<DailyConsolidationReport, String> {
        let _batch_guard = self.daily_consolidation_lock.lock().await;
        let mut report = DailyConsolidationReport::default();

        // 1. Gather candidate user root sessions: `(session_id, project_key, sort_updated_at)`.
        let mut candidates: HashMap<String, (Option<String>, String)> = HashMap::new();
        {
            let pending = self.pending_daily_sessions.lock();
            for (sid, pk) in pending.iter() {
                candidates.insert(sid.clone(), (pk.clone(), String::new()));
            }
        }
        {
            let dirty = self.dirty_sessions.lock();
            for (sid, info) in dirty.iter() {
                candidates
                    .entry(sid.clone())
                    .or_insert_with(|| (info.project_key.clone(), String::new()));
            }
        }

        // Cross-check host session list for any user root sessions created before a daemon restart.
        if let Ok(inspect) = self.host.session_inspect()
            && let Ok(listed) = inspect.list().await
        {
            for item in listed.sessions {
                if item.source_extension.is_some() || item.parent_session_id.is_some() {
                    continue;
                }
                let pk = project_key_opt(std::path::Path::new(&item.working_dir));
                let latest_seq = item.latest_cursor.trim().parse::<u64>().unwrap_or(0);
                let sid_c = item.session_id.clone();
                let stored_cursor = self
                    .store
                    .read_global(move |conn| get_extraction_cursor(conn, &sid_c))
                    .await
                    .ok()
                    .unwrap_or(0);
                if let Some(existing) = candidates.get_mut(&item.session_id) {
                    if existing.0.is_none() {
                        existing.0 = pk;
                    }
                    existing.1 = item.updated_at;
                } else if latest_seq == 0 || latest_seq > stored_cursor {
                    candidates.insert(item.session_id, (pk, item.updated_at));
                }
            }
        }

        // Also check durable `session_bindings` (catches user root sessions even if host list is empty).
        if let Ok(bindings) = self
            .store
            .read_global(|conn| list_user_root_session_bindings(conn, 200))
            .await
        {
            for b in bindings {
                candidates
                    .entry(b.session_id)
                    .or_insert_with(|| (b.project_key, b.updated_at));
            }
        }

        let mut ordered: Vec<(String, Option<String>, String)> = candidates
            .into_iter()
            .map(|(sid, (pk, updated_at))| (sid, pk, updated_at))
            .collect();
        // Group by `project_key` (with chronological order inside each group) so adjacent daily
        // extractions share identical `scopes + guidance + Existing Profiles` KV-cache prefixes.
        sort_daily_candidates(&mut ordered);

        report.sessions_scanned = ordered.len();
        let mut changed_scopes: HashSet<Scope> = HashSet::new();

        // 2. Extract chronologically using plain snippet calls (`prefix_cache_warm = false`,
        //    `prefix_cursor = None`) so every session reuses the identical static system prompt cache.
        for (session_id, project_key, _) in ordered {
            let mut target_scopes = vec![Scope::owner()];
            if let Some(ref pk) = project_key {
                target_scopes.push(Scope::project(pk));
            }
            let job = ExtractionJob {
                session_id: session_id.clone(),
                target_scopes: target_scopes.clone(),
                seq_from: None,
                seq_to: None,
                filter_message_ids: None,
                prefix_cursor: None,
                speakers: HashMap::new(),
                custom_instructions: None,
                surface: None,
                caller_extension_id: EXTENSION_ID.to_owned(),
                trigger: trigger.to_owned(),
                prefix_cache_warm: false,
            };
            match self.execute_extraction(&job).await {
                Ok(summary) => {
                    if !summary.has_more_turns {
                        self.pending_daily_sessions.lock().remove(&session_id);
                        self.dirty_sessions.lock().remove(&session_id);
                    }
                    if !summary.skipped_empty {
                        report.sessions_extracted += 1;
                    }
                    report.ops_applied += summary.ops_applied;
                    report.ops_dropped += summary.ops_dropped;
                    report.superseded += summary.superseded_ids.len();
                    if summary.ops_applied > 0 {
                        for sc in target_scopes {
                            changed_scopes.insert(sc);
                        }
                    }
                },
                Err(err) => {
                    tracing::warn!(session_id = %session_id, trigger, error = %err, "daily batch extraction failed for session");
                    report.errors.push(format!("{session_id}: {err}"));
                },
            }
        }

        // 3. Always run 0-LLM deterministic expiry/staleness cleanup on modified scopes; only
        //    invoke LLM profile synthesis when `writes_since_dream >= cfg.dream_min_writes` or
        //    on an explicit manual trigger (resetting the counter only after LLM dream succeeds).
        if run_dream_on_changed {
            let cfg = self.config_snapshot();
            let run_llm_dream = should_run_llm_dream_in_daily(
                trigger,
                self.writes_since_dream.load(Ordering::Relaxed),
                cfg.dream_min_writes,
            );
            let dream_host = run_llm_dream.then_some(&self.host);
            let mut llm_dream_succeeded = 0usize;
            let mut dream_targets: Vec<Scope> = changed_scopes.into_iter().collect();
            dream_targets.sort();
            for scope in dream_targets {
                let _locks = self.acquire_scope_locks(std::slice::from_ref(&scope)).await;
                match run_dream(&self.store, dream_host, &cfg, Some(&scope)).await {
                    Ok(_) => {
                        report.dream_scopes_run += 1;
                        if run_llm_dream {
                            llm_dream_succeeded += 1;
                        }
                    },
                    Err(err) => {
                        tracing::warn!(scope = %scope.display_label(), error = %err, "post-daily dream failed for scope");
                        report
                            .errors
                            .push(format!("dream({}): {err}", scope.display_label()));
                    },
                }
            }
            if llm_dream_succeeded > 0 {
                self.writes_since_dream.store(0, Ordering::Relaxed);
            }
        }

        // 4. Persist `last_daily_extract_at` into global DB `meta` (survives daemon restarts).
        let completed_at = now_rfc3339();
        let meta_val = completed_at.clone();
        self.store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::SetMeta {
                key: META_KEY_LAST_DAILY_EXTRACT_AT.to_owned(),
                value: meta_val,
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        *self.last_daily_extract_at.lock() = Some(completed_at.clone());
        report.last_daily_extract_at = completed_at;

        tracing::info!(
            trigger,
            sessions_scanned = report.sessions_scanned,
            sessions_extracted = report.sessions_extracted,
            ops_applied = report.ops_applied,
            dream_scopes = report.dream_scopes_run,
            errors = report.errors.len(),
            "daily memory consolidation completed"
        );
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

        let persisted_last_daily = open_read_only(store.global().db_path())
            .ok()
            .and_then(|conn| get_meta_value(&conn, META_KEY_LAST_DAILY_EXTRACT_AT).ok())
            .flatten();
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
            pending_daily_sessions: Mutex::new(HashMap::new()),
            last_daily_extract_at: Mutex::new(persisted_last_daily),
            daily_consolidation_lock: tokio::sync::Mutex::new(()),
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

        // 2. Automatic extraction & consolidation scheduling (`daily` default vs legacy `idle` vs `manual`).
        let cfg = state.config_snapshot();
        if cfg.auto_extract {
            match cfg.extract_mode {
                ExtractMode::Daily => {
                    let last_ts = state
                        .last_daily_extract_at()
                        .and_then(|raw| raw.parse::<jiff::Timestamp>().ok());
                    let now_ts = jiff::Timestamp::now();
                    let local_hour =
                        u8::try_from(jiff::tz::TimeZone::system().to_datetime(now_ts).hour())
                            .unwrap_or(0);
                    let idle_elapsed = state.last_activity_at.lock().elapsed();
                    let has_backlog = state.pending_daily_session_count() > 0
                        || state.writes_since_dream.load(Ordering::Relaxed) >= cfg.dream_min_writes;
                    if should_trigger_daily_consolidation(DailyScheduleInput {
                        now: now_ts,
                        local_hour,
                        last_daily_extract_at: last_ts,
                        interval_hours: cfg.extract_interval_hours,
                        preferred_hour_local: cfg.extract_preferred_hour_local,
                        idle_elapsed,
                        min_idle_secs: cfg.idle_extract_secs,
                        has_backlog,
                    }) && !cancel.is_cancelled()
                        && let Err(error) = state
                            .run_daily_consolidation("daily_consolidation", true)
                            .await
                    {
                        tracing::warn!(%error, "daily memory consolidation failed");
                    }
                },
                ExtractMode::Idle => {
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
                        let warm =
                            state.is_prefix_cache_warm(&session_id, cfg.prefix_cache_ttl_secs);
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
                },
                ExtractMode::Manual => {},
            }
        }

        // 3. Vector backfill + old-model vector cleanup (§5.2).
        if let Some(backend) = state.active_embedding() {
            run_vector_backfill_pass(&state, &backend).await;
        }

        // 4. Legacy idle dream consolidation (only in `idle` mode; `daily` runs dream after its batch).
        let writes = state.writes_since_dream.load(Ordering::Relaxed);
        let idle_elapsed = state.last_activity_at.lock().elapsed();
        if cfg.auto_extract
            && cfg.extract_mode == ExtractMode::Idle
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

/// Groups daily consolidation candidates by `project_key` (no-project first, then each project
/// contiguously) and orders chronologically `(updated_at, session_id)` within each group.
fn sort_daily_candidates(ordered: &mut [(String, Option<String>, String)]) {
    ordered.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
}

fn should_run_llm_dream_in_daily(
    trigger: &str,
    writes_since_dream: usize,
    dream_min_writes: usize,
) -> bool {
    matches!(trigger, "manual" | "manual_extract") || writes_since_dream >= dream_min_writes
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> jiff::Timestamp {
        s.parse().expect("valid RFC3339 timestamp")
    }

    #[test]
    fn daily_schedule_respects_idle_interval_preferred_hour_and_restart_catchup() {
        let now = ts("2026-12-13T10:00:00Z");

        // 1. Not idle enough -> never trigger.
        assert!(!should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: None,
            interval_hours: 24,
            preferred_hour_local: None,
            idle_elapsed: Duration::from_secs(60),
            min_idle_secs: 180,
            has_backlog: true,
        }));

        // 2. First run (no persisted timestamp): requires backlog.
        assert!(!should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: None,
            interval_hours: 24,
            preferred_hour_local: None,
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: false,
        }));
        assert!(should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: None,
            interval_hours: 24,
            preferred_hour_local: None,
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: true,
        }));

        // 3. Interval mode (no preferred hour): 23h elapsed -> wait; 24h elapsed -> trigger.
        assert!(!should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: Some(ts("2026-12-12T11:00:00Z")),
            interval_hours: 24,
            preferred_hour_local: None,
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: true,
        }));
        assert!(should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: Some(ts("2026-12-12T10:00:00Z")),
            interval_hours: 24,
            preferred_hour_local: None,
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: false,
        }));

        // 4. Preferred local hour (e.g. 03:00): waits if elapsed = 24h at wrong hour,
        //    fires at matching hour once >= 23h elapsed, and catches up after > 25h overdue (restart).
        assert!(!should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: Some(ts("2026-12-12T10:00:00Z")),
            interval_hours: 24,
            preferred_hour_local: Some(3),
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: true,
        }));
        assert!(should_trigger_daily_consolidation(DailyScheduleInput {
            now: ts("2026-12-13T03:05:00Z"),
            local_hour: 3,
            last_daily_extract_at: Some(ts("2026-12-12T03:30:00Z")),
            interval_hours: 24,
            preferred_hour_local: Some(3),
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: false,
        }));
        // Overdue catch-up after machine slept through 03:00 and restarted at 10:00 (> 25h elapsed).
        assert!(should_trigger_daily_consolidation(DailyScheduleInput {
            now,
            local_hour: 10,
            last_daily_extract_at: Some(ts("2026-12-12T03:00:00Z")),
            interval_hours: 24,
            preferred_hour_local: Some(3),
            idle_elapsed: Duration::from_secs(300),
            min_idle_secs: 180,
            has_backlog: false,
        }));
    }

    #[derive(Default)]
    struct MockDailyHostState {
        list_items: Vec<astrcode_extension_sdk::wire::session_inspect::SessionInspectListItem>,
        events: HashMap<String, Vec<astrcode_extension_sdk::wire::session::HostSessionEvent>>,
        extracted_session_order: Vec<String>,
        llm_requests: Vec<serde_json::Value>,
        llm_responses: Vec<String>,
    }

    struct MockDailyHostInvoker {
        state: Arc<Mutex<MockDailyHostState>>,
    }

    #[async_trait::async_trait]
    impl astrcode_extension_sdk::host::internal::HostInvoker for MockDailyHostInvoker {
        async fn invoke(
            &self,
            operation: astrcode_extension_sdk::host::HostOperation,
            input: serde_json::Value,
        ) -> Result<serde_json::Value, astrcode_extension_sdk::host::HostError> {
            use astrcode_extension_sdk::{
                WireErrorCode,
                host::{HostError, HostOperation},
                wire::{
                    session::{HostSessionEventsPageOutput, HostSessionEventsPageRequest},
                    session_inspect::SessionInspectListOutput,
                },
            };
            match operation {
                HostOperation::SessionInspectList => {
                    let st = self.state.lock();
                    Ok(serde_json::to_value(SessionInspectListOutput {
                        sessions: st.list_items.clone(),
                    })
                    .unwrap())
                },
                HostOperation::SessionInspectEventsPage => {
                    let req: HostSessionEventsPageRequest = serde_json::from_value(input).unwrap();
                    let after = req
                        .cursor
                        .as_deref()
                        .and_then(|c| c.parse::<u64>().ok())
                        .unwrap_or(0);
                    let mut st = self.state.lock();
                    if after == 0 {
                        st.extracted_session_order.push(req.session_id.clone());
                    }
                    let all = st.events.get(&req.session_id).cloned().unwrap_or_default();
                    let events: Vec<_> = all
                        .into_iter()
                        .filter(|e| e.seq > after)
                        .take(req.limit)
                        .collect();
                    let next_cursor = events
                        .last()
                        .map(|e| e.seq.to_string())
                        .unwrap_or_else(|| after.to_string());
                    Ok(serde_json::to_value(HostSessionEventsPageOutput {
                        events,
                        next_cursor,
                        has_more: false,
                    })
                    .unwrap())
                },
                HostOperation::LlmListModels => Ok(serde_json::json!({
                    "models": [{
                        "profile_name": "default",
                        "model_id": "test-model",
                        "provider_kind": "openai"
                    }]
                })),
                other => Err(HostError::new(
                    WireErrorCode::InternalError,
                    format!("unexpected op {}", other.wire_name()),
                )),
            }
        }

        async fn invoke_stream(
            &self,
            operation: astrcode_extension_sdk::host::HostOperation,
            input: serde_json::Value,
        ) -> Result<
            astrcode_extension_sdk::model_stream::ModelStream,
            astrcode_extension_sdk::host::HostError,
        > {
            use astrcode_extension_sdk::{
                WireErrorCode,
                host::{HostError, HostOperation},
                model_stream::ModelStream,
                wire::{
                    host::llm::{HostLlmChatOutput, HostLlmUsage},
                    protocol::ModelStreamEvent,
                },
            };
            if operation != HostOperation::LlmChat {
                return Err(HostError::new(
                    WireErrorCode::InternalError,
                    format!("unexpected stream op {}", operation.wire_name()),
                ));
            }
            let mut st = self.state.lock();
            st.llm_requests.push(input);
            let text = if st.llm_responses.is_empty() {
                r#"{"ops":[]}"#.to_owned()
            } else {
                st.llm_responses.remove(0)
            };
            let output = HostLlmChatOutput {
                content: text.clone(),
                model: "test-model".into(),
                usage: Some(HostLlmUsage {
                    input_tokens: 100,
                    output_tokens: 30,
                    cached_input_tokens: Some(60),
                    cache_creation_input_tokens: None,
                }),
                has_tool_calls: false,
            };
            let events = vec![
                ModelStreamEvent::ContentDelta { content: text },
                ModelStreamEvent::Completed {
                    output: serde_json::to_value(output).unwrap(),
                },
            ];
            Ok(ModelStream::from_stream(
                futures_util::stream::iter(events),
                tokio_util::sync::CancellationToken::new(),
            ))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn build_test_daily_state(
        dir: &std::path::Path,
        cfg: MemoryConfig,
        host_state: Arc<Mutex<MockDailyHostState>>,
    ) -> Arc<MemoryState> {
        use astrcode_extension_sdk::{
            extension::{ExtensionCapability, internal::extension_tasks},
            host::{
                HostOperation,
                internal::{HostScope, extension_host},
            },
        };
        let host = extension_host(
            Arc::new(MockDailyHostInvoker { state: host_state }),
            HostScope::new(
                vec![
                    ExtensionCapability::Model,
                    ExtensionCapability::SessionInspect,
                ],
                vec![
                    HostOperation::LlmChat,
                    HostOperation::LlmListModels,
                    HostOperation::SessionInspectList,
                    HostOperation::SessionInspectEventsPage,
                ],
                false,
                false,
            ),
        );
        let tasks = extension_tasks(EXTENSION_ID);
        let runtime = MemoryRuntime::new(Arc::new(RwLock::new(cfg)));
        runtime
            .start(dir.to_path_buf(), host, &tasks)
            .expect("start memory runtime")
    }

    fn make_user_event(
        seq: u64,
        session_id: &str,
        msg_id: &str,
        ts: &str,
        text: &str,
    ) -> astrcode_extension_sdk::wire::session::HostSessionEvent {
        astrcode_extension_sdk::wire::session::HostSessionEvent {
            seq,
            id: format!("ev-{session_id}-{seq}"),
            session_id: session_id.to_owned(),
            turn_id: Some(format!("turn-{seq}")),
            timestamp: ts.to_owned(),
            payload: serde_json::json!({
                "type": "user_message",
                "message_id": msg_id,
                "text": text,
                "attachments": []
            }),
        }
    }

    fn make_list_item(
        session_id: &str,
        working_dir: &str,
        updated_at: &str,
    ) -> astrcode_extension_sdk::wire::session_inspect::SessionInspectListItem {
        astrcode_extension_sdk::wire::session_inspect::SessionInspectListItem {
            session_id: session_id.to_owned(),
            working_dir: working_dir.to_owned(),
            model_id: "test-model".to_owned(),
            first_user_message: None,
            created_at: updated_at.to_owned(),
            updated_at: updated_at.to_owned(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            parent_session_id: None,
            source_extension: None,
            latest_cursor: "1".to_owned(),
        }
    }

    #[tokio::test]
    async fn daily_consolidation_groups_sessions_by_project_and_gates_llm_dream_by_threshold() {
        use crate::{
            model::{RecordKind, RecordOrigin, RecordStatus},
            store::{
                reader::get_record,
                writer::{ApplyBatchRequest, BatchWriteOp, NewRecordInput},
            },
        };

        let tmp = tempfile::tempdir().unwrap();
        let proj_a = tmp.path().join("alpha-repo");
        let proj_b = tmp.path().join("beta-repo");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        let pk_a = project_key_opt(&proj_a).unwrap();
        let pk_b = project_key_opt(&proj_b).unwrap();
        assert!(pk_a < pk_b, "expected alpha < beta: {pk_a} vs {pk_b}");

        // 1. Verify grouping helper orders no-project first, then contiguous project groups sorted
        //    chronologically by `(updated_at, session_id)` inside each group.
        let mut raw_order = vec![
            (
                "s-a2".to_owned(),
                Some(pk_a.clone()),
                "2026-12-10T12:00:00Z".to_owned(),
            ),
            (
                "s-b1".to_owned(),
                Some(pk_b.clone()),
                "2026-12-10T09:00:00Z".to_owned(),
            ),
            ("s-none".to_owned(), None, "2026-12-10T15:00:00Z".to_owned()),
            (
                "s-a1".to_owned(),
                Some(pk_a.clone()),
                "2026-12-10T08:00:00Z".to_owned(),
            ),
        ];
        sort_daily_candidates(&mut raw_order);
        let ids: Vec<&str> = raw_order.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(ids, vec!["s-none", "s-a1", "s-a2", "s-b1"]);

        // 2. End-to-end daily consolidation test with `dream_min_writes = 2`:
        //    - Interleaved project sessions are extracted grouped by project (`s-none`, `s-a1`, `s-a2`, `s-b1`).
        //    - Run 1 writes 1 record (< 2): deterministic valid_until expiry runs, ZERO LLM dream calls,
        //      and `writes_since_dream` stays 1.
        //    - Run 2 writes 1 more record (total 2 >= 2): LLM dream fires and resets `writes_since_dream` to 0.
        let mut cfg = MemoryConfig::default();
        cfg.embedding.mode = crate::config::EmbeddingMode::None;
        cfg.dream_min_writes = 2;

        let host_state = Arc::new(Mutex::new(MockDailyHostState {
            list_items: vec![
                make_list_item("s-a2", proj_a.to_str().unwrap(), "2026-12-10T12:00:00Z"),
                make_list_item("s-b1", proj_b.to_str().unwrap(), "2026-12-10T09:00:00Z"),
                make_list_item("s-none", "", "2026-12-10T15:00:00Z"),
                make_list_item("s-a1", proj_a.to_str().unwrap(), "2026-12-10T08:00:00Z"),
            ],
            events: HashMap::from([
                (
                    "s-none".to_owned(),
                    vec![make_user_event(
                        1,
                        "s-none",
                        "u-none",
                        "2026-12-10T15:00:00Z",
                        "记住我喜欢用中文简洁回复",
                    )],
                ),
                (
                    "s-a1".to_owned(),
                    vec![make_user_event(
                        1,
                        "s-a1",
                        "u-a1",
                        "2026-12-10T08:00:00Z",
                        "普通排错日志",
                    )],
                ),
                (
                    "s-a2".to_owned(),
                    vec![make_user_event(
                        1,
                        "s-a2",
                        "u-a2",
                        "2026-12-10T12:00:00Z",
                        "再跑一遍单测",
                    )],
                ),
                (
                    "s-b1".to_owned(),
                    vec![make_user_event(
                        1,
                        "s-b1",
                        "u-b1",
                        "2026-12-10T09:00:00Z",
                        "看看构建状态",
                    )],
                ),
            ]),
            extracted_session_order: Vec::new(),
            llm_requests: Vec::new(),
            llm_responses: vec![
                // `s-none` emits 1 owner record (writes_since_dream -> 1 < 2).
                r#"{"ops":[{"op":"ADD","scope":"owner","kind":"preference","topic":"lang","content":"偏好中文简洁回复","validFrom":"2026-12-10T15:00:00Z","evidenceMessageIds":["u-none"]}]}"#.to_owned(),
                // `s-a1`, `s-a2`, `s-b1` emit no ops.
                r#"{"ops":[]}"#.to_owned(),
                r#"{"ops":[]}"#.to_owned(),
                r#"{"ops":[]}"#.to_owned(),
            ],
        }));

        let state = build_test_daily_state(tmp.path(), cfg, Arc::clone(&host_state));

        // Seed an already-expired `valid_until` record in `owner` to prove deterministic cleanup
        // still executes even when LLM dream is gated off.
        let expired_outcome = state
            .store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![BatchWriteOp::Add(NewRecordInput {
                        id: None,
                        kind: RecordKind::Fact,
                        topic: Some("temp_pass".into()),
                        content: "临时测试窗口已过期".into(),
                        origin: RecordOrigin::Inferred,
                        status: RecordStatus::Active,
                        sensitive: false,
                        occurred_at: None,
                        valid_from: "2020-01-01T00:00:00Z".into(),
                        valid_until: Some("2020-01-02T00:00:00Z".into()),
                        evidence: Vec::new(),
                        code_refs: Vec::new(),
                        audit_reason: None,
                    })],
                    actor: "test".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 400,
                },
                reply,
            })
            .await
            .unwrap();
        let expired_id = expired_outcome.added_ids[0].clone();

        // Run 1: auto daily consolidation with 1 write (< dream_min_writes=2).
        let report1 = state
            .run_daily_consolidation("daily_consolidation", true)
            .await
            .unwrap();
        assert_eq!(report1.ops_applied, 1);
        assert_eq!(report1.dream_scopes_run, 1);
        assert_eq!(
            state.writes_since_dream.load(Ordering::Relaxed),
            1,
            "writes_since_dream must be preserved when LLM dream is skipped below threshold"
        );
        {
            let st = host_state.lock();
            assert_eq!(
                st.extracted_session_order,
                vec!["s-none", "s-a1", "s-a2", "s-b1"],
                "daily consolidation must group sessions by project_key chronologically"
            );
            assert_eq!(
                st.llm_requests.len(),
                4,
                "only 4 extraction LLM calls expected (ZERO LLM dream calls below threshold)"
            );
        }
        // Deterministic expiry MUST still have archived the expired `valid_until` record!
        let exp_id_c = expired_id.clone();
        let expired_rec = state
            .store
            .read_global(move |conn| get_record(conn, &exp_id_c))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(expired_rec.status, RecordStatus::Archived);

        // Run 2: add one more session producing 1 write (writes_since_dream -> 2 >= dream_min_writes=2).
        {
            let mut st = host_state.lock();
            st.list_items
                .push(make_list_item("s-none-2", "", "2026-12-10T16:00:00Z"));
            st.events.insert(
                "s-none-2".to_owned(),
                vec![make_user_event(
                    1,
                    "s-none-2",
                    "u-none-2",
                    "2026-12-10T16:00:00Z",
                    "默认使用 pnpm 管理前端依赖",
                )],
            );
            st.llm_responses.push(
                serde_json::json!({
                    "ops": [{
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "preference",
                        "topic": "pkg",
                        "content": "默认使用 pnpm 管理前端依赖",
                        "validFrom": "2026-12-10T16:00:00Z",
                        "evidenceMessageIds": ["u-none-2"]
                    }]
                })
                .to_string(),
            );
            // Response for LLM dream synthesis on `owner`.
            st.llm_responses.push(
                serde_json::json!({
                    "archiveIds": [],
                    "supersedes": [],
                    "profileMarkdown": "### 偏好\n- 偏好中文简洁回复\n- 默认使用 pnpm 管理前端依赖",
                    "agentsMdSuggestions": []
                })
                .to_string(),
            );
        }

        let report2 = state
            .run_daily_consolidation("daily_consolidation", true)
            .await
            .unwrap();
        assert_eq!(report2.ops_applied, 1);
        assert_eq!(report2.dream_scopes_run, 1);
        assert_eq!(
            state.writes_since_dream.load(Ordering::Relaxed),
            0,
            "writes_since_dream must reset to 0 after LLM dream succeeds"
        );
        {
            let st = host_state.lock();
            // 4 calls from Run 1 + 1 extraction call + 1 LLM dream call = 6 total.
            assert_eq!(st.llm_requests.len(), 6);
            let last_sys = st.llm_requests[5]["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap();
            assert!(
                last_sys.contains("performing idle memory consolidation (dream)"),
                "expected 6th LLM call to be LLM dream consolidation: {last_sys}"
            );
        }

        state.store.shutdown().await;
    }
}
