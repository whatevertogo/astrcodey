//! Single-file SQLite authoritative storage (`memory.db`), atomic bi-temporal graph projection,
//! soft-preference state machine, undoable soft deletion, and profile snapshots.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

use astrcode_extension_sdk::{hostpaths, time::format_rfc3339};
use jiff::Timestamp;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    config::EXTENSION_ID,
    model::{
        DeletionBatch, EdgeKind, EvidenceRef, GraphEdge, GraphNode, MemoItem, MemoStatus,
        MemoryDomain, MemoryKind, MemoryRecord, MemorySource, MemoryStatus, NamespaceInfo,
        NamespaceKind, NodeType, OWNER_NAMESPACE, ProfileSnapshot, RawRef, SessionBinding, SoulDoc,
        TrustLevel, UpsertMemoryInput, UpsertMemoryOutcome, validate_namespace,
    },
    tokenizer::{
        TokenJaccardMatcher, extract_deterministic_entities, is_generic_graph_term,
        is_self_reference, normalize_content, normalize_content_into, normalize_entity_name,
    },
};

const DB_FILE_NAME: &str = "memory.db";
const SCHEMA_VERSION: &str = "1";
const MAX_PROFILE_SNAPSHOTS: i64 = 5;
const MAX_DELETION_BATCHES: i64 = 10;

#[derive(Debug, Error)]
pub(crate) enum MemoryDbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("corrupt stored data: {0}")]
    CorruptData(String),
}

pub(crate) type DbResult<T> = Result<T, MemoryDbError>;

pub(crate) struct NamespaceSnapshot {
    pub trust_level: TrustLevel,
    pub slot_notes: Vec<MemoryRecord>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub vectors: BTreeMap<String, Vec<f32>>,
}

pub(crate) struct UpsertMemoInput<'a> {
    pub namespace: &'a str,
    pub id: Option<&'a str>,
    pub title: &'a str,
    pub detail: &'a str,
    pub priority: u8,
    pub due_at: Option<&'a str>,
    pub raw_ref: Option<&'a RawRef>,
}

pub(crate) struct MemoryDb {
    root_dir: PathBuf,
    conn: Mutex<Connection>,
}

impl MemoryDb {
    pub(crate) fn open(root_dir: impl Into<PathBuf>) -> DbResult<Self> {
        let root_dir = root_dir.into();
        std::fs::create_dir_all(&root_dir)?;
        let db_path = root_dir.join(DB_FILE_NAME);
        let conn = Connection::open(&db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        conn.pragma_update(None, "cache_size", -16000_i64)?;

        let db = Self {
            root_dir,
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        db.ensure_namespace(OWNER_NAMESPACE, EXTENSION_ID, Some("Personal Owner"), None)?;
        Ok(db)
    }

    fn init_schema(&self) -> DbResult<()> {
        let conn = self.conn.lock();
        conn.execute_batch(SCHEMA_SQL)?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_meta(key, value) VALUES('schema_version', ?1)",
            params![SCHEMA_VERSION],
        )?;
        Ok(())
    }

    // ─── Namespaces & Session Bindings ──────────────────────────────────

    pub(crate) fn ensure_namespace(
        &self,
        namespace: &str,
        owner_extension: &str,
        display_name: Option<&str>,
        trust_override: Option<TrustLevel>,
    ) -> DbResult<(NamespaceInfo, bool)> {
        let conn = self.conn.lock();
        ensure_namespace_tx(
            &conn,
            namespace,
            owner_extension,
            display_name,
            trust_override,
        )
    }

    pub(crate) fn list_namespaces(&self) -> DbResult<Vec<NamespaceInfo>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT namespace, kind, owner_extension, display_name, trust_level, created_at, \
             updated_at
             FROM namespaces ORDER BY CASE WHEN namespace = 'owner' THEN 0 ELSE 1 END, namespace \
             ASC",
        )?;
        Ok(stmt
            .query_map([], map_namespace_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ─── Session Bindings ───────────────────────────────────────────────

    pub(crate) fn bind_session(
        &self,
        session_id: &str,
        namespace: &str,
        overlay_scopes: &[String],
        chat_kind: &str,
        primary_subject: &str,
        bound_by: &str,
    ) -> DbResult<SessionBinding> {
        if session_id.trim().is_empty() {
            return Err(MemoryDbError::InvalidInput(
                "session_id cannot be empty".to_owned(),
            ));
        }
        validate_namespace(namespace).map_err(MemoryDbError::InvalidInput)?;
        for extra in overlay_scopes {
            validate_namespace(extra).map_err(MemoryDbError::InvalidInput)?;
        }
        let now = now_rfc3339();
        let overlay_json = serde_json::to_string(overlay_scopes)?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        let existing_bound_by: Option<String> = tx
            .query_row(
                "SELECT bound_by FROM session_bindings WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(ref existing_owner) = existing_bound_by
            && existing_owner != bound_by
            && bound_by != EXTENSION_ID
        {
            return Err(MemoryDbError::PermissionDenied(format!(
                "session '{session_id}' is already bound by '{existing_owner}'"
            )));
        }

        // Only ensure the primary namespace (caller has Write permission); read-only
        // `overlay_scopes` are validated above and never auto-created.
        ensure_namespace_tx(&tx, namespace, bound_by, None, None)?;
        tx.execute(
            "INSERT INTO session_bindings(session_id, namespace, overlay_scopes, chat_kind, \
             primary_subject, bound_by, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(session_id) DO UPDATE SET
                namespace = excluded.namespace,
                overlay_scopes = excluded.overlay_scopes,
                chat_kind = excluded.chat_kind,
                primary_subject = excluded.primary_subject,
                bound_by = excluded.bound_by,
                updated_at = excluded.updated_at",
            params![
                session_id,
                namespace,
                overlay_json,
                chat_kind,
                primary_subject,
                bound_by,
                now
            ],
        )?;
        tx.commit()?;
        Ok(SessionBinding {
            session_id: session_id.to_owned(),
            namespace: namespace.to_owned(),
            overlay_scopes: overlay_scopes.to_vec(),
            chat_kind: chat_kind.to_owned(),
            primary_subject: primary_subject.to_owned(),
            bound_by: bound_by.to_owned(),
            updated_at: now,
        })
    }

    pub(crate) fn get_session_binding(&self, session_id: &str) -> DbResult<Option<SessionBinding>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT session_id, namespace, overlay_scopes, chat_kind, primary_subject, \
                 bound_by, updated_at
                 FROM session_bindings WHERE session_id = ?1",
                params![session_id],
                |row| {
                    let overlay_raw: String = row.get(2)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        overlay_raw,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            session_id,
            namespace,
            overlay_raw,
            chat_kind,
            primary_subject,
            bound_by,
            updated_at,
        )) = row
        else {
            return Ok(None);
        };
        let overlay_scopes: Vec<String> = serde_json::from_str(&overlay_raw)?;
        Ok(Some(SessionBinding {
            session_id,
            namespace,
            overlay_scopes,
            chat_kind,
            primary_subject,
            bound_by,
            updated_at,
        }))
    }

    // ─── Core Memory CRUD + Bi-temporal Graph Projection ────────────────

    pub(crate) fn upsert_memory(&self, input: UpsertMemoryInput) -> DbResult<UpsertMemoryOutcome> {
        let content = sanitize_memory_content(&input.content);
        if content.is_empty() {
            return Err(MemoryDbError::InvalidInput(
                "memory content cannot be empty".to_owned(),
            ));
        }
        validate_namespace(&input.namespace).map_err(MemoryDbError::InvalidInput)?;

        let now = now_rfc3339();
        let today = now.get(..10).unwrap_or(&now).to_owned();
        let content_fp = content_fingerprint(&input.namespace, &input.subject_id, &content);
        let memory_key = input
            .memory_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let importance = input.importance.clamp(1, 10);
        let confidence = input.confidence.clamp(0.0, 1.0);

        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        ensure_namespace_tx(&tx, &input.namespace, EXTENSION_ID, None, None)?;

        // 1. Rejection tombstone check: never resurrect previously rejected soft preferences.
        if input.soft_inferred
            && is_fingerprint_rejected(
                &tx,
                &input.namespace,
                &input.subject_id,
                &content_fp,
                memory_key.as_deref(),
            )?
        {
            tx.commit()?;
            return Ok(UpsertMemoryOutcome {
                id: String::new(),
                action: "rejected_locked".to_owned(),
                status: MemoryStatus::Rejected,
                previous_id: None,
            });
        }

        // 2. Check existing active slot for Semantic memories with memory_key.
        let mut previous_id: Option<String> = None;
        if input.kind == MemoryKind::Semantic
            && let Some(ref key) = memory_key
            && let Some(existing) =
                find_active_by_slot(&tx, &input.namespace, &input.subject_id, key)?
        {
            if normalize_content(&existing.content) == normalize_content(&content) {
                let outcome = reinforce_or_promote_existing(
                    &tx,
                    &existing,
                    input.raw_ref.as_ref(),
                    &today,
                    &now,
                    !input.soft_inferred,
                )?;
                tx.commit()?;
                return Ok(outcome);
            }
            // Slot superseded: atomically invalidate old record + close its graph edges.
            invalidate_memory_tx(&tx, &existing.id, &now)?;
            previous_id = Some(existing.id);
        }

        // 3. Check explicit `replaces` or fuzzy similar match (when no slot already matched).
        if previous_id.is_none() {
            let candidate = if let Some(ref rep) = input.replaces
                && !rep.trim().is_empty()
            {
                find_by_substring_tx(&tx, &input.namespace, rep)?
            } else {
                find_similar_active_tx(
                    &tx,
                    &input.namespace,
                    &input.subject_id,
                    input.kind,
                    &content,
                    &content_fp,
                )?
            };

            if let Some(existing) = candidate {
                if normalize_content(&existing.content) == normalize_content(&content) {
                    let outcome = reinforce_or_promote_existing(
                        &tx,
                        &existing,
                        input.raw_ref.as_ref(),
                        &today,
                        &now,
                        !input.soft_inferred,
                    )?;
                    tx.commit()?;
                    return Ok(outcome);
                }
                if existing.status == MemoryStatus::Pending && input.soft_inferred {
                    // Second independent evidence arrives for similar pending preference ->
                    // promote!
                    let (refs, new_count) =
                        advance_evidence(&existing, input.raw_ref.as_ref(), &today);
                    let new_status = if new_count >= 2 {
                        MemoryStatus::Usable
                    } else {
                        MemoryStatus::Pending
                    };
                    let refs_json = serde_json::to_string(&refs)?;
                    let entities = merge_entities(&content, memory_key.as_deref(), &input.entities);
                    let entities_json = serde_json::to_string(&entities)?;
                    tx.execute(
                        "UPDATE memories SET content = ?1, status = ?2, evidence_count = ?3, \
                         evidence_refs = ?4,
                         entities_json = ?5, content_fingerprint = ?6, updated_at = ?7 WHERE id = \
                         ?8",
                        params![
                            content,
                            new_status.as_str(),
                            new_count,
                            refs_json,
                            entities_json,
                            content_fp,
                            now,
                            existing.id
                        ],
                    )?;
                    tx.execute(
                        "DELETE FROM memory_vectors WHERE memory_id = ?1",
                        params![existing.id],
                    )?;
                    close_edges_for_memory_tx(&tx, &existing.id, &now)?;
                    project_graph_for_memory_tx(
                        &tx,
                        GraphProjectionInput {
                            memory_id: &existing.id,
                            namespace: &input.namespace,
                            subject_id: &input.subject_id,
                            importance,
                            entities: &entities,
                            triples: &input.triples,
                            now: &now,
                        },
                    )?;
                    if new_status != MemoryStatus::Usable {
                        close_edges_for_memory_tx(&tx, &existing.id, &now)?;
                    }
                    tx.commit()?;
                    return Ok(UpsertMemoryOutcome {
                        id: existing.id,
                        action: if new_status == MemoryStatus::Usable {
                            "promoted".to_owned()
                        } else {
                            "updated".to_owned()
                        },
                        status: new_status,
                        previous_id: None,
                    });
                }

                // Supersede the matched older record cleanly via bi-temporal invalidation.
                invalidate_memory_tx(&tx, &existing.id, &now)?;
                previous_id = Some(existing.id);
            }
        }

        // 4. Insert new record.
        let id = format!("mem_{}", Uuid::new_v4());
        let initial_status = if input.soft_inferred && !input.domain.is_safety_domain() {
            MemoryStatus::Pending
        } else {
            MemoryStatus::Usable
        };
        let evidence_refs = vec![evidence_from_raw(input.raw_ref.as_ref(), &today)];
        let evidence_json = serde_json::to_string(&evidence_refs)?;
        let entities = merge_entities(&content, memory_key.as_deref(), &input.entities);
        let entities_json = serde_json::to_string(&entities)?;
        let half_life = if input.domain.is_safety_domain() {
            36500.0_f32
        } else if input.kind == MemoryKind::Semantic {
            90.0_f32
        } else {
            30.0_f32
        };

        tx.execute(
            "INSERT INTO memories(
                id, namespace, kind, domain, subject_id, actor_id, memory_key, content,
                importance, confidence, source, status, evidence_count, evidence_refs,
                rejected_fingerprints, valid_from, invalid_at, occurred_at, recorded_at, \
             updated_at,
                last_accessed_at, access_count, half_life_days,
                source_session_id, source_seq_from, source_seq_to, entities_json, \
             content_fingerprint
            ) VALUES(
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, 1, ?13,
                '[]', ?14, NULL, ?15, ?14, ?14,
                NULL, 0, ?16,
                ?17, ?18, ?19, ?20, ?21
            )",
            params![
                id,
                input.namespace,
                input.kind.as_str(),
                input.domain.as_str(),
                input.subject_id,
                input.actor_id,
                memory_key,
                content,
                i64::from(importance),
                f64::from(confidence),
                input.source.as_str(),
                initial_status.as_str(),
                evidence_json,
                now,
                input.occurred_at,
                f64::from(half_life),
                input.raw_ref.as_ref().map(|r| r.session_id.as_str()),
                input.raw_ref.as_ref().map(|r| r.seq_from as i64),
                input.raw_ref.as_ref().map(|r| r.seq_to as i64),
                entities_json,
                content_fp,
            ],
        )?;

        project_graph_for_memory_tx(
            &tx,
            GraphProjectionInput {
                memory_id: &id,
                namespace: &input.namespace,
                subject_id: &input.subject_id,
                importance,
                entities: &entities,
                triples: &input.triples,
                now: &now,
            },
        )?;
        if initial_status != MemoryStatus::Usable {
            close_edges_for_memory_tx(&tx, &id, &now)?;
        }

        tx.commit()?;
        Ok(UpsertMemoryOutcome {
            id,
            action: if previous_id.is_some() {
                "updated".to_owned()
            } else {
                "added".to_owned()
            },
            status: initial_status,
            previous_id,
        })
    }

    pub(crate) fn update_memory_content(
        &self,
        namespace: &str,
        id: &str,
        new_content: &str,
        new_domain: Option<MemoryDomain>,
        new_importance: Option<u8>,
    ) -> DbResult<MemoryRecord> {
        let content = sanitize_memory_content(new_content);
        if content.is_empty() {
            return Err(MemoryDbError::InvalidInput(
                "memory content cannot be empty".to_owned(),
            ));
        }
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let existing = get_memory_tx(&tx, id)?
            .filter(|r| r.namespace == namespace)
            .ok_or_else(|| MemoryDbError::NotFound(format!("memory '{id}' in '{namespace}'")))?;

        let domain = new_domain.unwrap_or(existing.domain);
        let importance = new_importance.unwrap_or(existing.importance).clamp(1, 10);
        let entities = merge_entities(&content, existing.memory_key.as_deref(), &existing.entities);
        let entities_json = serde_json::to_string(&entities)?;
        let content_fp = content_fingerprint(&existing.namespace, &existing.subject_id, &content);

        tx.execute(
            "UPDATE memories SET content = ?1, domain = ?2, importance = ?3, entities_json = ?4,
             content_fingerprint = ?5, updated_at = ?6 WHERE id = ?7",
            params![
                content,
                domain.as_str(),
                i64::from(importance),
                entities_json,
                content_fp,
                now,
                id
            ],
        )?;
        tx.execute(
            "DELETE FROM memory_vectors WHERE memory_id = ?1",
            params![id],
        )?;
        close_edges_for_memory_tx(&tx, id, &now)?;
        project_graph_for_memory_tx(
            &tx,
            GraphProjectionInput {
                memory_id: id,
                namespace: &existing.namespace,
                subject_id: &existing.subject_id,
                importance,
                entities: &entities,
                triples: &[],
                now: &now,
            },
        )?;
        if existing.status != MemoryStatus::Usable {
            close_edges_for_memory_tx(&tx, id, &now)?;
        }
        let updated =
            get_memory_tx(&tx, id)?.ok_or_else(|| MemoryDbError::NotFound(id.to_owned()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn set_memory_status(
        &self,
        namespace: &str,
        id: &str,
        status: MemoryStatus,
    ) -> DbResult<MemoryRecord> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let existing = get_memory_tx(&tx, id)?
            .filter(|r| r.namespace == namespace)
            .ok_or_else(|| MemoryDbError::NotFound(format!("memory '{id}' in '{namespace}'")))?;

        let mut rejected_fps = existing.rejected_fingerprints.clone();
        if status == MemoryStatus::Rejected {
            let fp =
                content_fingerprint(&existing.namespace, &existing.subject_id, &existing.content);
            if !rejected_fps.contains(&fp) {
                rejected_fps.push(fp);
            }
        }
        let fps_json = serde_json::to_string(&rejected_fps)?;
        let invalid_at = match status {
            MemoryStatus::Rejected | MemoryStatus::Deleted => Some(now.as_str()),
            MemoryStatus::Usable
            | MemoryStatus::Pending
            | MemoryStatus::Paused
            | MemoryStatus::Archived => None,
        };
        let clear_key = if matches!(status, MemoryStatus::Usable | MemoryStatus::Paused)
            && existing.kind == MemoryKind::Semantic
            && let Some(ref key) = existing.memory_key
        {
            find_active_by_slot(&tx, &existing.namespace, &existing.subject_id, key)?
                .is_some_and(|other| other.id != existing.id)
        } else {
            false
        };
        if clear_key {
            tx.execute(
                "UPDATE memories SET status = ?1, invalid_at = ?2, memory_key = NULL, \
                 rejected_fingerprints = ?3, updated_at = ?4
                 WHERE id = ?5",
                params![status.as_str(), invalid_at, fps_json, now, id],
            )?;
        } else {
            tx.execute(
                "UPDATE memories SET status = ?1, invalid_at = ?2, rejected_fingerprints = ?3, \
                 updated_at = ?4
                 WHERE id = ?5",
                params![status.as_str(), invalid_at, fps_json, now, id],
            )?;
        }
        if status == MemoryStatus::Usable {
            tx.execute(
                "UPDATE graph_edges SET invalid_at = NULL WHERE source_memory_id = ?1",
                params![id],
            )?;
        } else {
            close_edges_for_memory_tx(&tx, id, &now)?;
        }
        let updated =
            get_memory_tx(&tx, id)?.ok_or_else(|| MemoryDbError::NotFound(id.to_owned()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn soft_delete_memories(
        &self,
        namespace: &str,
        ids: Option<&[String]>,
        match_pattern: Option<&str>,
        hard_delete: bool,
    ) -> DbResult<(Option<String>, Vec<MemoryRecord>)> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        let mut targets = Vec::new();
        if let Some(id_list) = ids {
            for id in id_list {
                if let Some(rec) = get_memory_tx(&tx, id)?
                    && rec.namespace == namespace
                    && rec.status != MemoryStatus::Deleted
                {
                    targets.push(rec);
                }
            }
        } else if let Some(pattern) = match_pattern {
            let lower = pattern.trim().to_ascii_lowercase();
            if !lower.is_empty() {
                let all = list_memories_tx(&tx, namespace, None, None, false, 10_000)?;
                for rec in all {
                    if rec.status != MemoryStatus::Deleted
                        && (rec.content.to_lowercase().contains(&lower)
                            || rec
                                .memory_key
                                .as_deref()
                                .is_some_and(|k| k.to_lowercase().contains(&lower)))
                    {
                        targets.push(rec);
                    }
                }
            }
        }

        if targets.is_empty() {
            tx.commit()?;
            return Ok((None, Vec::new()));
        }

        let deleted_ids: Vec<String> = targets.iter().map(|r| r.id.clone()).collect();
        if hard_delete {
            for id in &deleted_ids {
                tx.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
            }
            tx.commit()?;
            return Ok((None, targets));
        }

        for id in &deleted_ids {
            tx.execute(
                "UPDATE memories SET status = 'deleted', invalid_at = ?1, updated_at = ?1 WHERE \
                 id = ?2",
                params![now, id],
            )?;
            close_edges_for_memory_tx(&tx, id, &now)?;
        }

        let batch_id = format!("del_{}", Uuid::new_v4());
        let ids_json = serde_json::to_string(&deleted_ids)?;
        let summary = format!(
            "Deleted {} record(s): {}",
            deleted_ids.len(),
            targets
                .first()
                .map(|r| char_prefix(&r.content, 60))
                .unwrap_or("")
        );
        tx.execute(
            "INSERT INTO deletion_batches(batch_id, namespace, memory_ids, summary, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![batch_id, namespace, ids_json, summary, now],
        )?;
        // Trim old batches per namespace.
        tx.execute(
            "DELETE FROM deletion_batches WHERE namespace = ?1 AND batch_id NOT IN (
                SELECT batch_id FROM deletion_batches WHERE namespace = ?1 ORDER BY created_at \
             DESC LIMIT ?2
             )",
            params![namespace, MAX_DELETION_BATCHES],
        )?;

        tx.commit()?;
        Ok((Some(batch_id), targets))
    }

    pub(crate) fn restore_deletion_batch(
        &self,
        namespace: &str,
        batch_id: &str,
    ) -> DbResult<Vec<String>> {
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        let ids_json: Option<String> = tx
            .query_row(
                "SELECT memory_ids FROM deletion_batches WHERE batch_id = ?1 AND namespace = ?2",
                params![batch_id, namespace],
                |row| row.get(0),
            )
            .optional()?;
        let Some(ids_json) = ids_json else {
            return Err(MemoryDbError::NotFound(format!(
                "deletion batch '{batch_id}' in '{namespace}'"
            )));
        };
        let ids: Vec<String> = serde_json::from_str(&ids_json)?;
        let mut restored = Vec::new();
        for id in ids {
            let Some(rec) = get_memory_tx(&tx, &id)? else {
                continue;
            };
            if rec.status != MemoryStatus::Deleted {
                continue;
            }
            // If an active slot now occupies the same memory_key, restore without key collision.
            let clear_key = if rec.kind == MemoryKind::Semantic
                && let Some(ref key) = rec.memory_key
            {
                find_active_by_slot(&tx, &rec.namespace, &rec.subject_id, key)?
                    .is_some_and(|other| other.id != rec.id)
            } else {
                false
            };
            if clear_key {
                tx.execute(
                    "UPDATE memories SET status = 'usable', invalid_at = NULL, memory_key = NULL, \
                     updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            } else {
                tx.execute(
                    "UPDATE memories SET status = 'usable', invalid_at = NULL, updated_at = ?1 \
                     WHERE id = ?2",
                    params![now, id],
                )?;
            }
            tx.execute(
                "UPDATE graph_edges SET invalid_at = NULL WHERE source_memory_id = ?1",
                params![id],
            )?;
            restored.push(id);
        }
        tx.execute(
            "DELETE FROM deletion_batches WHERE batch_id = ?1",
            params![batch_id],
        )?;
        tx.commit()?;
        Ok(restored)
    }

    pub(crate) fn list_deletion_batches(&self, namespace: &str) -> DbResult<Vec<DeletionBatch>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT batch_id, namespace, memory_ids, summary, created_at
             FROM deletion_batches WHERE namespace = ?1 ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![namespace, MAX_DELETION_BATCHES], |row| {
            let ids_raw: String = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                ids_raw,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (batch_id, namespace, ids_raw, summary, created_at) = row?;
            let memory_ids: Vec<String> = serde_json::from_str(&ids_raw)?;
            out.push(DeletionBatch {
                batch_id,
                namespace,
                memory_ids,
                summary,
                created_at,
            });
        }
        Ok(out)
    }

    pub(crate) fn get_memory(&self, id: &str) -> DbResult<Option<MemoryRecord>> {
        let conn = self.conn.lock();
        get_memory_tx(&conn, id)
    }

    pub(crate) fn list_memories(
        &self,
        namespace: &str,
        kind: Option<MemoryKind>,
        status: Option<MemoryStatus>,
        include_invalid: bool,
        limit: usize,
    ) -> DbResult<Vec<MemoryRecord>> {
        let conn = self.conn.lock();
        list_memories_tx(&conn, namespace, kind, status, include_invalid, limit)
    }

    pub(crate) fn load_recallable_memories(&self, namespace: &str) -> DbResult<Vec<MemoryRecord>> {
        self.list_memories(namespace, None, Some(MemoryStatus::Usable), false, 50_000)
    }

    /// Loads trust level, recallable memories, active graph, and vectors for `namespace`
    /// inside a single read transaction so `NamespaceIndex::build` observes an atomic snapshot.
    pub(crate) fn load_namespace_snapshot(
        &self,
        namespace: &str,
        active_model_id: Option<&str>,
    ) -> DbResult<NamespaceSnapshot> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let trust_level = namespace_trust_tx(&tx, namespace)?;
        let slot_notes = list_memories_tx(
            &tx,
            namespace,
            None,
            Some(MemoryStatus::Usable),
            false,
            50_000,
        )?;
        let (nodes, edges) = load_active_graph_tx(&tx, namespace)?;
        let vectors = match active_model_id {
            Some(mid) => load_vectors_for_namespace_tx(&tx, namespace, mid)?,
            None => BTreeMap::new(),
        };
        Ok(NamespaceSnapshot {
            trust_level,
            slot_notes,
            nodes,
            edges,
            vectors,
        })
    }

    #[cfg(test)]
    pub(crate) fn load_active_graph(
        &self,
        namespace: &str,
    ) -> DbResult<(Vec<GraphNode>, Vec<GraphEdge>)> {
        let conn = self.conn.lock();
        load_active_graph_tx(&conn, namespace)
    }

    pub(crate) fn find_similar_contents(
        &self,
        namespace: &str,
        content: &str,
    ) -> DbResult<Vec<String>> {
        let norm_new = normalize_content(content);
        if norm_new.chars().count() < 6 {
            return Ok(Vec::new());
        }
        let mut matcher = TokenJaccardMatcher::new(&norm_new);
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT content FROM memories
             WHERE namespace = ?1 AND status = 'usable' AND invalid_at IS NULL
             ORDER BY updated_at DESC LIMIT 50000",
        )?;
        let mut rows = stmt.query(params![namespace])?;
        let mut norm_old = String::new();
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let rec_content: String = row.get(0)?;
            normalize_content_into(&rec_content, &mut norm_old);
            if norm_new == norm_old
                || (norm_old.len() >= 12
                    && (norm_new.contains(norm_old.as_str())
                        || norm_old.contains(norm_new.as_str())))
                || matcher.score_if_at_least(&norm_old, 0.55).is_some()
            {
                out.push(rec_content);
            }
        }
        Ok(out)
    }

    // ─── Access Reinforcement & Decay Archiving ─────────────────────────

    /// Reinforces recalled memories' access counters & half-life without touching fields
    /// included in the frozen Prefix Cache fingerprint.
    pub(crate) fn record_access_reinforcement(
        &self,
        memory_ids: &[String],
        explicit: bool,
    ) -> DbResult<()> {
        if memory_ids.is_empty() {
            return Ok(());
        }
        let now = now_rfc3339();
        let boost = if explicit { 1.25_f64 } else { 1.08_f64 };
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE memories
                 SET access_count = access_count + 1,
                     last_accessed_at = ?1,
                     half_life_days = MIN(half_life_days * ?2, 365.0)
                 WHERE id = ?3 AND domain NOT IN ('health', 'constraint')",
            )?;
            for id in memory_ids {
                stmt.execute(params![now, boost, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Archives stale, low-activity non-safety episodic memories older than `max_age_days`,
    /// closing their graph edges and returning the affected namespaces for cache invalidation.
    pub(crate) fn run_decay_and_archive(&self, max_age_days: u64) -> DbResult<Vec<String>> {
        let now = Timestamp::now();
        let clamped_hours =
            i64::try_from(max_age_days.min(36_500).saturating_mul(24)).unwrap_or(36_500 * 24);
        let cutoff = now
            .checked_sub(jiff::Span::new().hours(clamped_hours))
            .unwrap_or(now);
        let cutoff_str = format_rfc3339(cutoff);
        let now_str = format_rfc3339(now);
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let targets: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, namespace FROM memories
                 WHERE kind = 'episodic'
                   AND status = 'usable'
                   AND invalid_at IS NULL
                   AND domain NOT IN ('health', 'constraint')
                   AND importance <= 5
                   AND access_count = 0
                   AND recorded_at < ?1",
            )?;
            stmt.query_map(params![cutoff_str], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if targets.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        let mut affected = HashSet::new();
        for (id, ns) in targets {
            tx.execute(
                "UPDATE memories SET status = 'archived', updated_at = ?1 WHERE id = ?2",
                params![now_str, id],
            )?;
            close_edges_for_memory_tx(&tx, &id, &now_str)?;
            affected.insert(ns);
        }
        tx.commit()?;
        Ok(affected.into_iter().collect())
    }

    // ─── Vectors (Isolated by model_id) ─────────────────────────────────

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn upsert_vector(
        &self,
        memory_id: &str,
        model_id: &str,
        vector: &[f32],
    ) -> DbResult<()> {
        let now = now_rfc3339();
        let blob = f32_slice_to_le_bytes(vector);
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "INSERT INTO memory_vectors(memory_id, model_id, dims, vector_blob, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(memory_id, model_id) DO UPDATE SET
                dims = excluded.dims,
                vector_blob = excluded.vector_blob,
                updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![memory_id, model_id, vector.len() as i64, blob, now])?;
        Ok(())
    }

    pub(crate) fn upsert_vectors_batch(
        &self,
        model_id: &str,
        pairs: &[(String, Vec<f32>)],
    ) -> DbResult<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO memory_vectors(memory_id, model_id, dims, vector_blob, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(memory_id, model_id) DO UPDATE SET
                    dims = excluded.dims,
                    vector_blob = excluded.vector_blob,
                    updated_at = excluded.updated_at",
            )?;
            let mut blob_buf = Vec::new();
            for (memory_id, vector) in pairs {
                write_f32_slice_le_bytes(vector, &mut blob_buf);
                stmt.execute(params![
                    memory_id,
                    model_id,
                    vector.len() as i64,
                    blob_buf.as_slice(),
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn load_vectors_for_namespace(
        &self,
        namespace: &str,
        model_id: &str,
    ) -> DbResult<BTreeMap<String, Vec<f32>>> {
        let conn = self.conn.lock();
        load_vectors_for_namespace_tx(&conn, namespace, model_id)
    }

    pub(crate) fn records_missing_vectors(
        &self,
        model_id: &str,
        limit: usize,
    ) -> DbResult<Vec<(String, String, String)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.namespace, m.content
             FROM memories m
             LEFT JOIN memory_vectors v ON v.memory_id = m.id AND v.model_id = ?1
             WHERE m.status = 'usable' AND m.invalid_at IS NULL AND v.memory_id IS NULL
             ORDER BY m.updated_at DESC
             LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![model_id, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn count_recallable_memories(&self) -> DbResult<usize> {
        let conn = self.conn.lock();
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE status = 'usable' AND invalid_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(total.max(0) as usize)
    }

    pub(crate) fn count_vector_coverage(&self, model_id: &str) -> DbResult<(usize, usize)> {
        let conn = self.conn.lock();
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE status = 'usable' AND invalid_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        let indexed: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM memories m
             INNER JOIN memory_vectors v ON v.memory_id = m.id AND v.model_id = ?1
             WHERE m.status = 'usable' AND m.invalid_at IS NULL",
            params![model_id],
            |r| r.get(0),
        )?;
        Ok((indexed as usize, total as usize))
    }

    // ─── Soul, Profile Snapshots, Memos ─────────────────────────────────

    pub(crate) fn get_soul(&self, namespace: &str) -> DbResult<Option<SoulDoc>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT namespace, revision, content, updated_by, updated_at FROM soul_docs WHERE \
             namespace = ?1",
            params![namespace],
            |row| {
                Ok(SoulDoc {
                    namespace: row.get(0)?,
                    revision: row.get::<_, i64>(1)? as u64,
                    content: row.get(2)?,
                    updated_by: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn update_soul(
        &self,
        namespace: &str,
        content: &str,
        updated_by: &str,
        expected_revision: Option<u64>,
    ) -> DbResult<SoulDoc> {
        self.ensure_namespace(namespace, updated_by, None, None)?;
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let current_rev: Option<u64> = tx
            .query_row(
                "SELECT revision FROM soul_docs WHERE namespace = ?1",
                params![namespace],
                |row| row.get::<_, i64>(0).map(|v| v as u64),
            )
            .optional()?;
        if let Some(expected) = expected_revision
            && current_rev.unwrap_or(0) != expected
        {
            return Err(MemoryDbError::InvalidInput(format!(
                "soul revision conflict: expected {expected}, current {}",
                current_rev.unwrap_or(0)
            )));
        }
        let next_rev = current_rev.unwrap_or(0) + 1;
        tx.execute(
            "INSERT INTO soul_docs(namespace, revision, content, updated_by, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(namespace) DO UPDATE SET
                revision = excluded.revision,
                content = excluded.content,
                updated_by = excluded.updated_by,
                updated_at = excluded.updated_at",
            params![namespace, next_rev as i64, content.trim(), updated_by, now],
        )?;
        tx.commit()?;
        Ok(SoulDoc {
            namespace: namespace.to_owned(),
            revision: next_rev,
            content: content.trim().to_owned(),
            updated_by: updated_by.to_owned(),
            updated_at: now,
        })
    }

    pub(crate) fn save_profile_snapshot(
        &self,
        namespace: &str,
        fingerprint: &str,
        structured_json: &str,
        rendered_prompt: &str,
        reason: &str,
    ) -> DbResult<ProfileSnapshot> {
        self.ensure_namespace(namespace, EXTENSION_ID, None, None)?;
        let now = now_rfc3339();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let latest_version: u64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM profile_snapshots WHERE namespace = ?1",
            params![namespace],
            |row| row.get::<_, i64>(0).map(|v| v as u64),
        )?;
        let next_version = latest_version + 1;
        let id = format!("prof_{}", Uuid::new_v4());
        tx.execute(
            "INSERT INTO profile_snapshots(id, namespace, version, fingerprint, structured_json, \
             rendered_prompt, reason, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                namespace,
                next_version as i64,
                fingerprint,
                structured_json,
                rendered_prompt,
                reason,
                now
            ],
        )?;
        tx.execute(
            "DELETE FROM profile_snapshots WHERE namespace = ?1 AND version NOT IN (
                SELECT version FROM profile_snapshots WHERE namespace = ?1 ORDER BY version DESC \
             LIMIT ?2
             )",
            params![namespace, MAX_PROFILE_SNAPSHOTS],
        )?;
        tx.commit()?;
        Ok(ProfileSnapshot {
            id,
            namespace: namespace.to_owned(),
            version: next_version,
            fingerprint: fingerprint.to_owned(),
            structured_json: structured_json.to_owned(),
            rendered_prompt: rendered_prompt.to_owned(),
            reason: reason.to_owned(),
            created_at: now,
        })
    }

    pub(crate) fn latest_profile_snapshot(
        &self,
        namespace: &str,
    ) -> DbResult<Option<ProfileSnapshot>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT id, namespace, version, fingerprint, structured_json, rendered_prompt, \
             reason, created_at
             FROM profile_snapshots WHERE namespace = ?1 ORDER BY version DESC LIMIT 1",
            params![namespace],
            |row| {
                Ok(ProfileSnapshot {
                    id: row.get(0)?,
                    namespace: row.get(1)?,
                    version: row.get::<_, i64>(2)? as u64,
                    fingerprint: row.get(3)?,
                    structured_json: row.get(4)?,
                    rendered_prompt: row.get(5)?,
                    reason: row.get(6)?,
                    created_at: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn list_profile_snapshots(&self, namespace: &str) -> DbResult<Vec<ProfileSnapshot>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, namespace, version, fingerprint, structured_json, rendered_prompt, \
             reason, created_at
             FROM profile_snapshots WHERE namespace = ?1 ORDER BY version DESC LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![namespace, MAX_PROFILE_SNAPSHOTS], |row| {
                Ok(ProfileSnapshot {
                    id: row.get(0)?,
                    namespace: row.get(1)?,
                    version: row.get::<_, i64>(2)? as u64,
                    fingerprint: row.get(3)?,
                    structured_json: row.get(4)?,
                    rendered_prompt: row.get(5)?,
                    reason: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn rollback_profile_snapshot(
        &self,
        namespace: &str,
        target_version: u64,
    ) -> DbResult<ProfileSnapshot> {
        let snapshots = self.list_profile_snapshots(namespace)?;
        let target = snapshots
            .into_iter()
            .find(|s| s.version == target_version)
            .ok_or_else(|| {
                MemoryDbError::NotFound(format!(
                    "profile snapshot v{target_version} in '{namespace}'"
                ))
            })?;
        self.save_profile_snapshot(
            namespace,
            &target.fingerprint,
            &target.structured_json,
            &target.rendered_prompt,
            &format!("rollback_to_v{target_version}"),
        )
    }

    pub(crate) fn upsert_memo(&self, input: UpsertMemoInput<'_>) -> DbResult<MemoItem> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(MemoryDbError::InvalidInput(
                "memo title cannot be empty".to_owned(),
            ));
        }
        self.ensure_namespace(input.namespace, EXTENSION_ID, None, None)?;
        let now = now_rfc3339();
        let priority = input.priority.clamp(1, 10);
        let conn = self.conn.lock();
        if let Some(existing_id) = input.id {
            let updated = conn.execute(
                "UPDATE memos SET title = ?1, detail = ?2, priority = ?3, due_at = ?4, updated_at \
                 = ?5
                 WHERE id = ?6 AND namespace = ?7",
                params![
                    title,
                    input.detail.trim(),
                    i64::from(priority),
                    input.due_at,
                    now,
                    existing_id,
                    input.namespace
                ],
            )?;
            if updated == 0 {
                return Err(MemoryDbError::NotFound(format!(
                    "memo '{existing_id}' in '{}'",
                    input.namespace
                )));
            }
            return query_memo(&conn, existing_id)?
                .ok_or_else(|| MemoryDbError::NotFound(existing_id.to_owned()));
        }
        let memo_id = format!("memo_{}", Uuid::new_v4());
        conn.execute(
            "INSERT INTO memos(id, namespace, title, detail, status, priority, due_at,
                source_session_id, source_seq_from, source_seq_to, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, 'open', ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                memo_id,
                input.namespace,
                title,
                input.detail.trim(),
                i64::from(priority),
                input.due_at,
                input.raw_ref.map(|r| r.session_id.as_str()),
                input.raw_ref.map(|r| r.seq_from as i64),
                input.raw_ref.map(|r| r.seq_to as i64),
                now
            ],
        )?;
        query_memo(&conn, &memo_id)?.ok_or_else(|| MemoryDbError::NotFound(memo_id))
    }

    pub(crate) fn list_memos(
        &self,
        namespace: &str,
        status: Option<MemoStatus>,
        limit: usize,
    ) -> DbResult<Vec<MemoItem>> {
        let conn = self.conn.lock();
        let out = if let Some(st) = status {
            let mut stmt = conn.prepare(
                "SELECT id, namespace, title, detail, status, priority, due_at,
                        source_session_id, source_seq_from, source_seq_to, created_at, updated_at
                 FROM memos WHERE namespace = ?1 AND status = ?2
                 ORDER BY priority DESC, COALESCE(due_at, '9999') ASC, updated_at DESC LIMIT ?3",
            )?;
            stmt.query_map(params![namespace, st.as_str(), limit as i64], map_memo_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, namespace, title, detail, status, priority, due_at,
                        source_session_id, source_seq_from, source_seq_to, created_at, updated_at
                 FROM memos WHERE namespace = ?1
                 ORDER BY CASE status WHEN 'open' THEN 0 WHEN 'snoozed' THEN 1 ELSE 2 END,
                          priority DESC, updated_at DESC LIMIT ?2",
            )?;
            stmt.query_map(params![namespace, limit as i64], map_memo_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(out)
    }

    pub(crate) fn set_memo_status(
        &self,
        namespace: &str,
        id: &str,
        status: MemoStatus,
    ) -> DbResult<MemoItem> {
        let now = now_rfc3339();
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE memos SET status = ?1, updated_at = ?2 WHERE id = ?3 AND namespace = ?4",
            params![status.as_str(), now, id, namespace],
        )?;
        if changed == 0 {
            return Err(MemoryDbError::NotFound(format!(
                "memo '{id}' in '{namespace}'"
            )));
        }
        query_memo(&conn, id)?.ok_or_else(|| MemoryDbError::NotFound(id.to_owned()))
    }

    // ─── Consolidation Cursors & Same-Turn Suppression ──────────────────

    pub(crate) fn get_cursor(&self, session_id: &str, namespace: &str) -> DbResult<u64> {
        let conn = self.conn.lock();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT last_consolidated_seq FROM consolidation_cursors
                 WHERE session_id = ?1 AND namespace = ?2",
                params![session_id, namespace],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq.unwrap_or(0).max(0) as u64)
    }

    pub(crate) fn advance_cursor(
        &self,
        session_id: &str,
        namespace: &str,
        new_seq: u64,
    ) -> DbResult<()> {
        self.ensure_namespace(namespace, EXTENSION_ID, None, None)?;
        let now = now_rfc3339();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO consolidation_cursors(session_id, namespace, last_consolidated_seq, \
             last_consolidated_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(session_id, namespace) DO UPDATE SET
                last_consolidated_seq = MAX(consolidation_cursors.last_consolidated_seq, \
             excluded.last_consolidated_seq),
                last_consolidated_at = excluded.last_consolidated_at",
            params![session_id, namespace, new_seq as i64, now],
        )?;
        Ok(())
    }

    pub(crate) fn record_suppressed_turn(
        &self,
        session_id: &str,
        seq_from: u64,
        seq_to: u64,
        reason: &str,
    ) -> DbResult<()> {
        let now = now_rfc3339();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO suppressed_turns(session_id, seq_from, seq_to, reason, \
             created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![session_id, seq_from as i64, seq_to as i64, reason, now],
        )?;
        Ok(())
    }

    pub(crate) fn suppressed_ranges(&self, session_id: &str) -> DbResult<Vec<(u64, u64)>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT seq_from, seq_to FROM suppressed_turns WHERE session_id = ?1")?;
        Ok(stmt
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Removes per-session runtime state when a session is permanently deleted.
    ///
    /// Long-term memories and memos extracted from the session are intentionally preserved.
    pub(crate) fn delete_session_state(&self, session_id: &str) -> DbResult<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM session_bindings WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM consolidation_cursors WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM suppressed_turns WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ─── Stats & Exports ────────────────────────────────────────────────

    pub(crate) fn overview_stats(&self) -> DbResult<serde_json::Value> {
        let conn = self.conn.lock();
        let mut ns_counts = BTreeMap::<String, BTreeMap<String, usize>>::new();
        let mut stmt = conn.prepare(
            "SELECT namespace, status, COUNT(*) FROM memories WHERE invalid_at IS NULL OR status \
             = 'deleted'
             GROUP BY namespace, status",
        )?;
        for row in stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? as usize,
            ))
        })? {
            let (ns, st, cnt) = row?;
            ns_counts.entry(ns).or_default().insert(st, cnt);
        }
        let active_nodes: i64 =
            conn.query_row("SELECT COUNT(*) FROM graph_nodes", [], |r| r.get(0))?;
        let active_edges: i64 = conn.query_row(
            "SELECT COUNT(*) FROM graph_edges WHERE invalid_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        let open_memos: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memos WHERE status = 'open'",
            [],
            |r| r.get(0),
        )?;
        Ok(serde_json::json!({
            "namespaces": ns_counts,
            "graphNodes": active_nodes,
            "graphEdges": active_edges,
            "openMemos": open_memos,
        }))
    }

    pub(crate) fn export_markdown(&self, namespace: Option<&str>) -> DbResult<String> {
        let namespaces: Vec<String> = match namespace {
            Some(ns) => vec![ns.to_owned()],
            None => self
                .list_namespaces()?
                .into_iter()
                .map(|n| n.namespace)
                .collect(),
        };
        let mut out = String::from("# AstrCode Memory Export\n");
        for ns in namespaces {
            out.push_str(&format!("\n## Namespace: {ns}\n"));
            if let Some(soul) = self.get_soul(&ns)?
                && !soul.content.is_empty()
            {
                out.push_str("\n### Soul\n");
                out.push_str(&soul.content);
                out.push('\n');
            }
            let records = self.load_recallable_memories(&ns)?;
            if !records.is_empty() {
                out.push_str("\n### Memories\n");
                for r in records {
                    let key_suffix = r
                        .memory_key
                        .as_deref()
                        .map(|k| format!(" (`{k}`)"))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "- [{}|{}]{} {}\n",
                        r.kind.as_str(),
                        r.domain.as_str(),
                        key_suffix,
                        r.content
                    ));
                }
            }
            let memos = self.list_memos(&ns, Some(MemoStatus::Open), 100)?;
            if !memos.is_empty() {
                out.push_str("\n### Open Memos\n");
                for m in memos {
                    out.push_str(&format!("- [p{}] {}", m.priority, m.title));
                    if let Some(due) = m.due_at {
                        out.push_str(&format!(" (due: {due})"));
                    }
                    out.push('\n');
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn write_markdown_view(&self, namespace: &str) -> DbResult<()> {
        validate_namespace(namespace).map_err(MemoryDbError::InvalidInput)?;
        let md = self.export_markdown(Some(namespace))?;
        let target = if namespace == OWNER_NAMESPACE {
            self.root_dir.join("MEMORY.md")
        } else if let Some(key) = namespace.strip_prefix("project:") {
            let dir = self.root_dir.join("projects").join(key);
            std::fs::create_dir_all(&dir)?;
            dir.join("MEMORY.md")
        } else {
            let dir = self.root_dir.join("exports");
            std::fs::create_dir_all(&dir)?;
            dir.join(format!("{}.md", namespace.replace(':', "_")))
        };
        hostpaths::write_file_atomic(&target, &md)?;
        Ok(())
    }

    pub(crate) fn export_jsonl(&self, namespace: Option<&str>) -> DbResult<String> {
        let namespaces: Vec<String> = match namespace {
            Some(ns) => vec![ns.to_owned()],
            None => self
                .list_namespaces()?
                .into_iter()
                .map(|n| n.namespace)
                .collect(),
        };
        let mut lines = Vec::new();
        for ns in namespaces {
            let records = self.list_memories(&ns, None, None, true, 50_000)?;
            for rec in records {
                lines.push(serde_json::to_string(&rec)?);
            }
        }
        Ok(lines.join("\n"))
    }
}

// ─── Internal Transaction Helpers ───────────────────────────────────────

fn now_rfc3339() -> String {
    format_rfc3339(Timestamp::now())
}

pub(crate) fn char_prefix(s: &str, max_chars: usize) -> &str {
    let max_bytes = s
        .char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(index, _)| index);
    &s[..max_bytes]
}

fn sanitize_memory_content(content: &str) -> String {
    content
        .replace('\r', "")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn sha256_hex(input: &str) -> String {
    astrcode_extension_sdk::types::encode_lower_hex(&Sha256::digest(input.as_bytes()))
}

fn content_fingerprint(namespace: &str, subject_id: &str, content: &str) -> String {
    sha256_hex(&format!(
        "{namespace}\0{subject_id}\0{}",
        normalize_content(content)
    ))
}

fn evidence_from_raw(raw_ref: Option<&RawRef>, today: &str) -> EvidenceRef {
    match raw_ref {
        Some(r) => EvidenceRef {
            session_id: r.session_id.clone(),
            seq_from: r.seq_from,
            seq_to: r.seq_to,
            date: today.to_owned(),
        },
        None => EvidenceRef {
            session_id: "manual".to_owned(),
            seq_from: 0,
            seq_to: 0,
            date: today.to_owned(),
        },
    }
}

fn is_independent_evidence(existing: &[EvidenceRef], incoming: &EvidenceRef) -> bool {
    !existing.iter().any(|e| {
        (e.session_id == incoming.session_id && incoming.session_id != "manual")
            || (e.date == incoming.date && e.session_id == incoming.session_id)
    })
}

fn advance_evidence(
    existing: &MemoryRecord,
    raw_ref: Option<&RawRef>,
    today: &str,
) -> (Vec<EvidenceRef>, u32) {
    let mut refs = existing.evidence_refs.clone();
    let new_ref = evidence_from_raw(raw_ref, today);
    let independent = is_independent_evidence(&refs, &new_ref);
    let new_count = if independent {
        refs.push(new_ref);
        existing.evidence_count + 1
    } else {
        existing.evidence_count
    };
    (refs, new_count)
}

fn reinforce_or_promote_existing(
    tx: &Transaction<'_>,
    existing: &MemoryRecord,
    raw_ref: Option<&RawRef>,
    today: &str,
    now: &str,
    explicit_confirm: bool,
) -> DbResult<UpsertMemoryOutcome> {
    let (refs, new_count) = advance_evidence(existing, raw_ref, today);
    let mut new_status = existing.status;
    let mut action = "unchanged".to_owned();
    if existing.status == MemoryStatus::Pending && (explicit_confirm || new_count >= 2) {
        new_status = MemoryStatus::Usable;
        action = "promoted".to_owned();
    }
    let refs_json = serde_json::to_string(&refs)?;
    tx.execute(
        "UPDATE memories SET status = ?1, evidence_count = ?2, evidence_refs = ?3, updated_at = \
         ?4 WHERE id = ?5",
        params![new_status.as_str(), new_count, refs_json, now, existing.id],
    )?;
    if existing.status != MemoryStatus::Usable && new_status == MemoryStatus::Usable {
        tx.execute(
            "UPDATE graph_edges SET invalid_at = NULL WHERE source_memory_id = ?1",
            params![existing.id],
        )?;
    }
    Ok(UpsertMemoryOutcome {
        id: existing.id.clone(),
        action,
        status: new_status,
        previous_id: None,
    })
}

fn ensure_namespace_tx(
    conn: &Connection,
    namespace: &str,
    owner_extension: &str,
    display_name: Option<&str>,
    trust_override: Option<TrustLevel>,
) -> DbResult<(NamespaceInfo, bool)> {
    let kind = validate_namespace(namespace).map_err(MemoryDbError::InvalidInput)?;
    if kind == NamespaceKind::Group && trust_override == Some(TrustLevel::Trusted) {
        return Err(MemoryDbError::InvalidInput(
            "group namespaces cannot be marked trusted".to_owned(),
        ));
    }
    let now = now_rfc3339();

    if let Some(existing) = query_namespace(conn, namespace)? {
        if let Some(name) = display_name
            && !name.trim().is_empty()
            && existing.display_name != name.trim()
        {
            conn.execute(
                "UPDATE namespaces SET display_name = ?1, updated_at = ?2 WHERE namespace = ?3",
                params![name.trim(), now, namespace],
            )?;
            let updated = query_namespace(conn, namespace)?
                .ok_or_else(|| MemoryDbError::NotFound(namespace.to_owned()))?;
            return Ok((updated, false));
        }
        return Ok((existing, false));
    }

    let trust = trust_override.unwrap_or_else(|| kind.default_trust());
    let display = display_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(namespace);

    conn.execute(
        "INSERT INTO namespaces(namespace, kind, owner_extension, display_name, trust_level, \
         created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            namespace,
            kind.as_str(),
            owner_extension,
            display,
            trust.as_str(),
            now
        ],
    )?;
    let created = query_namespace(conn, namespace)?
        .ok_or_else(|| MemoryDbError::NotFound(namespace.to_owned()))?;
    Ok((created, true))
}

fn namespace_trust_tx(conn: &Connection, namespace: &str) -> DbResult<TrustLevel> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT trust_level FROM namespaces WHERE namespace = ?1",
            params![namespace],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(s) => TrustLevel::parse(&s).ok_or_else(|| {
            MemoryDbError::CorruptData(format!("invalid trust_level '{s}' for {namespace}"))
        }),
        None => validate_namespace(namespace)
            .map(NamespaceKind::default_trust)
            .map_err(MemoryDbError::InvalidInput),
    }
}

fn load_active_graph_tx(
    conn: &Connection,
    namespace: &str,
) -> DbResult<(Vec<GraphNode>, Vec<GraphEdge>)> {
    let mut node_stmt = conn.prepare(
        "SELECT id, norm_name, subject_id
         FROM graph_nodes WHERE namespace = ?1",
    )?;
    let nodes = node_stmt
        .query_map(params![namespace], |row| {
            Ok(GraphNode {
                id: row.get(0)?,
                norm_name: row.get(1)?,
                subject_id: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut edge_stmt = conn.prepare(
        "SELECT e.source_node_id, e.target_node_id, e.weight, e.confidence, e.source_memory_id, \
         e.invalid_at
         FROM graph_edges e
         INNER JOIN memories m ON m.id = e.source_memory_id
         WHERE e.namespace = ?1 AND e.invalid_at IS NULL
           AND m.status = 'usable' AND m.invalid_at IS NULL",
    )?;
    let edges = edge_stmt
        .query_map(params![namespace], |row| {
            Ok(GraphEdge {
                source_node_id: row.get(0)?,
                target_node_id: row.get(1)?,
                weight: row.get::<_, f64>(2)? as f32,
                confidence: row.get::<_, f64>(3)? as f32,
                source_memory_id: row.get(4)?,
                invalid_at: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((nodes, edges))
}

fn load_vectors_for_namespace_tx(
    conn: &Connection,
    namespace: &str,
    model_id: &str,
) -> DbResult<BTreeMap<String, Vec<f32>>> {
    let mut stmt = conn.prepare_cached(
        "SELECT v.memory_id, v.dims, v.vector_blob
         FROM memory_vectors v
         INNER JOIN memories m ON m.id = v.memory_id
         WHERE m.namespace = ?1 AND m.status = 'usable' AND m.invalid_at IS NULL
           AND v.model_id = ?2",
    )?;
    let mut out = BTreeMap::new();
    let mut rows = stmt.query(params![namespace, model_id])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let dims = row.get::<_, i64>(1)? as usize;
        let blob = row.get_ref(2)?.as_blob().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
        if let Some(vec) = le_bytes_to_f32_vec(blob, dims) {
            out.insert(id, vec);
        }
    }
    Ok(out)
}

fn is_fingerprint_rejected(
    tx: &Transaction<'_>,
    namespace: &str,
    subject_id: &str,
    content_fp: &str,
    memory_key: Option<&str>,
) -> DbResult<bool> {
    let mut stmt = tx.prepare(
        "SELECT memory_key, rejected_fingerprints FROM memories
         WHERE namespace = ?1 AND subject_id = ?2 AND status = 'rejected'",
    )?;
    for row in stmt.query_map(params![namespace, subject_id], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
    })? {
        let (key_opt, fps_raw) = row?;
        if let Some(mk) = memory_key
            && key_opt.as_deref() == Some(mk)
        {
            return Ok(true);
        }
        let fps: Vec<String> = serde_json::from_str(&fps_raw)?;
        if fps.iter().any(|fp| fp == content_fp) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn invalidate_memory_tx(tx: &Transaction<'_>, memory_id: &str, now: &str) -> DbResult<()> {
    tx.execute(
        "UPDATE memories SET invalid_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![now, memory_id],
    )?;
    close_edges_for_memory_tx(tx, memory_id, now)?;
    Ok(())
}

fn close_edges_for_memory_tx(tx: &Transaction<'_>, memory_id: &str, now: &str) -> DbResult<()> {
    tx.execute(
        "UPDATE graph_edges SET invalid_at = ?1 WHERE source_memory_id = ?2 AND invalid_at IS NULL",
        params![now, memory_id],
    )?;
    Ok(())
}

fn merge_entities(content: &str, memory_key: Option<&str>, explicit: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for e in explicit {
        let norm = normalize_entity_name(e);
        if norm.chars().count() >= 2 && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    for e in extract_deterministic_entities(content, memory_key) {
        if seen.insert(e.clone()) {
            out.push(e);
        }
    }
    out.truncate(16);
    out
}

/// Computes canonical node ID:
/// - Self-referential person nodes bind `(namespace, subject_id)` to isolate owner/users.
/// - Third-party persons and all other entities share a single namespace-wide entity space so
///   multi-hop links across notes never fracture by type or speaker namespace.
fn canonical_node_id(
    namespace: &str,
    norm_name: &str,
    subject_id: &str,
) -> (String, Option<String>) {
    if is_self_reference(norm_name, subject_id) {
        let key = sha256_hex(&format!("{namespace}\0self\0{subject_id}"));
        (format!("nd_{}", &key[..20]), Some(subject_id.to_owned()))
    } else {
        let key = sha256_hex(&format!("{namespace}\0entity\0{norm_name}"));
        (format!("nd_{}", &key[..20]), None)
    }
}

fn upsert_graph_node_tx(
    tx: &Transaction<'_>,
    namespace: &str,
    raw_name: &str,
    node_type: NodeType,
    subject_id: &str,
    now: &str,
) -> DbResult<Option<String>> {
    let norm = normalize_entity_name(raw_name);
    if norm.chars().count() < 2 {
        return Ok(None);
    }
    let (node_id, bound_subject) = canonical_node_id(namespace, &norm, subject_id);
    let existing_type: Option<String> = tx
        .query_row(
            "SELECT node_type FROM graph_nodes WHERE id = ?1",
            params![node_id],
            |row| row.get(0),
        )
        .optional()?;
    match existing_type {
        Some(old_raw) => {
            let old = NodeType::parse(&old_raw);
            if node_type.specificity() > old.specificity() {
                tx.execute(
                    "UPDATE graph_nodes SET node_type = ?1, updated_at = ?2 WHERE id = ?3",
                    params![node_type.as_str(), now, node_id],
                )?;
            }
        },
        None => {
            tx.execute(
                "INSERT INTO graph_nodes(id, namespace, node_type, name, norm_name, subject_id, \
                 updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    node_id,
                    namespace,
                    node_type.as_str(),
                    raw_name.trim(),
                    norm,
                    bound_subject,
                    now
                ],
            )?;
        },
    }
    Ok(Some(node_id))
}

struct GraphProjectionInput<'a> {
    memory_id: &'a str,
    namespace: &'a str,
    subject_id: &'a str,
    importance: u8,
    entities: &'a [String],
    triples: &'a [crate::model::TripleInput],
    now: &'a str,
}

fn project_graph_for_memory_tx(
    tx: &Transaction<'_>,
    input: GraphProjectionInput<'_>,
) -> DbResult<()> {
    let GraphProjectionInput {
        memory_id,
        namespace,
        subject_id,
        importance,
        entities,
        triples,
        now,
    } = input;
    let salience = (f32::from(importance) / 10.0).clamp(0.2, 1.0);

    let insert_edge = |tx: &Transaction<'_>,
                       src: &str,
                       dst: &str,
                       relation: &str,
                       kind: EdgeKind,
                       confidence: f32|
     -> DbResult<()> {
        if src == dst {
            return Ok(());
        }
        let weight = kind.weight_coeff() * salience;
        let eid = format!("ed_{}", Uuid::new_v4());
        tx.execute(
            "INSERT INTO graph_edges(
                id, namespace, source_node_id, target_node_id, relation, edge_kind,
                weight, confidence, source_memory_id, valid_from, invalid_at, recorded_at
            ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?10)",
            params![
                eid,
                namespace,
                src,
                dst,
                relation,
                kind.as_str(),
                f64::from(weight),
                f64::from(confidence.clamp(0.1, 1.0)),
                memory_id,
                now
            ],
        )?;
        Ok(())
    };

    // 1. Explicit relation triples (1.0 * salience).
    for triple in triples {
        let src_type = triple
            .source_type
            .as_deref()
            .map(NodeType::parse)
            .unwrap_or(NodeType::Entity);
        let dst_type = triple
            .target_type
            .as_deref()
            .map(NodeType::parse)
            .unwrap_or(NodeType::Entity);
        let rel = normalize_entity_name(&triple.relation);
        if rel.is_empty() {
            continue;
        }
        if let (Some(src_id), Some(dst_id)) = (
            upsert_graph_node_tx(tx, namespace, &triple.source, src_type, subject_id, now)?,
            upsert_graph_node_tx(tx, namespace, &triple.target, dst_type, subject_id, now)?,
        ) {
            insert_edge(
                tx,
                &src_id,
                &dst_id,
                &rel,
                EdgeKind::Explicit,
                triple.confidence,
            )?;
            insert_edge(
                tx,
                &dst_id,
                &src_id,
                &rel,
                EdgeKind::Explicit,
                triple.confidence,
            )?;
        }
    }

    // 2. Anchor edges from subject to entities (0.85 * salience).
    let anchor_id =
        upsert_graph_node_tx(tx, namespace, subject_id, NodeType::Person, subject_id, now)?;
    let mut entity_node_ids = Vec::new();
    for entity in entities {
        let norm = normalize_entity_name(entity);
        if is_generic_graph_term(&norm) || is_self_reference(&norm, subject_id) {
            continue;
        }
        let ntype = if entity.contains('/') || entity.contains('_') || entity.contains('.') {
            NodeType::CodeSymbol
        } else {
            NodeType::Entity
        };
        if let Some(nid) = upsert_graph_node_tx(tx, namespace, entity, ntype, subject_id, now)? {
            if let Some(ref anchor) = anchor_id {
                insert_edge(tx, anchor, &nid, "mentions", EdgeKind::Anchor, 1.0)?;
            }
            if !entity_node_ids.contains(&nid) {
                entity_node_ids.push(nid);
            }
        }
    }

    // 3. Pairwise co-occurrence edges among 2..=5 entities (0.35 * salience) to bypass hub anchor.
    let co_limit = entity_node_ids.len().min(5);
    if co_limit >= 2 {
        for i in 0..co_limit {
            for j in (i + 1)..co_limit {
                insert_edge(
                    tx,
                    &entity_node_ids[i],
                    &entity_node_ids[j],
                    "co_occurs",
                    EdgeKind::CoOccurs,
                    1.0,
                )?;
                insert_edge(
                    tx,
                    &entity_node_ids[j],
                    &entity_node_ids[i],
                    "co_occurs",
                    EdgeKind::CoOccurs,
                    1.0,
                )?;
            }
        }
    }

    Ok(())
}

fn find_active_by_slot(
    conn: &Connection,
    namespace: &str,
    subject_id: &str,
    memory_key: &str,
) -> DbResult<Option<MemoryRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_SELECT_COLS} FROM memories
         WHERE namespace = ?1 AND subject_id = ?2 AND memory_key = ?3
           AND kind = 'semantic' AND invalid_at IS NULL AND status IN ('usable', 'pending', \
         'paused')
         ORDER BY updated_at DESC LIMIT 1"
    ))?;
    let mut rows = stmt.query(params![namespace, subject_id, memory_key])?;
    if let Some(row) = rows.next()? {
        Ok(Some(map_memory_row(row)?))
    } else {
        Ok(None)
    }
}

fn find_by_substring_tx(
    conn: &Connection,
    namespace: &str,
    pattern: &str,
) -> DbResult<Option<MemoryRecord>> {
    let pat_lower = pattern.trim().to_lowercase();
    let pat_norm = normalize_content(pattern);
    if pat_lower.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id, content FROM memories
         WHERE namespace = ?1 AND invalid_at IS NULL AND status IN ('usable', 'pending', 'paused')
         ORDER BY recorded_at DESC, id ASC LIMIT 2000",
    )?;
    let mut rows = stmt.query(params![namespace])?;
    let mut norm_buf = String::new();
    let mut matched_id: Option<String> = None;
    while let Some(row) = rows.next()? {
        let content: String = row.get(1)?;
        let matches = content.to_lowercase().contains(&pat_lower) || {
            normalize_content_into(&content, &mut norm_buf);
            norm_buf.contains(&pat_norm)
        };
        if matches {
            matched_id = Some(row.get(0)?);
            break;
        }
    }
    drop(rows);
    drop(stmt);
    match matched_id {
        Some(id) => get_memory_tx(conn, &id),
        None => Ok(None),
    }
}

fn find_similar_active_tx(
    conn: &Connection,
    namespace: &str,
    subject_id: &str,
    kind: MemoryKind,
    content: &str,
    content_fp: &str,
) -> DbResult<Option<MemoryRecord>> {
    let norm_new = normalize_content(content);
    if norm_new.chars().count() < 6 {
        return Ok(None);
    }

    // O(log n) indexed exact-fingerprint fast path before scanning candidates.
    let exact_id: Option<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, content FROM memories
             WHERE namespace = ?1 AND subject_id = ?2 AND kind = ?3 AND content_fingerprint = ?4
               AND invalid_at IS NULL AND status IN ('usable', 'pending')
             ORDER BY recorded_at DESC, id ASC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![namespace, subject_id, kind.as_str(), content_fp])?;
        if let Some(row) = rows.next()? {
            let candidate_content: String = row.get(1)?;
            if normalize_content(&candidate_content) == norm_new {
                Some(row.get(0)?)
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(id) = exact_id {
        return get_memory_tx(conn, &id);
    }

    let mut matcher = TokenJaccardMatcher::new(&norm_new);
    let mut norm_old = String::new();
    let best_id: Option<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, content FROM memories
             WHERE namespace = ?1 AND subject_id = ?2 AND kind = ?3
               AND invalid_at IS NULL AND status IN ('usable', 'pending')
             ORDER BY recorded_at DESC, id ASC LIMIT 2000",
        )?;
        let mut rows = stmt.query(params![namespace, subject_id, kind.as_str()])?;
        let mut best: Option<(f32, String)> = None;
        while let Some(row) = rows.next()? {
            let candidate_content: String = row.get(1)?;
            normalize_content_into(&candidate_content, &mut norm_old);
            if norm_new == norm_old {
                best = Some((1.0, row.get(0)?));
                break;
            }
            let min_needed = best.as_ref().map_or(0.58_f32, |(s, _)| *s);
            let score = if norm_old.len() >= 12
                && (norm_new.contains(norm_old.as_str()) || norm_old.contains(norm_new.as_str()))
            {
                0.8_f32
            } else if let Some(jaccard) = matcher.score_if_at_least(&norm_old, min_needed) {
                jaccard
            } else {
                continue;
            };
            if score >= 0.58 && best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, row.get(0)?));
            }
        }
        best.map(|(_, id)| id)
    };
    match best_id {
        Some(id) => get_memory_tx(conn, &id),
        None => Ok(None),
    }
}

fn get_memory_tx(conn: &Connection, id: &str) -> DbResult<Option<MemoryRecord>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {MEMORY_SELECT_COLS} FROM memories WHERE id = ?1"
    ))?;
    let mut rows = stmt.query(params![id])?;
    if let Some(row) = rows.next()? {
        Ok(Some(map_memory_row(row)?))
    } else {
        Ok(None)
    }
}

fn list_memories_tx(
    conn: &Connection,
    namespace: &str,
    kind: Option<MemoryKind>,
    status: Option<MemoryStatus>,
    include_invalid: bool,
    limit: usize,
) -> DbResult<Vec<MemoryRecord>> {
    let mut sql = format!("SELECT {MEMORY_SELECT_COLS} FROM memories WHERE namespace = ?1");
    if kind.is_some() {
        sql.push_str(" AND kind = ?2");
    }
    if status.is_some() {
        sql.push_str(" AND status = ?3");
    }
    let effective_include_invalid =
        include_invalid || matches!(status, Some(MemoryStatus::Rejected | MemoryStatus::Deleted));
    if !effective_include_invalid {
        sql.push_str(" AND invalid_at IS NULL");
    }
    sql.push_str(" ORDER BY recorded_at DESC, id ASC LIMIT ?4");

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![
        namespace,
        kind.map(MemoryKind::as_str).unwrap_or(""),
        status.map(MemoryStatus::as_str).unwrap_or(""),
        limit as i64
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map_memory_row(row)?);
    }
    Ok(out)
}

const MEMORY_SELECT_COLS: &str = "\
    id, namespace, kind, domain, subject_id, actor_id, memory_key, content,
    importance, confidence, source, status, evidence_count, evidence_refs,
    rejected_fingerprints, valid_from, invalid_at, occurred_at, recorded_at, updated_at,
    last_accessed_at, access_count, half_life_days,
    source_session_id, source_seq_from, source_seq_to, entities_json";

fn map_memory_row(row: &rusqlite::Row<'_>) -> DbResult<MemoryRecord> {
    let kind_raw: String = row.get(2)?;
    let kind = MemoryKind::parse(&kind_raw)
        .ok_or_else(|| MemoryDbError::CorruptData(format!("invalid memory kind '{kind_raw}'")))?;
    let domain_raw: String = row.get(3)?;
    let domain = MemoryDomain::parse_stored(&domain_raw).ok_or_else(|| {
        MemoryDbError::CorruptData(format!("invalid memory domain '{domain_raw}'"))
    })?;
    let source_raw: String = row.get(10)?;
    let source = MemorySource::parse_stored(&source_raw).ok_or_else(|| {
        MemoryDbError::CorruptData(format!("invalid memory source '{source_raw}'"))
    })?;
    let status_raw: String = row.get(11)?;
    let status = MemoryStatus::parse(&status_raw).ok_or_else(|| {
        MemoryDbError::CorruptData(format!("invalid memory status '{status_raw}'"))
    })?;
    let evidence_raw: String = row.get(13)?;
    let evidence_refs: Vec<EvidenceRef> = serde_json::from_str(&evidence_raw)?;
    let rejected_raw: String = row.get(14)?;
    let rejected_fingerprints: Vec<String> = serde_json::from_str(&rejected_raw)?;
    let entities_raw: String = row.get(26)?;
    let entities: Vec<String> = serde_json::from_str(&entities_raw)?;

    let raw_ref = extract_raw_ref(row, 23, 24, 25)?;

    Ok(MemoryRecord {
        id: row.get(0)?,
        namespace: row.get(1)?,
        kind,
        domain,
        subject_id: row.get(4)?,
        actor_id: row.get(5)?,
        memory_key: row.get(6)?,
        content: row.get(7)?,
        importance: row.get::<_, i64>(8)?.clamp(1, 10) as u8,
        confidence: row.get::<_, f64>(9)? as f32,
        source,
        status,
        evidence_count: row.get::<_, i64>(12)?.max(0) as u32,
        evidence_refs,
        rejected_fingerprints,
        valid_from: row.get(15)?,
        invalid_at: row.get(16)?,
        occurred_at: row.get(17)?,
        recorded_at: row.get(18)?,
        updated_at: row.get(19)?,
        last_accessed_at: row.get(20)?,
        access_count: row.get::<_, i64>(21)?.max(0) as u32,
        half_life_days: row.get::<_, f64>(22)? as f32,
        raw_ref,
        entities,
    })
}

fn query_namespace(conn: &Connection, namespace: &str) -> DbResult<Option<NamespaceInfo>> {
    conn.query_row(
        "SELECT namespace, kind, owner_extension, display_name, trust_level, created_at, \
         updated_at
         FROM namespaces WHERE namespace = ?1",
        params![namespace],
        map_namespace_row,
    )
    .optional()
    .map_err(Into::into)
}

fn extract_raw_ref(
    row: &rusqlite::Row<'_>,
    session_col: usize,
    from_col: usize,
    to_col: usize,
) -> rusqlite::Result<Option<RawRef>> {
    Ok(
        match (
            row.get::<_, Option<String>>(session_col)?,
            row.get::<_, Option<i64>>(from_col)?,
            row.get::<_, Option<i64>>(to_col)?,
        ) {
            (Some(sid), Some(from), Some(to)) => Some(RawRef {
                session_id: sid,
                seq_from: from.max(0) as u64,
                seq_to: to.max(0) as u64,
            }),
            _ => None,
        },
    )
}

fn invalid_text_col(col: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn map_namespace_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NamespaceInfo> {
    let kind_raw: String = row.get(1)?;
    let trust_raw: String = row.get(4)?;
    let kind = NamespaceKind::parse(&kind_raw)
        .ok_or_else(|| invalid_text_col(1, format!("invalid namespace kind '{kind_raw}'")))?;
    let trust_level = TrustLevel::parse(&trust_raw)
        .ok_or_else(|| invalid_text_col(4, format!("invalid trust_level '{trust_raw}'")))?;
    Ok(NamespaceInfo {
        namespace: row.get(0)?,
        kind,
        owner_extension: row.get(2)?,
        display_name: row.get(3)?,
        trust_level,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn query_memo(conn: &Connection, id: &str) -> DbResult<Option<MemoItem>> {
    conn.query_row(
        "SELECT id, namespace, title, detail, status, priority, due_at,
                source_session_id, source_seq_from, source_seq_to, created_at, updated_at
         FROM memos WHERE id = ?1",
        params![id],
        map_memo_row,
    )
    .optional()
    .map_err(Into::into)
}

fn map_memo_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoItem> {
    let status_raw: String = row.get(4)?;
    let raw_ref = extract_raw_ref(row, 7, 8, 9)?;
    let status = MemoStatus::parse(&status_raw)
        .ok_or_else(|| invalid_text_col(4, format!("invalid memo status '{status_raw}'")))?;
    Ok(MemoItem {
        id: row.get(0)?,
        namespace: row.get(1)?,
        title: row.get(2)?,
        detail: row.get(3)?,
        status,
        priority: row.get::<_, i64>(5)?.clamp(1, 10) as u8,
        due_at: row.get(6)?,
        raw_ref,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

#[cfg(any(test, feature = "testing"))]
fn f32_slice_to_le_bytes(v: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(v.len() * 4);
    write_f32_slice_le_bytes(v, &mut bytes);
    bytes
}

fn write_f32_slice_le_bytes(v: &[f32], bytes: &mut Vec<u8>) {
    bytes.clear();
    bytes.reserve(v.len() * 4);
    for &f in v {
        bytes.extend_from_slice(&f.to_le_bytes());
    }
}

fn le_bytes_to_f32_vec(bytes: &[u8], dims: usize) -> Option<Vec<f32>> {
    if dims.checked_mul(4) != Some(bytes.len()) {
        return None;
    }
    let mut out = Vec::with_capacity(dims);
    for &chunk in bytes.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(chunk));
    }
    Some(out)
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS namespaces (
    namespace       TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    owner_extension TEXT NOT NULL,
    display_name    TEXT NOT NULL DEFAULT '',
    trust_level     TEXT NOT NULL DEFAULT 'trusted',
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_bindings (
    session_id      TEXT PRIMARY KEY,
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    overlay_scopes  TEXT NOT NULL DEFAULT '[]',
    chat_kind       TEXT NOT NULL DEFAULT 'direct',
    primary_subject TEXT NOT NULL DEFAULT 'owner',
    bound_by        TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS memories (
    id                    TEXT PRIMARY KEY,
    namespace             TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    kind                  TEXT NOT NULL,
    domain                TEXT NOT NULL DEFAULT 'general',
    subject_id            TEXT NOT NULL DEFAULT 'owner',
    actor_id              TEXT,
    memory_key            TEXT,
    content               TEXT NOT NULL,
    importance            INTEGER NOT NULL DEFAULT 5,
    confidence            REAL NOT NULL DEFAULT 0.8,
    source                TEXT NOT NULL,
    status                TEXT NOT NULL DEFAULT 'usable',
    evidence_count        INTEGER NOT NULL DEFAULT 1,
    evidence_refs         TEXT NOT NULL DEFAULT '[]',
    rejected_fingerprints TEXT NOT NULL DEFAULT '[]',
    valid_from            TEXT NOT NULL,
    invalid_at            TEXT,
    occurred_at           TEXT,
    recorded_at           TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    last_accessed_at      TEXT,
    access_count          INTEGER NOT NULL DEFAULT 0,
    half_life_days        REAL NOT NULL DEFAULT 30.0,
    source_session_id     TEXT,
    source_seq_from       INTEGER,
    source_seq_to         INTEGER,
    entities_json         TEXT NOT NULL DEFAULT '[]',
    content_fingerprint   TEXT NOT NULL DEFAULT ''
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_active_slot
    ON memories(namespace, subject_id, memory_key)
    WHERE kind = 'semantic' AND memory_key IS NOT NULL AND invalid_at IS NULL AND status IN ('usable', 'paused');

CREATE INDEX IF NOT EXISTS idx_memories_ns_status ON memories(namespace, status, invalid_at);
CREATE INDEX IF NOT EXISTS idx_memories_ns_occurred ON memories(namespace, subject_id, occurred_at);
CREATE INDEX IF NOT EXISTS idx_memories_ns_fp
    ON memories(namespace, subject_id, kind, content_fingerprint)
    WHERE invalid_at IS NULL AND status IN ('usable', 'pending');
CREATE INDEX IF NOT EXISTS idx_memories_ns_active_kind
    ON memories(namespace, subject_id, kind, recorded_at DESC, id ASC)
    WHERE invalid_at IS NULL AND status IN ('usable', 'pending');

CREATE TABLE IF NOT EXISTS memory_vectors (
    memory_id   TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    model_id    TEXT NOT NULL,
    dims        INTEGER NOT NULL,
    vector_blob BLOB NOT NULL,
    updated_at  TEXT NOT NULL,
    PRIMARY KEY (memory_id, model_id)
);

CREATE TABLE IF NOT EXISTS graph_nodes (
    id          TEXT PRIMARY KEY,
    namespace   TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    node_type   TEXT NOT NULL,
    name        TEXT NOT NULL,
    norm_name   TEXT NOT NULL,
    subject_id  TEXT,
    updated_at  TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_graph_nodes_ns_norm ON graph_nodes(namespace, norm_name);

CREATE TABLE IF NOT EXISTS graph_edges (
    id               TEXT PRIMARY KEY,
    namespace        TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    source_node_id   TEXT NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    target_node_id   TEXT NOT NULL REFERENCES graph_nodes(id) ON DELETE CASCADE,
    relation         TEXT NOT NULL,
    edge_kind        TEXT NOT NULL,
    weight           REAL NOT NULL,
    confidence       REAL NOT NULL DEFAULT 1.0,
    source_memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    valid_from       TEXT NOT NULL,
    invalid_at       TEXT,
    recorded_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_graph_edges_src ON graph_edges(namespace, source_node_id) WHERE invalid_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_graph_edges_mem ON graph_edges(source_memory_id);

CREATE TABLE IF NOT EXISTS soul_docs (
    namespace   TEXT PRIMARY KEY REFERENCES namespaces(namespace) ON DELETE CASCADE,
    revision    INTEGER NOT NULL DEFAULT 1,
    content     TEXT NOT NULL,
    updated_by  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS profile_snapshots (
    id              TEXT PRIMARY KEY,
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    version         INTEGER NOT NULL,
    fingerprint     TEXT NOT NULL,
    structured_json TEXT NOT NULL,
    rendered_prompt TEXT NOT NULL,
    reason          TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    UNIQUE (namespace, version)
);

CREATE TABLE IF NOT EXISTS memos (
    id                TEXT PRIMARY KEY,
    namespace         TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    title             TEXT NOT NULL,
    detail            TEXT NOT NULL DEFAULT '',
    status            TEXT NOT NULL DEFAULT 'open',
    priority          INTEGER NOT NULL DEFAULT 5,
    due_at            TEXT,
    source_session_id TEXT,
    source_seq_from   INTEGER,
    source_seq_to     INTEGER,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_memos_ns_status ON memos(namespace, status, due_at);

CREATE TABLE IF NOT EXISTS consolidation_cursors (
    session_id            TEXT NOT NULL,
    namespace             TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    last_consolidated_seq INTEGER NOT NULL DEFAULT 0,
    last_consolidated_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, namespace)
);

CREATE TABLE IF NOT EXISTS suppressed_turns (
    session_id   TEXT NOT NULL,
    seq_from     INTEGER NOT NULL,
    seq_to       INTEGER NOT NULL,
    reason       TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    PRIMARY KEY (session_id, seq_from)
);

CREATE TABLE IF NOT EXISTS deletion_batches (
    batch_id    TEXT PRIMARY KEY,
    namespace   TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    memory_ids  TEXT NOT NULL,
    summary     TEXT NOT NULL,
    created_at  TEXT NOT NULL
);
"#;

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn sample_input(content: &str, key: Option<&str>) -> UpsertMemoryInput {
        UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::Preference,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: key.map(str::to_owned),
            content: content.to_owned(),
            importance: 7,
            confidence: 0.9,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: vec!["coffee".to_owned()],
            triples: Vec::new(),
        }
    }

    #[test]
    fn slot_overwrite_atomically_invalidates_old_record_and_edges() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let first = db
            .upsert_memory(sample_input("以前喜欢喝冰美式", Some("preference.coffee")))
            .unwrap();
        assert_eq!(first.action, "added");

        let second = db
            .upsert_memory(sample_input(
                "最近胃不好戒咖啡改喝温水",
                Some("preference.coffee"),
            ))
            .unwrap();
        assert_eq!(second.action, "updated");
        assert_eq!(second.previous_id.as_deref(), Some(first.id.as_str()));

        let active = db.load_recallable_memories(OWNER_NAMESPACE).unwrap();
        assert_eq!(active.len(), 1);
        assert!(active[0].content.contains("温水"));

        let (_, edges) = db.load_active_graph(OWNER_NAMESPACE).unwrap();
        assert!(edges.iter().all(|e| e.source_memory_id == second.id));
    }

    #[test]
    fn soft_preference_state_machine_promotes_on_second_evidence_and_locks_on_reject() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let mut inferred = sample_input("可能偏爱深色终端主题", Some("preference.theme"));
        inferred.soft_inferred = true;
        inferred.raw_ref = Some(RawRef {
            session_id: "s1".to_owned(),
            seq_from: 1,
            seq_to: 2,
        });
        let first = db.upsert_memory(inferred.clone()).unwrap();
        assert_eq!(first.status, MemoryStatus::Pending);
        assert!(
            db.load_recallable_memories(OWNER_NAMESPACE)
                .unwrap()
                .is_empty()
        );

        // Second independent session promotes pending -> usable.
        inferred.raw_ref = Some(RawRef {
            session_id: "s2".to_owned(),
            seq_from: 3,
            seq_to: 4,
        });
        let second = db.upsert_memory(inferred.clone()).unwrap();
        assert_eq!(second.status, MemoryStatus::Usable);
        assert_eq!(second.action, "promoted");

        // User rejects it; subsequent re-extraction cannot resurrect it.
        db.set_memory_status(OWNER_NAMESPACE, &second.id, MemoryStatus::Rejected)
            .unwrap();
        let retry = db.upsert_memory(inferred).unwrap();
        assert_eq!(retry.action, "rejected_locked");
        assert!(
            db.load_recallable_memories(OWNER_NAMESPACE)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn soft_delete_supports_undo() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::Preference,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: None,
            content: "喜欢使用 Rust 写后端".to_owned(),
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
        .unwrap();

        let (batch_id, deleted) = db
            .soft_delete_memories(OWNER_NAMESPACE, None, Some("Rust"), false)
            .unwrap();
        assert_eq!(deleted.len(), 1);
        assert!(
            db.load_recallable_memories(OWNER_NAMESPACE)
                .unwrap()
                .is_empty()
        );

        let restored = db
            .restore_deletion_batch(OWNER_NAMESPACE, batch_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            db.load_recallable_memories(OWNER_NAMESPACE).unwrap().len(),
            1
        );
    }

    #[test]
    fn profile_snapshots_retain_history_and_rollback() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();
        let v1 = db
            .save_profile_snapshot(OWNER_NAMESPACE, "fp1", "{}", "v1 prompt", "initial")
            .unwrap();
        let _v2 = db
            .save_profile_snapshot(OWNER_NAMESPACE, "fp2", "{}", "v2 prompt", "rebuild")
            .unwrap();
        let rolled = db
            .rollback_profile_snapshot(OWNER_NAMESPACE, v1.version)
            .unwrap();
        assert_eq!(rolled.version, 3);
        assert_eq!(rolled.rendered_prompt, "v1 prompt");
    }

    #[test]
    fn update_memory_content_deletes_stale_vectors() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let rec = db
            .upsert_memory(sample_input("喜欢喝拿铁", Some("preference.drink")))
            .unwrap();
        db.upsert_vector(&rec.id, "local-potion", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        assert!(
            db.load_vectors_for_namespace(OWNER_NAMESPACE, "local-potion")
                .unwrap()
                .contains_key(&rec.id)
        );
        assert!(
            db.records_missing_vectors("local-potion", 10)
                .unwrap()
                .is_empty()
        );

        db.update_memory_content(OWNER_NAMESPACE, &rec.id, "改为喝无糖乌龙茶", None, None)
            .unwrap();

        assert!(
            db.load_vectors_for_namespace(OWNER_NAMESPACE, "local-potion")
                .unwrap()
                .is_empty(),
            "stale vector must be deleted when content changes"
        );
        let missing = db.records_missing_vectors("local-potion", 10).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].0, rec.id);
    }

    #[test]
    fn set_memory_status_avoids_slot_collision_closes_edges_and_lists_invalid_statuses() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let first = db
            .upsert_memory(sample_input("早期偏好冰美式", Some("preference.coffee")))
            .unwrap();
        let second = db
            .upsert_memory(sample_input("后来改喝热乌龙茶", Some("preference.coffee")))
            .unwrap();
        assert_eq!(second.previous_id.as_deref(), Some(first.id.as_str()));

        // Re-activating superseded `first` must clear its colliding `memory_key` instead of
        // hitting a SQLite UNIQUE constraint error.
        let reactivated = db
            .set_memory_status(OWNER_NAMESPACE, &first.id, MemoryStatus::Usable)
            .unwrap();
        assert_eq!(reactivated.status, MemoryStatus::Usable);
        assert!(reactivated.memory_key.is_none());

        // Pausing `second` must close its active graph edges.
        db.set_memory_status(OWNER_NAMESPACE, &second.id, MemoryStatus::Paused)
            .unwrap();
        let (_, edges_after_pause) = db.load_active_graph(OWNER_NAMESPACE).unwrap();
        assert!(
            edges_after_pause
                .iter()
                .all(|e| e.source_memory_id != second.id),
            "paused memory must have no active graph edges"
        );

        // Listing Rejected / Deleted by status must return rows even when include_invalid=false.
        db.set_memory_status(OWNER_NAMESPACE, &first.id, MemoryStatus::Rejected)
            .unwrap();
        db.set_memory_status(OWNER_NAMESPACE, &second.id, MemoryStatus::Deleted)
            .unwrap();
        let rejected = db
            .list_memories(
                OWNER_NAMESPACE,
                None,
                Some(MemoryStatus::Rejected),
                false,
                20,
            )
            .unwrap();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].id, first.id);

        let deleted = db
            .list_memories(
                OWNER_NAMESPACE,
                None,
                Some(MemoryStatus::Deleted),
                false,
                20,
            )
            .unwrap();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].id, second.id);
    }

    #[test]
    fn group_trust_escalation_session_bind_and_subject_isolation_are_enforced() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        // Group namespaces cannot be escalated to Trusted.
        assert!(
            db.ensure_namespace(
                "group:qq_1",
                "plugin-a",
                Some("QQ"),
                Some(TrustLevel::Trusted)
            )
            .is_err()
        );

        // bind_session does not auto-create overlay_scopes and rejects hijacking by another caller.
        let overlays = vec!["custom:other:readonly".to_owned()];
        db.bind_session(
            "sess-owned",
            "group:qq_1",
            &overlays,
            "group",
            "group:qq_1",
            "plugin-a",
        )
        .unwrap();
        let namespaces = db.list_namespaces().unwrap();
        assert!(
            !namespaces
                .iter()
                .any(|n| n.namespace == "custom:other:readonly"),
            "read-only overlay_scopes must not be auto-created"
        );
        let hijack = db.bind_session(
            "sess-owned",
            "group:qq_2",
            &[],
            "group",
            "group:qq_2",
            "plugin-b",
        );
        assert!(matches!(hijack, Err(MemoryDbError::PermissionDenied(_))));

        // Rejecting or adding a memory for Alice must not lock or overwrite Bob's subject.
        let mut alice = sample_input("偏爱清淡低糖饮食", Some("preference.diet"));
        alice.namespace = "group:qq_1".to_owned();
        alice.subject_id = "user:alice".to_owned();
        alice.soft_inferred = true;
        let a_rec = db.upsert_memory(alice.clone()).unwrap();
        db.set_memory_status("group:qq_1", &a_rec.id, MemoryStatus::Rejected)
            .unwrap();

        let mut bob = alice.clone();
        bob.subject_id = "user:bob".to_owned();
        let b_rec = db.upsert_memory(bob).unwrap();
        assert_eq!(b_rec.action, "added");
        assert_eq!(b_rec.status, MemoryStatus::Pending);
    }

    #[test]
    fn delete_session_state_clears_session_tables_and_preserves_long_term_memories() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path().join("memory.db")).unwrap();

        db.bind_session("sess-del", "owner", &[], "direct", "owner", EXTENSION_ID)
            .unwrap();
        db.advance_cursor("sess-del", "owner", 42).unwrap();
        db.record_suppressed_turn("sess-del", 10, 12, "user_do_not_remember")
            .unwrap();
        let mut mem = sample_input("prefers Rust", Some("pref.lang"));
        mem.raw_ref = Some(RawRef {
            session_id: "sess-del".into(),
            seq_from: 1,
            seq_to: 2,
        });
        let saved = db.upsert_memory(mem).unwrap();

        db.delete_session_state("sess-del").unwrap();

        assert!(db.get_session_binding("sess-del").unwrap().is_none());
        assert_eq!(db.get_cursor("sess-del", "owner").unwrap(), 0);
        assert!(db.suppressed_ranges("sess-del").unwrap().is_empty());
        assert!(db.get_memory(&saved.id).unwrap().is_some());
    }
}
