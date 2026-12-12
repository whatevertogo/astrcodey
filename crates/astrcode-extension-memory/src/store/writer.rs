//! Single-writer task per SQLite database file with bounded queue, OCC, audit logging,
//! synchronous deterministic profile rebuild on forget, and graceful WAL shutdown (§5.3).

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tokio::sync::{mpsc, oneshot};

use crate::{
    model::{
        AuditOp, CodeRef, Episode, EvidenceRef, ExtractionRun, MemoryRecord, PendingPromotion,
        ProfileDoc, RecordKind, RecordOrigin, RecordStatus, Scope, SessionBinding, SessionDigest,
        new_record_id, now_rfc3339,
    },
    policy::DETERMINISTIC_RENDERER_VERSION,
    retrieval::{
        tokenizer::{TOKENIZER_VERSION, tokenize_for_index},
        vector_cache::{CachedVector, VectorCache},
    },
    store::{
        reader::{StoreError, StoreResult, get_record, list_records},
        schema::initialize_and_migrate,
    },
};

const WRITER_QUEUE_CAPACITY: usize = 256;
const EPISODE_IDLE_COALESCE_SECS: i64 = 600;

#[derive(Debug, Clone)]
pub(crate) struct NewRecordInput {
    pub id: Option<String>,
    pub kind: RecordKind,
    pub topic: Option<String>,
    pub content: String,
    pub origin: RecordOrigin,
    pub status: RecordStatus,
    pub sensitive: bool,
    pub occurred_at: Option<String>,
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub evidence: Vec<EvidenceRef>,
    pub code_refs: Vec<CodeRef>,
    /// Optional per-op audit reason override (e.g. `conflicts_with_protected:<old_id>`).
    pub audit_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct NewEpisodeInput {
    pub scope: Scope,
    pub session_id: String,
    pub trigger: String,
    pub seq_from: u64,
    pub seq_to: u64,
    pub started_at: String,
    pub ended_at: String,
    pub title: String,
    pub summary: String,
    pub record_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum BatchWriteOp {
    Add(NewRecordInput),
    Update {
        id: String,
        kind: RecordKind,
        topic: Option<String>,
        content: String,
        sensitive: bool,
        occurred_at: Option<String>,
        valid_until: Option<String>,
        evidence: Vec<EvidenceRef>,
        code_refs: Vec<CodeRef>,
    },
    Supersede {
        old_ids: Vec<String>,
        replacement: NewRecordInput,
    },
    Archive {
        id: String,
        reason: Option<String>,
        evidence: Vec<EvidenceRef>,
    },
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BatchWriteOutcome {
    pub added_ids: Vec<String>,
    pub updated_ids: Vec<String>,
    pub superseded_pairs: Vec<(String, String)>,
    pub archived_ids: Vec<String>,
    pub new_write_seq: i64,
}

#[derive(Debug)]
pub(crate) struct ApplyBatchRequest {
    pub scope: Scope,
    pub expected_write_seq: Option<i64>,
    pub expected_revisions: Vec<(String, i64)>,
    pub ops: Vec<BatchWriteOp>,
    pub actor: String,
    pub extractor_version: Option<String>,
    pub reason: Option<String>,
    pub cursor_advance: Option<(String, u64)>,
    pub profile_budget: usize,
}

pub(crate) enum WriteCommand {
    ApplyBatch {
        req: ApplyBatchRequest,
        reply: oneshot::Sender<StoreResult<BatchWriteOutcome>>,
    },
    Archive {
        scope: Scope,
        ids: Vec<String>,
        match_pattern: Option<String>,
        actor: String,
        reason: Option<String>,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<Vec<MemoryRecord>>>,
    },
    Restore {
        id: String,
        actor: String,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<MemoryRecord>>,
    },
    ConfirmPending {
        id: String,
        actor: String,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<MemoryRecord>>,
    },
    RejectPending {
        id: String,
        actor: String,
        reply: oneshot::Sender<StoreResult<MemoryRecord>>,
    },
    MarkStale {
        ids: Vec<String>,
        actor: String,
        reason: String,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    Forget {
        id: String,
        actor: String,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<Option<Scope>>>,
    },
    UpdateManualProfile {
        scope: Scope,
        manual: String,
        actor: String,
        reply: oneshot::Sender<StoreResult<ProfileDoc>>,
    },
    SaveGeneratedProfile {
        scope: Scope,
        generated: String,
        renderer: String,
        actor: String,
        reply: oneshot::Sender<StoreResult<ProfileDoc>>,
    },
    UpsertVectors {
        model_id: String,
        entries: Vec<(String, usize, f32, Vec<u8>)>,
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    DeleteStaleModelVectors {
        keep_model_id: String,
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    RebuildFts {
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    /// Records recall usage (`use_count += 1, last_used_at = now`).
    BumpUsage {
        record_ids: Vec<String>,
    },
    AdvanceCursor {
        session_id: String,
        last_event_seq: u64,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    UpsertSessionDigest {
        digest: SessionDigest,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    AppendEpisode {
        episode: NewEpisodeInput,
        reply: oneshot::Sender<StoreResult<Episode>>,
    },
    UpsertPromotion {
        promotion: PendingPromotion,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    SetPromotionStatus {
        id: String,
        status: String,
        reply: oneshot::Sender<StoreResult<bool>>,
    },
    DeletePromotionsForRecord {
        record_id: String,
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    ImportData {
        records: Vec<MemoryRecord>,
        profiles: Vec<ProfileDoc>,
        episodes: Vec<Episode>,
        actor: String,
        profile_budget: usize,
        reply: oneshot::Sender<StoreResult<usize>>,
    },
    // Global-DB-only commands:
    SetMeta {
        key: String,
        value: String,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    UpsertSessionBinding {
        binding: SessionBinding,
        reply: Option<oneshot::Sender<StoreResult<()>>>,
    },
    DeleteSessionMetadata {
        session_id: String,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    AddSuppressedRange {
        session_id: String,
        seq_from: u64,
        seq_to: u64,
        reason: String,
        reply: oneshot::Sender<StoreResult<()>>,
    },
    RecordExtractionRun {
        run: ExtractionRun,
        retention_days: u32,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Handle to one database's dedicated single-writer thread.
pub(crate) struct DbWriter {
    tx: mpsc::Sender<WriteCommand>,
    fts_rebuilding: Arc<AtomicBool>,
    vector_cache: Arc<VectorCache>,
    join: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl DbWriter {
    pub(crate) fn spawn(
        db_path: PathBuf,
        is_global: bool,
        vector_cache: Arc<VectorCache>,
    ) -> StoreResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(&db_path)?;
        let needs_fts_rebuild = initialize_and_migrate(&mut conn, is_global)?;
        let fts_rebuilding = Arc::new(AtomicBool::new(needs_fts_rebuild));

        let (tx, mut rx) = mpsc::channel::<WriteCommand>(WRITER_QUEUE_CAPACITY);
        let cache_for_thread = Arc::clone(&vector_cache);
        let fts_flag = Arc::clone(&fts_rebuilding);
        let label = if is_global {
            "memory-writer-global".to_owned()
        } else {
            format!(
                "memory-writer-{}",
                db_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("project")
            )
        };

        let join = std::thread::Builder::new()
            .name(label.clone())
            .spawn(move || {
                tracing::debug!(writer = %label, "memory single-writer started");
                while let Some(cmd) = rx.blocking_recv() {
                    let started = Instant::now();
                    if matches!(cmd, WriteCommand::Shutdown { .. }) {
                        let WriteCommand::Shutdown { reply } = cmd else {
                            unreachable!();
                        };
                        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                        drop(conn);
                        let _ = reply.send(());
                        tracing::debug!(writer = %label, "memory single-writer drained and closed");
                        return;
                    }
                    execute_command(&mut conn, cmd, &cache_for_thread, &fts_flag);
                    let elapsed_ms = started.elapsed().as_millis();
                    if elapsed_ms > 50 {
                        tracing::debug!(writer = %label, elapsed_ms, "slow memory write command");
                    }
                }
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                tracing::debug!(writer = %label, "memory single-writer channel closed");
            })?;

        Ok(Self {
            tx,
            fts_rebuilding,
            vector_cache,
            join: parking_lot::Mutex::new(Some(join)),
        })
    }

    pub(crate) fn is_fts_rebuilding(&self) -> bool {
        self.fts_rebuilding.load(Ordering::Acquire)
    }

    pub(crate) fn vector_cache(&self) -> &Arc<VectorCache> {
        &self.vector_cache
    }

    pub(crate) async fn send_and_wait<T>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<StoreResult<T>>) -> WriteCommand,
    ) -> StoreResult<T> {
        let queued_at = Instant::now();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(make_cmd(reply_tx))
            .await
            .map_err(|_| StoreError::WriterClosed)?;
        let res = reply_rx.await.map_err(|_| StoreError::WriterClosed)?;
        let wait_ms = queued_at.elapsed().as_millis();
        if wait_ms > 100 {
            tracing::debug!(wait_ms, "memory writer queue round-trip");
        }
        res
    }

    pub(crate) fn try_send_fire_and_forget(&self, cmd: WriteCommand) {
        if let Err(error) = self.tx.try_send(cmd) {
            tracing::warn!(%error, "dropped best-effort memory writer command (queue full or closed)");
        }
    }

    /// Drains pending commands and guarantees the SQLite file handle is closed before returning
    /// (essential on Windows before deleting a project directory).
    pub(crate) async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(WriteCommand::Shutdown { reply: tx })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
        let handle = self.join.lock().take();
        if let Some(handle) = handle {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

fn execute_command(
    conn: &mut Connection,
    cmd: WriteCommand,
    vector_cache: &VectorCache,
    fts_rebuilding: &AtomicBool,
) {
    match cmd {
        WriteCommand::ApplyBatch { req, reply } => {
            let _ = reply.send(handle_apply_batch(conn, req, vector_cache));
        },
        WriteCommand::Archive {
            scope,
            ids,
            match_pattern,
            actor,
            reason,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_archive(
                conn,
                &scope,
                &ids,
                match_pattern.as_deref(),
                &actor,
                reason.as_deref(),
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::Restore {
            id,
            actor,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_restore(
                conn,
                &id,
                &actor,
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::ConfirmPending {
            id,
            actor,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_confirm_pending(
                conn,
                &id,
                &actor,
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::RejectPending { id, actor, reply } => {
            let _ = reply.send(handle_reject_pending(conn, &id, &actor));
        },
        WriteCommand::MarkStale {
            ids,
            actor,
            reason,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_mark_stale(
                conn,
                &ids,
                &actor,
                &reason,
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::Forget {
            id,
            actor,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_forget(
                conn,
                &id,
                &actor,
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::UpdateManualProfile {
            scope,
            manual,
            actor,
            reply,
        } => {
            let _ = reply.send(handle_update_manual_profile(conn, &scope, &manual, &actor));
        },
        WriteCommand::SaveGeneratedProfile {
            scope,
            generated,
            renderer,
            actor,
            reply,
        } => {
            let _ = reply.send(handle_save_generated_profile(
                conn, &scope, &generated, &renderer, &actor,
            ));
        },
        WriteCommand::UpsertVectors {
            model_id,
            entries,
            reply,
        } => {
            let _ = reply.send(handle_upsert_vectors(
                conn,
                &model_id,
                &entries,
                vector_cache,
            ));
        },
        WriteCommand::DeleteStaleModelVectors {
            keep_model_id,
            reply,
        } => {
            let res = conn
                .execute(
                    "DELETE FROM record_vectors WHERE model_id != ?1",
                    params![keep_model_id],
                )
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::RebuildFts { reply } => {
            let res = handle_rebuild_fts(conn);
            if res.is_ok() {
                fts_rebuilding.store(false, Ordering::Release);
            }
            let _ = reply.send(res);
        },
        WriteCommand::BumpUsage { record_ids } => {
            if let Err(error) = handle_bump_usage(conn, &record_ids) {
                tracing::warn!(%error, "failed to update record_usage batch");
            }
        },
        WriteCommand::AdvanceCursor {
            session_id,
            last_event_seq,
            reply,
        } => {
            let now = now_rfc3339();
            let res = conn
                .execute(
                    "INSERT INTO extraction_cursors(session_id, last_event_seq, updated_at)
                     VALUES(?1, ?2, ?3)
                     ON CONFLICT(session_id) DO UPDATE SET
                       last_event_seq = MAX(extraction_cursors.last_event_seq, excluded.last_event_seq),
                       updated_at = excluded.updated_at",
                    params![session_id, i64::try_from(last_event_seq).unwrap_or(i64::MAX), now],
                )
                .map(|_| ())
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::UpsertSessionDigest { digest, reply } => {
            let res = conn
                .execute(
                    "INSERT INTO session_digests(session_id, scope_kind, scope_id, title, summary, ended_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(session_id) DO UPDATE SET
                       title = excluded.title,
                       summary = excluded.summary,
                       ended_at = excluded.ended_at",
                    params![
                        digest.session_id,
                        digest.scope.kind.as_str(),
                        digest.scope.id,
                        digest.title,
                        digest.summary,
                        digest.ended_at,
                    ],
                )
                .map(|_| ())
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::AppendEpisode { episode, reply } => {
            let _ = reply.send(handle_append_episode(conn, episode));
        },
        WriteCommand::UpsertPromotion { promotion, reply } => {
            let res = serde_json::to_string(&promotion.source_record_ids)
                .map_err(StoreError::from)
                .and_then(|src_json| {
                    conn.execute(
                        "INSERT OR IGNORE INTO pending_promotions(
                           id, target, scope_kind, scope_id, topic, suggested_text,
                           source_record_ids_json, status, created_at
                         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            promotion.id,
                            promotion.target.as_str(),
                            promotion.source_scope.kind.as_str(),
                            promotion.source_scope.id,
                            promotion.topic,
                            promotion.suggested_text,
                            src_json,
                            promotion.status,
                            promotion.created_at,
                        ],
                    )
                    .map(|_| ())
                    .map_err(StoreError::from)
                });
            let _ = reply.send(res);
        },
        WriteCommand::SetPromotionStatus { id, status, reply } => {
            let res = conn
                .execute(
                    "UPDATE pending_promotions SET status = ?1 WHERE id = ?2",
                    params![status, id],
                )
                .map(|n| n > 0)
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::DeletePromotionsForRecord { record_id, reply } => {
            let res = handle_delete_promotions_for_record(conn, &record_id);
            let _ = reply.send(res);
        },
        WriteCommand::ImportData {
            records,
            profiles,
            episodes,
            actor,
            profile_budget,
            reply,
        } => {
            let _ = reply.send(handle_import_data(
                conn,
                &records,
                &profiles,
                &episodes,
                &actor,
                profile_budget,
                vector_cache,
            ));
        },
        WriteCommand::SetMeta { key, value, reply } => {
            let res = conn
                .execute(
                    "INSERT INTO meta(key, value) VALUES(?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )
                .map(|_| ())
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::UpsertSessionBinding { binding, reply } => {
            let res = conn
                .execute(
                    "INSERT INTO session_bindings(
                       session_id, root_session_id, owner_kind, surface, counterpart, project_key,
                       updated_at
                     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(session_id) DO UPDATE SET
                       root_session_id = excluded.root_session_id,
                       owner_kind = excluded.owner_kind,
                       surface = COALESCE(excluded.surface, session_bindings.surface),
                       counterpart = COALESCE(excluded.counterpart, session_bindings.counterpart),
                       project_key = COALESCE(excluded.project_key, session_bindings.project_key),
                       updated_at = excluded.updated_at",
                    params![
                        binding.session_id,
                        binding.root_session_id,
                        binding.owner_kind.to_stored(),
                        binding.surface.map(|s| s.as_str()),
                        binding.counterpart,
                        binding.project_key,
                        binding.updated_at,
                    ],
                )
                .map(|_| ())
                .map_err(StoreError::from);
            if let Some(reply) = reply {
                let _ = reply.send(res);
            } else if let Err(error) = res {
                tracing::warn!(%error, "async session_binding persistence failed");
            }
        },
        WriteCommand::DeleteSessionMetadata { session_id, reply } => {
            let res = (|| -> StoreResult<()> {
                let tx = conn.transaction()?;
                tx.execute(
                    "DELETE FROM session_bindings WHERE session_id = ?1",
                    params![session_id],
                )?;
                tx.execute(
                    "DELETE FROM suppressed_ranges WHERE session_id = ?1",
                    params![session_id],
                )?;
                tx.commit()?;
                Ok(())
            })();
            let _ = reply.send(res);
        },
        WriteCommand::AddSuppressedRange {
            session_id,
            seq_from,
            seq_to,
            reason,
            reply,
        } => {
            let res = conn
                .execute(
                    "INSERT INTO suppressed_ranges(session_id, seq_from, seq_to, reason)
                     VALUES(?1, ?2, ?3, ?4)",
                    params![
                        session_id,
                        i64::try_from(seq_from).unwrap_or(0),
                        i64::try_from(seq_to).unwrap_or(0),
                        reason,
                    ],
                )
                .map(|_| ())
                .map_err(StoreError::from);
            let _ = reply.send(res);
        },
        WriteCommand::RecordExtractionRun {
            run,
            retention_days,
        } => {
            let _ = conn.execute(
                "INSERT INTO extraction_runs(
                   at, trigger, session_id, input_tokens, cached_tokens, output_tokens,
                   ops_applied, ops_dropped, extractor_version, error
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    run.at,
                    run.trigger,
                    run.session_id,
                    run.input_tokens,
                    run.cached_tokens,
                    run.output_tokens,
                    run.ops_applied,
                    run.ops_dropped,
                    run.extractor_version,
                    run.error,
                ],
            );
            if let Ok(cutoff) = jiff::Timestamp::now()
                .checked_sub(jiff::Span::new().hours(i64::from(retention_days) * 24))
            {
                let cutoff_s = astrcode_extension_sdk::time::format_rfc3339(cutoff);
                let _ = conn.execute(
                    "DELETE FROM extraction_runs WHERE at < ?1",
                    params![cutoff_s],
                );
            }
        },
        WriteCommand::Shutdown { .. } => unreachable!("handled in loop"),
    }
}

fn handle_apply_batch(
    conn: &mut Connection,
    req: ApplyBatchRequest,
    vector_cache: &VectorCache,
) -> StoreResult<BatchWriteOutcome> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;

    // 1. Optimistic concurrency control (§5.3): scope write_seq + every referenced record revision.
    let current_seq: i64 = tx
        .query_row(
            "SELECT write_seq FROM scope_state WHERE scope_kind = ?1 AND scope_id = ?2",
            params![req.scope.kind.as_str(), &req.scope.id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    if let Some(expected_seq) = req.expected_write_seq
        && current_seq != expected_seq
    {
        return Err(StoreError::Conflict(format!(
            "scope {} write_seq changed (expected {expected_seq}, actual {current_seq})",
            req.scope.display_label()
        )));
    }
    for (rec_id, expected_rev) in &req.expected_revisions {
        let actual_rev: Option<i64> = tx
            .query_row(
                "SELECT revision FROM records WHERE id = ?1",
                params![rec_id],
                |row| row.get(0),
            )
            .optional()?;
        if actual_rev != Some(*expected_rev) {
            return Err(StoreError::Conflict(format!(
                "record {rec_id} revision changed (expected {expected_rev}, actual {actual_rev:?})"
            )));
        }
    }

    let mut outcome = BatchWriteOutcome::default();
    let mut deactivated_ids = Vec::new();
    let mut removed_vector_ids = Vec::new();
    let mut mutates_active = false;

    for op in req.ops {
        match op {
            BatchWriteOp::Add(input) => {
                let reason = input.audit_reason.as_deref().or(req.reason.as_deref());
                let id = insert_record_tx(
                    &tx,
                    &req.scope,
                    &input,
                    &req.actor,
                    req.extractor_version.as_deref(),
                    reason,
                    &now,
                )?;
                if input.status == RecordStatus::Active {
                    mutates_active = true;
                }
                outcome.added_ids.push(id);
            },
            BatchWriteOp::Update {
                id,
                kind,
                topic,
                content,
                sensitive,
                occurred_at,
                valid_until,
                evidence,
                code_refs,
            } => {
                let existing = get_record(&tx, &id)?
                    .ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
                if existing.scope != req.scope {
                    return Err(StoreError::InvalidInput(format!(
                        "record {id} does not belong to scope {}",
                        req.scope.display_label()
                    )));
                }
                if kind == RecordKind::Event && occurred_at.as_deref().is_none_or(str::is_empty) {
                    return Err(StoreError::InvalidInput(
                        "event record requires occurred_at".into(),
                    ));
                }
                let before_json = serialize_record_snapshot(&existing);
                tx.execute(
                    "UPDATE records
                     SET kind = ?1, topic = ?2, content = ?3, sensitive = ?4,
                         occurred_at = ?5, valid_until = ?6, revision = revision + 1,
                         updated_at = ?7
                     WHERE id = ?8",
                    params![
                        kind.as_str(),
                        topic,
                        content,
                        i64::from(sensitive),
                        occurred_at,
                        valid_until,
                        now,
                        id,
                    ],
                )?;
                if !evidence.is_empty() {
                    insert_evidence_tx(&tx, &id, &evidence)?;
                }
                if !code_refs.is_empty() {
                    tx.execute(
                        "DELETE FROM record_code_refs WHERE record_id = ?1",
                        params![id],
                    )?;
                    insert_code_refs_tx(&tx, &id, &code_refs)?;
                }
                let text_changed = content != existing.content || topic != existing.topic;
                if existing.status == RecordStatus::Active {
                    if text_changed {
                        delete_fts_tx(&tx, &id)?;
                        insert_fts_tx(&tx, &id, &content, topic.as_deref())?;
                    }
                    mutates_active = true;
                }
                if text_changed {
                    // Content/topic changed -> invalidate stale vector so backfill re-embeds it.
                    tx.execute(
                        "DELETE FROM record_vectors WHERE record_id = ?1",
                        params![id],
                    )?;
                    removed_vector_ids.push(id.clone());
                }

                let updated = get_record(&tx, &id)?.unwrap_or(existing);
                append_audit_tx(
                    &tx,
                    &now,
                    &req.actor,
                    AuditOp::Update,
                    Some(&id),
                    Some(&before_json),
                    Some(&serialize_record_snapshot(&updated)),
                    req.extractor_version.as_deref(),
                    req.reason.as_deref(),
                )?;
                outcome.updated_ids.push(id);
            },
            BatchWriteOp::Supersede {
                old_ids,
                replacement,
            } => {
                if old_ids.is_empty() {
                    return Err(StoreError::InvalidInput(
                        "supersede requires at least one old_id".into(),
                    ));
                }
                let mut old_records = Vec::with_capacity(old_ids.len());
                let mut seen_old = HashSet::new();
                for old_id in old_ids {
                    if !seen_old.insert(old_id.clone()) {
                        continue;
                    }
                    let old = get_record(&tx, &old_id)?
                        .ok_or_else(|| StoreError::NotFound(format!("record {old_id}")))?;
                    if old.scope != req.scope {
                        return Err(StoreError::InvalidInput(format!(
                            "record {old_id} does not belong to scope {}",
                            req.scope.display_label()
                        )));
                    }
                    if old.status != RecordStatus::Active {
                        return Err(StoreError::InvalidInput(format!(
                            "record {old_id} is {}, expected active for supersede",
                            old.status.as_str()
                        )));
                    }
                    old_records.push(old);
                }

                let reason = replacement
                    .audit_reason
                    .as_deref()
                    .or(req.reason.as_deref());
                let new_id = insert_record_tx(
                    &tx,
                    &req.scope,
                    &replacement,
                    &req.actor,
                    req.extractor_version.as_deref(),
                    reason,
                    &now,
                )?;
                mutates_active = true;

                for old in old_records {
                    let old_id = old.id.clone();
                    let before_json = serialize_record_snapshot(&old);
                    // Bi-temporal close (§4.6): close old record at new.valid_from.
                    tx.execute(
                        "UPDATE records
                         SET status = 'superseded', superseded_by = ?1, valid_until = ?2,
                             revision = revision + 1, updated_at = ?3
                         WHERE id = ?4",
                        params![new_id, replacement.valid_from, now, old_id],
                    )?;
                    delete_fts_tx(&tx, &old_id)?;
                    deactivated_ids.push(old_id.clone());

                    let closed_old = get_record(&tx, &old_id)?.unwrap_or(old);
                    append_audit_tx(
                        &tx,
                        &now,
                        &req.actor,
                        AuditOp::Supersede,
                        Some(&old_id),
                        Some(&before_json),
                        Some(&serialize_record_snapshot(&closed_old)),
                        req.extractor_version.as_deref(),
                        req.reason.as_deref(),
                    )?;
                    outcome.superseded_pairs.push((old_id, new_id.clone()));
                }
            },
            BatchWriteOp::Archive {
                id,
                reason,
                evidence,
            } => {
                let existing = get_record(&tx, &id)?
                    .ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
                if existing.scope != req.scope {
                    return Err(StoreError::InvalidInput(format!(
                        "record {id} does not belong to scope {}",
                        req.scope.display_label()
                    )));
                }
                if existing.status == RecordStatus::Archived {
                    continue;
                }
                let before_json = serialize_record_snapshot(&existing);
                tx.execute(
                    "UPDATE records SET status = 'archived', revision = revision + 1, updated_at = ?1
                     WHERE id = ?2",
                    params![now, id],
                )?;
                if !evidence.is_empty() {
                    insert_evidence_tx(&tx, &id, &evidence)?;
                }
                delete_fts_tx(&tx, &id)?;
                deactivated_ids.push(id.clone());
                mutates_active = true;

                let after = get_record(&tx, &id)?.unwrap_or(existing);
                append_audit_tx(
                    &tx,
                    &now,
                    &req.actor,
                    AuditOp::Archive,
                    Some(&id),
                    Some(&before_json),
                    Some(&serialize_record_snapshot(&after)),
                    req.extractor_version.as_deref(),
                    reason.as_deref().or(req.reason.as_deref()),
                )?;
                outcome.archived_ids.push(id);
            },
        }
    }

    let next_seq = if !outcome.added_ids.is_empty()
        || !outcome.updated_ids.is_empty()
        || !outcome.superseded_pairs.is_empty()
        || !outcome.archived_ids.is_empty()
    {
        bump_scope_write_seq_tx(&tx, &req.scope)?
    } else {
        current_seq
    };
    outcome.new_write_seq = next_seq;

    if let Some((session_id, seq)) = req.cursor_advance {
        tx.execute(
            "INSERT INTO extraction_cursors(session_id, last_event_seq, updated_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET
               last_event_seq = MAX(extraction_cursors.last_event_seq, excluded.last_event_seq),
               updated_at = excluded.updated_at",
            params![session_id, i64::try_from(seq).unwrap_or(i64::MAX), now],
        )?;
    }

    if mutates_active {
        maybe_refresh_deterministic_profile_tx(
            &tx,
            &req.scope,
            req.profile_budget,
            &req.actor,
            &now,
            false,
        )?;
    }

    tx.commit()?;

    for id in removed_vector_ids {
        vector_cache.remove(&id);
    }
    for id in deactivated_ids {
        vector_cache.set_active(&id, false);
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn handle_archive(
    conn: &mut Connection,
    scope: &Scope,
    ids: &[String],
    match_pattern: Option<&str>,
    actor: &str,
    reason: Option<&str>,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<Vec<MemoryRecord>> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let mut targets = Vec::new();
    for id in ids {
        if let Some(rec) = get_record(&tx, id)?
            && rec.scope == *scope
            && rec.status != RecordStatus::Archived
        {
            targets.push(rec);
        }
    }
    if let Some(pat) = match_pattern.map(str::trim).filter(|s| !s.is_empty()) {
        let lower_pat = pat.to_lowercase();
        let active = list_records(&tx, Some(scope), Some(RecordStatus::Active), 1000)?;
        for rec in active {
            if (rec.content.to_lowercase().contains(&lower_pat)
                || rec
                    .topic
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&lower_pat)))
                && !targets.iter().any(|t| t.id == rec.id)
            {
                targets.push(rec);
            }
        }
    }

    for rec in &targets {
        let before = serialize_record_snapshot(rec);
        tx.execute(
            "UPDATE records SET status = 'archived', revision = revision + 1, updated_at = ?1
             WHERE id = ?2",
            params![now, rec.id],
        )?;
        delete_fts_tx(&tx, &rec.id)?;
        let after_rec = get_record(&tx, &rec.id)?;
        append_audit_tx(
            &tx,
            &now,
            actor,
            AuditOp::Archive,
            Some(&rec.id),
            Some(&before),
            after_rec.as_ref().map(serialize_record_snapshot).as_deref(),
            None,
            reason,
        )?;
    }
    if !targets.is_empty() {
        bump_scope_write_seq_tx(&tx, scope)?;
        maybe_refresh_deterministic_profile_tx(&tx, scope, profile_budget, actor, &now, false)?;
    }
    tx.commit()?;

    for rec in &targets {
        vector_cache.set_active(&rec.id, false);
    }
    Ok(targets)
}

fn handle_restore(
    conn: &mut Connection,
    id: &str,
    actor: &str,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<MemoryRecord> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let existing =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    let before = serialize_record_snapshot(&existing);
    tx.execute(
        "UPDATE records SET status = 'active', revision = revision + 1, updated_at = ?1
         WHERE id = ?2",
        params![now, id],
    )?;
    delete_fts_tx(&tx, id)?;
    insert_fts_tx(&tx, id, &existing.content, existing.topic.as_deref())?;
    let restored =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::Restore,
        Some(id),
        Some(&before),
        Some(&serialize_record_snapshot(&restored)),
        None,
        None,
    )?;
    bump_scope_write_seq_tx(&tx, &restored.scope)?;
    maybe_refresh_deterministic_profile_tx(
        &tx,
        &restored.scope,
        profile_budget,
        actor,
        &now,
        false,
    )?;
    tx.commit()?;
    vector_cache.set_active(id, true);
    Ok(restored)
}

fn handle_confirm_pending(
    conn: &mut Connection,
    id: &str,
    actor: &str,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<MemoryRecord> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let existing =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    if existing.status != RecordStatus::Pending {
        return Err(StoreError::InvalidInput(format!(
            "record {id} is {}, expected pending",
            existing.status.as_str()
        )));
    }
    let before = serialize_record_snapshot(&existing);
    tx.execute(
        "UPDATE records SET status = 'active', revision = revision + 1, updated_at = ?1
         WHERE id = ?2",
        params![now, id],
    )?;
    delete_fts_tx(&tx, id)?;
    insert_fts_tx(&tx, id, &existing.content, existing.topic.as_deref())?;
    let confirmed =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::Confirm,
        Some(id),
        Some(&before),
        Some(&serialize_record_snapshot(&confirmed)),
        None,
        None,
    )?;
    bump_scope_write_seq_tx(&tx, &confirmed.scope)?;
    maybe_refresh_deterministic_profile_tx(
        &tx,
        &confirmed.scope,
        profile_budget,
        actor,
        &now,
        false,
    )?;
    tx.commit()?;
    vector_cache.set_active(id, true);
    Ok(confirmed)
}

fn handle_reject_pending(
    conn: &mut Connection,
    id: &str,
    actor: &str,
) -> StoreResult<MemoryRecord> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let existing =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    if existing.status != RecordStatus::Pending {
        return Err(StoreError::InvalidInput(format!(
            "record {id} is {}, expected pending",
            existing.status.as_str()
        )));
    }
    let before = serialize_record_snapshot(&existing);
    tx.execute(
        "UPDATE records SET status = 'archived', revision = revision + 1, updated_at = ?1
         WHERE id = ?2",
        params![now, id],
    )?;
    let archived =
        get_record(&tx, id)?.ok_or_else(|| StoreError::NotFound(format!("record {id}")))?;
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::Archive,
        Some(id),
        Some(&before),
        Some(&serialize_record_snapshot(&archived)),
        None,
        Some("rejected_pending"),
    )?;
    tx.commit()?;
    Ok(archived)
}

fn handle_mark_stale(
    conn: &mut Connection,
    ids: &[String],
    actor: &str,
    reason: &str,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let mut touched_scopes = Vec::new();
    let mut count = 0usize;
    for id in ids {
        let Some(existing) = get_record(&tx, id)? else {
            continue;
        };
        if existing.status != RecordStatus::Active {
            continue;
        }
        let before = serialize_record_snapshot(&existing);
        tx.execute(
            "UPDATE records SET status = 'stale', revision = revision + 1, updated_at = ?1
             WHERE id = ?2",
            params![now, id],
        )?;
        delete_fts_tx(&tx, id)?;
        let after = get_record(&tx, id)?;
        append_audit_tx(
            &tx,
            &now,
            actor,
            AuditOp::MarkStale,
            Some(id),
            Some(&before),
            after.as_ref().map(serialize_record_snapshot).as_deref(),
            None,
            Some(reason),
        )?;
        if !touched_scopes.contains(&existing.scope) {
            touched_scopes.push(existing.scope);
        }
        count += 1;
    }
    for scope in &touched_scopes {
        bump_scope_write_seq_tx(&tx, scope)?;
        maybe_refresh_deterministic_profile_tx(&tx, scope, profile_budget, actor, &now, false)?;
    }
    tx.commit()?;
    for id in ids {
        vector_cache.set_active(id, false);
    }
    Ok(count)
}

/// Hard-delete ("彻底遗忘", §4.3 + v2.1 zero-residual episodes):
/// inside ONE transaction (`PRAGMA secure_delete = ON`):
/// 1. Collects affected `episodes` via BOTH `episode_records` AND fallback overlap on
///    `record_evidence` `(session_id, seq_from..=seq_to)`.
/// 2. Deletes `records` row (cascades `episode_records`, `record_evidence`, `record_usage`,
///    `record_vectors`, `record_code_refs`, `records_fts_map`) and FTS row.
/// 3. Deterministically rebuilds tainted `episodes` (`title` + `summary`) from remaining active
///    linked records, or physically deletes them if none remain; scrubs matching `session_digests`.
/// 4. Wipes `audit_log.before`/`after` to NULL, logs `AuditOp::Forget`, and synchronously forces
///    deterministic L1 profile rewrite.
fn handle_forget(
    conn: &mut Connection,
    id: &str,
    actor: &str,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<Option<Scope>> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let Some(existing) = get_record(&tx, id)? else {
        return Ok(None);
    };
    let scope = existing.scope.clone();

    // 1. Collect all episodes tainted by this record BEFORE cascade delete.
    let (affected_episodes, affected_sessions) =
        collect_tainted_episodes_tx(&tx, &scope, id, &existing.evidence)?;

    delete_fts_tx(&tx, id)?;
    // Cascades to record_evidence, record_usage, record_vectors, record_code_refs,
    // records_fts_map, episode_records; sets superseded_by = NULL on dependents.
    tx.execute("DELETE FROM records WHERE id = ?1", params![id])?;

    // 2. Zero-residual episode & session_digest cleanup (both `episode_records` AND range fallback).
    for ep_id in &affected_episodes {
        let mut stmt = tx.prepare(
            "SELECT r.content
             FROM episode_records er
             JOIN records r ON r.id = er.record_id
             WHERE er.episode_id = ?1 AND r.status = 'active'
             ORDER BY r.created_at ASC, r.id ASC",
        )?;
        let remaining_contents: Vec<String> = stmt
            .query_map(params![ep_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        if remaining_contents.is_empty() {
            tx.execute("DELETE FROM episodes WHERE id = ?1", params![ep_id])?;
        } else {
            let rebuilt_summary = rebuild_episode_summary_deterministic(&remaining_contents);
            tx.execute(
                "UPDATE episodes SET title = ?1, summary = ?2 WHERE id = ?3",
                params!["阶段记录已更新", rebuilt_summary, ep_id],
            )?;
        }
    }
    for sid in &affected_sessions {
        tx.execute(
            "DELETE FROM session_digests
             WHERE session_id = ?1 AND scope_kind = ?2 AND scope_id = ?3",
            params![sid, scope.kind.as_str(), &scope.id],
        )?;
        let latest_clean: Option<(String, String, String)> = tx
            .query_row(
                "SELECT title, summary, ended_at FROM episodes
                 WHERE session_id = ?1 AND scope_kind = ?2 AND scope_id = ?3
                 ORDER BY ended_at DESC, id DESC LIMIT 1",
                params![sid, scope.kind.as_str(), &scope.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((title, summary, ended_at)) = latest_clean {
            tx.execute(
                "INSERT INTO session_digests(session_id, scope_kind, scope_id, title, summary, ended_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![sid, scope.kind.as_str(), &scope.id, title, summary, ended_at],
            )?;
        }
    }

    tx.execute(
        "UPDATE audit_log SET before = NULL, after = NULL WHERE record_id = ?1",
        params![id],
    )?;
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::Forget,
        Some(id),
        None,
        None,
        None,
        Some("hard_forget"),
    )?;
    bump_scope_write_seq_tx(&tx, &scope)?;
    // Force synchronous deterministic rewrite even if previous renderer was `dream@N` (§4.3).
    maybe_refresh_deterministic_profile_tx(&tx, &scope, profile_budget, actor, &now, true)?;
    tx.commit()?;

    vector_cache.remove(id);
    Ok(Some(scope))
}

fn handle_delete_promotions_for_record(
    conn: &mut Connection,
    record_id: &str,
) -> StoreResult<usize> {
    let mut stmt = conn.prepare("SELECT id, source_record_ids_json FROM pending_promotions")?;
    let matching_ids: Vec<String> = stmt
        .query_map([], |row| {
            let promo_id: String = row.get(0)?;
            let src_json: String = row.get(1)?;
            Ok((promo_id, src_json))
        })?
        .filter_map(|res| res.ok())
        .filter(|(_, src_json)| {
            serde_json::from_str::<Vec<String>>(src_json)
                .map(|ids| ids.iter().any(|id| id == record_id))
                .unwrap_or(false)
        })
        .map(|(promo_id, _)| promo_id)
        .collect();
    drop(stmt);

    let mut deleted = 0usize;
    for promo_id in matching_ids {
        deleted += conn.execute(
            "DELETE FROM pending_promotions WHERE id = ?1",
            params![promo_id],
        )?;
    }
    Ok(deleted)
}

fn handle_update_manual_profile(
    conn: &mut Connection,
    scope: &Scope,
    manual: &str,
    actor: &str,
) -> StoreResult<ProfileDoc> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let existing = crate::store::reader::get_profile(&tx, scope)?;
    let (generated, revision, renderer) = match existing {
        Some(p) => (p.generated, p.revision + 1, p.renderer),
        None => (String::new(), 1, DETERMINISTIC_RENDERER_VERSION.to_owned()),
    };
    tx.execute(
        "INSERT INTO profiles(scope_kind, scope_id, generated, manual, revision, renderer, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
           manual = excluded.manual,
           revision = excluded.revision,
           updated_at = excluded.updated_at",
        params![
            scope.kind.as_str(),
            &scope.id,
            &generated,
            manual,
            revision,
            &renderer,
            &now,
        ],
    )?;
    // `profile_rebuild` never stores profile full text in audit_log (§4.3, §5.1).
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::ProfileRebuild,
        None,
        None,
        None,
        None,
        Some(&format!(
            "manual_update:{}:rev={revision}",
            scope.display_label()
        )),
    )?;
    tx.commit()?;
    Ok(ProfileDoc {
        scope: scope.clone(),
        generated,
        manual: manual.to_owned(),
        revision,
        renderer,
        updated_at: now,
    })
}

fn handle_save_generated_profile(
    conn: &mut Connection,
    scope: &Scope,
    generated: &str,
    renderer: &str,
    actor: &str,
) -> StoreResult<ProfileDoc> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let existing = crate::store::reader::get_profile(&tx, scope)?;
    let (manual, revision) = match existing {
        Some(p) => (p.manual, p.revision + 1),
        None => (String::new(), 1),
    };
    tx.execute(
        "INSERT INTO profiles(scope_kind, scope_id, generated, manual, revision, renderer, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
           generated = excluded.generated,
           revision = excluded.revision,
           renderer = excluded.renderer,
           updated_at = excluded.updated_at",
        params![
            scope.kind.as_str(),
            &scope.id,
            generated,
            &manual,
            revision,
            renderer,
            &now,
        ],
    )?;
    append_audit_tx(
        &tx,
        &now,
        actor,
        AuditOp::ProfileRebuild,
        None,
        None,
        None,
        None,
        Some(&format!(
            "generated_rebuild:{}:renderer={renderer}:rev={revision}",
            scope.display_label()
        )),
    )?;
    tx.commit()?;
    Ok(ProfileDoc {
        scope: scope.clone(),
        generated: generated.to_owned(),
        manual,
        revision,
        renderer: renderer.to_owned(),
        updated_at: now,
    })
}

fn handle_upsert_vectors(
    conn: &mut Connection,
    model_id: &str,
    entries: &[(String, usize, f32, Vec<u8>)],
    vector_cache: &VectorCache,
) -> StoreResult<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    let mut cached = Vec::with_capacity(entries.len());
    for (record_id, dim, scale, bytes) in entries {
        let Some(rec) = get_record(&tx, record_id)? else {
            continue;
        };
        tx.execute(
            "INSERT INTO record_vectors(record_id, model_id, dim, scale, vec)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(record_id, model_id) DO UPDATE SET
               dim = excluded.dim,
               scale = excluded.scale,
               vec = excluded.vec",
            params![
                record_id,
                model_id,
                i64::try_from(*dim).unwrap_or(0),
                f64::from(*scale),
                bytes,
            ],
        )?;
        cached.push(CachedVector {
            record_id: rec.id,
            scope: rec.scope,
            is_active: rec.status == RecordStatus::Active,
            scale: *scale,
            bytes: bytes.clone(),
        });
    }
    tx.commit()?;
    let count = cached.len();
    for item in cached {
        vector_cache.upsert(model_id, item);
    }
    Ok(count)
}

fn handle_rebuild_fts(conn: &mut Connection) -> StoreResult<usize> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM records_fts_map", [])?;
    tx.execute(
        "INSERT INTO records_fts(records_fts) VALUES('delete-all')",
        [],
    )?;

    let active = list_records(&tx, None, Some(RecordStatus::Active), usize::MAX)?;
    for rec in &active {
        insert_fts_tx(&tx, &rec.id, &rec.content, rec.topic.as_deref())?;
    }
    tx.execute(
        "INSERT INTO meta(key, value) VALUES('tokenizer_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![TOKENIZER_VERSION],
    )?;
    tx.commit()?;
    Ok(active.len())
}

/// Records recall usage (`use_count += 1`, refreshes `last_used_at`).
fn handle_bump_usage(conn: &mut Connection, record_ids: &[String]) -> StoreResult<()> {
    if record_ids.is_empty() {
        return Ok(());
    }
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    for id in record_ids {
        let exists: Option<i64> = tx
            .query_row("SELECT 1 FROM records WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()?;
        if exists.is_some() {
            tx.execute(
                "INSERT INTO record_usage(record_id, last_used_at, use_count)
                 VALUES(?1, ?2, 1)
                 ON CONFLICT(record_id) DO UPDATE SET
                   last_used_at = excluded.last_used_at,
                   use_count = record_usage.use_count + 1",
                params![id, &now],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn handle_append_episode(conn: &mut Connection, input: NewEpisodeInput) -> StoreResult<Episode> {
    let title = input.title.trim().to_owned();
    let summary = input.summary.trim().to_owned();
    if title.is_empty() || summary.is_empty() {
        return Err(StoreError::InvalidInput(
            "episode title and summary must not be empty".into(),
        ));
    }
    let now = now_rfc3339();
    let tx = conn.transaction()?;

    // Short-window coalescing for adjacent `idle_sweep` triggers within 10 minutes so long chats
    // do not fragment into dozens of micro-episodes.
    let coalesce_target: Option<(String, i64, String, String, String)> = if input.trigger
        == "idle_sweep"
    {
        tx.query_row(
                "SELECT id, seq_from, started_at, ended_at, created_at
                 FROM episodes
                 WHERE scope_kind = ?1 AND scope_id = ?2 AND session_id = ?3 AND trigger = 'idle_sweep'
                 ORDER BY ended_at DESC, id DESC
                 LIMIT 1",
                params![input.scope.kind.as_str(), &input.scope.id, &input.session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?
            .filter(|(_, _, _, prev_ended, _)| {
                within_seconds(prev_ended.as_str(), &input.ended_at, EPISODE_IDLE_COALESCE_SECS)
            })
    } else {
        None
    };

    let (ep_id, seq_from, seq_to, started_at, ended_at, created_at) = if let Some((
        existing_id,
        prev_seq_from,
        prev_started,
        _,
        prev_created,
    )) = coalesce_target
    {
        let merged_from = u64::try_from(prev_seq_from)
            .unwrap_or(input.seq_from)
            .min(input.seq_from);
        let merged_to = input.seq_to.max(merged_from);
        let merged_started = if prev_started < input.started_at {
            prev_started
        } else {
            input.started_at.clone()
        };
        tx.execute(
            "UPDATE episodes
                 SET seq_from = ?1, seq_to = ?2, started_at = ?3, ended_at = ?4,
                     title = ?5, summary = ?6
                 WHERE id = ?7",
            params![
                i64::try_from(merged_from).unwrap_or(0),
                i64::try_from(merged_to).unwrap_or(0),
                &merged_started,
                &input.ended_at,
                &title,
                &summary,
                &existing_id,
            ],
        )?;
        (
            existing_id,
            merged_from,
            merged_to,
            merged_started,
            input.ended_at.clone(),
            prev_created,
        )
    } else {
        let new_id = new_record_id();
        tx.execute(
            "INSERT INTO episodes(
                   id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
                   started_at, ended_at, title, summary, created_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &new_id,
                input.scope.kind.as_str(),
                &input.scope.id,
                &input.session_id,
                &input.trigger,
                i64::try_from(input.seq_from).unwrap_or(0),
                i64::try_from(input.seq_to).unwrap_or(0),
                &input.started_at,
                &input.ended_at,
                &title,
                &summary,
                &now,
            ],
        )?;
        (
            new_id,
            input.seq_from,
            input.seq_to,
            input.started_at.clone(),
            input.ended_at.clone(),
            now,
        )
    };

    let mut linked_ids = Vec::new();
    for rid in &input.record_ids {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM records WHERE id = ?1 AND scope_kind = ?2 AND scope_id = ?3",
                params![rid, input.scope.kind.as_str(), &input.scope.id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            tx.execute(
                "INSERT OR IGNORE INTO episode_records(episode_id, record_id) VALUES(?1, ?2)",
                params![&ep_id, rid],
            )?;
            linked_ids.push(rid.clone());
        }
    }

    // Mirror latest segment into `session_digests` for backward compatibility.
    tx.execute(
        "INSERT INTO session_digests(session_id, scope_kind, scope_id, title, summary, ended_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(session_id) DO UPDATE SET
           title = excluded.title,
           summary = excluded.summary,
           ended_at = excluded.ended_at",
        params![
            &input.session_id,
            input.scope.kind.as_str(),
            &input.scope.id,
            &title,
            &summary,
            &ended_at,
        ],
    )?;

    tx.commit()?;
    Ok(Episode {
        id: ep_id,
        scope: input.scope,
        session_id: input.session_id,
        trigger: input.trigger,
        seq_from,
        seq_to,
        started_at,
        ended_at,
        title,
        summary,
        created_at,
        record_ids: linked_ids,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_import_data(
    conn: &mut Connection,
    records: &[MemoryRecord],
    profiles: &[ProfileDoc],
    episodes: &[Episode],
    actor: &str,
    profile_budget: usize,
    vector_cache: &VectorCache,
) -> StoreResult<usize> {
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let mut imported = 0usize;
    let mut touched_scopes = Vec::new();
    let mut deferred_supersedes: Vec<(String, String)> = Vec::new();
    for rec in records {
        let existing: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM records WHERE id = ?1",
                params![rec.id],
                |r| r.get(0),
            )
            .optional()?;
        if existing.is_some() {
            continue;
        }
        tx.execute(
            "INSERT INTO records(
               id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
               superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
               updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                rec.id,
                rec.scope.kind.as_str(),
                rec.scope.id,
                rec.kind.as_str(),
                rec.topic,
                rec.content,
                rec.origin.as_str(),
                rec.status.as_str(),
                i64::from(rec.sensitive),
                rec.occurred_at,
                rec.valid_from,
                rec.valid_until,
                rec.revision,
                rec.created_at,
                rec.updated_at,
            ],
        )?;
        if let Some(ref sup) = rec.superseded_by {
            deferred_supersedes.push((rec.id.clone(), sup.clone()));
        }
        insert_evidence_tx(&tx, &rec.id, &rec.evidence)?;
        insert_code_refs_tx(&tx, &rec.id, &rec.code_refs)?;
        if rec.status == RecordStatus::Active {
            insert_fts_tx(&tx, &rec.id, &rec.content, rec.topic.as_deref())?;
        }
        append_audit_tx(
            &tx,
            &now,
            actor,
            AuditOp::Add,
            Some(&rec.id),
            None,
            Some(&serialize_record_snapshot(rec)),
            None,
            Some("import"),
        )?;
        if !touched_scopes.contains(&rec.scope) {
            touched_scopes.push(rec.scope.clone());
        }
        imported += 1;
    }

    for (rec_id, sup_id) in deferred_supersedes {
        let target_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM records WHERE id = ?1",
                params![sup_id],
                |r| r.get(0),
            )
            .optional()?;
        if target_exists.is_some() {
            tx.execute(
                "UPDATE records SET superseded_by = ?1 WHERE id = ?2",
                params![sup_id, rec_id],
            )?;
        }
    }

    for profile in profiles {
        tx.execute(
            "INSERT OR IGNORE INTO profiles(
               scope_kind, scope_id, generated, manual, revision, renderer, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                profile.scope.kind.as_str(),
                profile.scope.id,
                profile.generated,
                profile.manual,
                profile.revision,
                profile.renderer,
                profile.updated_at,
            ],
        )?;
    }

    for ep in episodes {
        tx.execute(
            "INSERT OR IGNORE INTO episodes(
               id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
               started_at, ended_at, title, summary, created_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                ep.id,
                ep.scope.kind.as_str(),
                ep.scope.id,
                ep.session_id,
                ep.trigger,
                i64::try_from(ep.seq_from).unwrap_or(0),
                i64::try_from(ep.seq_to).unwrap_or(0),
                ep.started_at,
                ep.ended_at,
                ep.title,
                ep.summary,
                ep.created_at,
            ],
        )?;
        for rid in &ep.record_ids {
            let exists: Option<i64> = tx
                .query_row("SELECT 1 FROM records WHERE id = ?1", params![rid], |r| {
                    r.get(0)
                })
                .optional()?;
            if exists.is_some() {
                tx.execute(
                    "INSERT OR IGNORE INTO episode_records(episode_id, record_id) VALUES(?1, ?2)",
                    params![ep.id, rid],
                )?;
            }
        }
    }

    for scope in &touched_scopes {
        bump_scope_write_seq_tx(&tx, scope)?;
        maybe_refresh_deterministic_profile_tx(&tx, scope, profile_budget, actor, &now, false)?;
    }
    tx.commit()?;
    if imported > 0 {
        vector_cache.clear();
    }
    Ok(imported)
}

fn insert_record_tx(
    tx: &Transaction<'_>,
    scope: &Scope,
    input: &NewRecordInput,
    actor: &str,
    extractor_version: Option<&str>,
    reason: Option<&str>,
    now: &str,
) -> StoreResult<String> {
    if input.content.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "record content must not be empty".into(),
        ));
    }
    if input.kind == RecordKind::Event
        && input
            .occurred_at
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(StoreError::InvalidInput(
            "event record requires occurred_at".into(),
        ));
    }
    let id = input.id.clone().unwrap_or_else(new_record_id);
    tx.execute(
        "INSERT INTO records(
           id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
           superseded_by, occurred_at, valid_from, valid_until, revision, created_at, updated_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?11, ?12, 1, ?13, ?13)",
        params![
            id,
            scope.kind.as_str(),
            &scope.id,
            input.kind.as_str(),
            input.topic,
            input.content.trim(),
            input.origin.as_str(),
            input.status.as_str(),
            i64::from(input.sensitive),
            input.occurred_at,
            input.valid_from,
            input.valid_until,
            now,
        ],
    )?;
    insert_evidence_tx(tx, &id, &input.evidence)?;
    insert_code_refs_tx(tx, &id, &input.code_refs)?;
    if input.status == RecordStatus::Active {
        insert_fts_tx(tx, &id, input.content.trim(), input.topic.as_deref())?;
    }
    let snapshot = serde_json::json!({
        "id": id,
        "scope": scope.display_label(),
        "kind": input.kind.as_str(),
        "topic": input.topic,
        "content": input.content.trim(),
        "origin": input.origin.as_str(),
        "status": input.status.as_str(),
        "sensitive": input.sensitive,
        "valid_from": input.valid_from,
        "valid_until": input.valid_until,
    })
    .to_string();
    append_audit_tx(
        tx,
        now,
        actor,
        AuditOp::Add,
        Some(&id),
        None,
        Some(&snapshot),
        extractor_version,
        reason,
    )?;
    Ok(id)
}

fn insert_evidence_tx(
    tx: &Transaction<'_>,
    record_id: &str,
    evidence: &[EvidenceRef],
) -> StoreResult<()> {
    for ev in evidence {
        let seq_i64 = ev.event_seq.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
        tx.execute(
            "INSERT INTO record_evidence(record_id, session_id, message_id, role, event_seq)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                record_id,
                ev.session_id,
                ev.message_id,
                ev.role.as_str(),
                seq_i64,
            ],
        )?;
    }
    Ok(())
}

/// Collects all episodes tainted by `record_id` via BOTH `episode_records` AND range overlap on
/// `record_evidence` `(session_id, seq_from..=seq_to)` (or all same-session episodes when
/// `event_seq` is absent), plus affected session IDs for `session_digests` scrubbing.
fn collect_tainted_episodes_tx(
    tx: &Transaction<'_>,
    scope: &Scope,
    record_id: &str,
    evidence: &[EvidenceRef],
) -> StoreResult<(Vec<String>, Vec<String>)> {
    let mut ep_ids: HashSet<String> = HashSet::new();
    let mut session_ids: HashSet<String> = HashSet::new();

    // Source A: explicit `episode_records` linkage.
    {
        let mut stmt = tx.prepare(
            "SELECT e.id, e.session_id
             FROM episode_records er
             JOIN episodes e ON e.id = er.episode_id
             WHERE er.record_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![record_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (eid, sid) in rows {
            ep_ids.insert(eid);
            session_ids.insert(sid);
        }
    }

    // Source B: fallback overlap against `(scope_kind, scope_id, session_id, seq_from..=seq_to)`.
    for ev in evidence {
        session_ids.insert(ev.session_id.clone());
        match ev.event_seq {
            Some(seq) => {
                let seq_i = i64::try_from(seq).unwrap_or(i64::MAX);
                let mut stmt = tx.prepare(
                    "SELECT id FROM episodes
                     WHERE scope_kind = ?1 AND scope_id = ?2 AND session_id = ?3
                       AND ((seq_from <= ?4 AND seq_to >= ?4) OR (seq_from = 0 AND seq_to = 0))",
                )?;
                let rows = stmt
                    .query_map(
                        params![scope.kind.as_str(), &scope.id, &ev.session_id, seq_i],
                        |r| r.get::<_, String>(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ep_ids.extend(rows);
            },
            None => {
                let mut stmt = tx.prepare(
                    "SELECT id FROM episodes
                     WHERE scope_kind = ?1 AND scope_id = ?2 AND session_id = ?3",
                )?;
                let rows = stmt
                    .query_map(
                        params![scope.kind.as_str(), &scope.id, &ev.session_id],
                        |r| r.get::<_, String>(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ep_ids.extend(rows);
            },
        }
    }

    Ok((
        ep_ids.into_iter().collect(),
        session_ids.into_iter().collect(),
    ))
}

fn rebuild_episode_summary_deterministic(remaining_contents: &[String]) -> String {
    let mut out = String::new();
    for (idx, content) in remaining_contents.iter().enumerate() {
        let piece: String = content.trim().chars().take(120).collect();
        if piece.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('；');
        }
        out.push_str(&piece);
        if idx >= 3 || out.chars().count() >= 360 {
            break;
        }
    }
    out
}

fn within_seconds(earlier_rfc3339: &str, later_rfc3339: &str, max_secs: i64) -> bool {
    let Ok(t1) = earlier_rfc3339.parse::<jiff::Timestamp>() else {
        return false;
    };
    let Ok(t2) = later_rfc3339.parse::<jiff::Timestamp>() else {
        return false;
    };
    let diff = t2.as_second() - t1.as_second();
    (0..=max_secs).contains(&diff)
}

fn insert_code_refs_tx(tx: &Transaction<'_>, record_id: &str, refs: &[CodeRef]) -> StoreResult<()> {
    for r in refs {
        tx.execute(
            "INSERT INTO record_code_refs(record_id, path, symbol, snippet_hash)
             VALUES(?1, ?2, ?3, ?4)",
            params![record_id, r.path, r.symbol, r.snippet_hash],
        )?;
    }
    Ok(())
}

fn insert_fts_tx(
    tx: &Transaction<'_>,
    record_id: &str,
    content: &str,
    topic: Option<&str>,
) -> StoreResult<()> {
    let tokenized = tokenize_for_index(content, topic);
    let bi_text = tokenized.bi_fts_text();
    let uni_text = tokenized.uni_fts_text();
    tx.execute(
        "INSERT INTO records_fts_map(record_id) VALUES(?1)",
        params![record_id],
    )?;
    let rowid = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO records_fts(rowid, bi, uni) VALUES(?1, ?2, ?3)",
        params![rowid, bi_text, uni_text],
    )?;
    Ok(())
}

fn delete_fts_tx(tx: &Transaction<'_>, record_id: &str) -> StoreResult<()> {
    let rowid: Option<i64> = tx
        .query_row(
            "SELECT fts_rowid FROM records_fts_map WHERE record_id = ?1",
            params![record_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(rowid) = rowid {
        tx.execute("DELETE FROM records_fts WHERE rowid = ?1", params![rowid])?;
        tx.execute(
            "DELETE FROM records_fts_map WHERE fts_rowid = ?1",
            params![rowid],
        )?;
    }
    Ok(())
}

fn bump_scope_write_seq_tx(tx: &Transaction<'_>, scope: &Scope) -> StoreResult<i64> {
    tx.execute(
        "INSERT INTO scope_state(scope_kind, scope_id, write_seq)
         VALUES(?1, ?2, 1)
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
           write_seq = scope_state.write_seq + 1",
        params![scope.kind.as_str(), &scope.id],
    )?;
    let seq: i64 = tx.query_row(
        "SELECT write_seq FROM scope_state WHERE scope_kind = ?1 AND scope_id = ?2",
        params![scope.kind.as_str(), &scope.id],
        |row| row.get(0),
    )?;
    Ok(seq)
}

fn maybe_refresh_deterministic_profile_tx(
    tx: &Transaction<'_>,
    scope: &Scope,
    token_budget: usize,
    actor: &str,
    now: &str,
    force_overwrite: bool,
) -> StoreResult<()> {
    let existing = crate::store::reader::get_profile(tx, scope)?;
    if !force_overwrite
        && let Some(ref prof) = existing
        && prof.renderer.starts_with("dream@")
    {
        return Ok(());
    }
    let active = list_records(tx, Some(scope), Some(RecordStatus::Active), 500)?;
    let usage_map = crate::store::reader::load_usage_map_for_scope(tx, scope)?;
    let rendered = crate::policy::render_deterministic_profile_with_usage(
        scope,
        &active,
        &usage_map,
        token_budget,
    );
    let (manual, next_rev) = match existing {
        Some(p) => {
            if !force_overwrite
                && p.generated == rendered
                && p.renderer == DETERMINISTIC_RENDERER_VERSION
            {
                return Ok(());
            }
            (p.manual, p.revision + 1)
        },
        None => (String::new(), 1),
    };
    tx.execute(
        "INSERT INTO profiles(scope_kind, scope_id, generated, manual, revision, renderer, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
           generated = excluded.generated,
           revision = excluded.revision,
           renderer = excluded.renderer,
           updated_at = excluded.updated_at",
        params![
            scope.kind.as_str(),
            &scope.id,
            rendered,
            manual,
            next_rev,
            DETERMINISTIC_RENDERER_VERSION,
            now,
        ],
    )?;
    append_audit_tx(
        tx,
        now,
        actor,
        AuditOp::ProfileRebuild,
        None,
        None,
        None,
        None,
        Some(&format!(
            "deterministic_rebuild:{}:rev={next_rev}",
            scope.display_label()
        )),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_audit_tx(
    tx: &Transaction<'_>,
    at: &str,
    actor: &str,
    op: AuditOp,
    record_id: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
    extractor_version: Option<&str>,
    reason: Option<&str>,
) -> StoreResult<()> {
    tx.execute(
        "INSERT INTO audit_log(at, actor, op, record_id, before, after, extractor_version, reason)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            at,
            actor,
            op.as_str(),
            record_id,
            before,
            after,
            extractor_version,
            reason,
        ],
    )?;
    Ok(())
}

fn serialize_record_snapshot(rec: &MemoryRecord) -> String {
    serde_json::json!({
        "id": rec.id,
        "scope": rec.scope.display_label(),
        "kind": rec.kind.as_str(),
        "topic": rec.topic,
        "content": rec.content,
        "origin": rec.origin.as_str(),
        "status": rec.status.as_str(),
        "sensitive": rec.sensitive,
        "superseded_by": rec.superseded_by,
        "occurred_at": rec.occurred_at,
        "valid_from": rec.valid_from,
        "valid_until": rec.valid_until,
        "revision": rec.revision,
    })
    .to_string()
}
