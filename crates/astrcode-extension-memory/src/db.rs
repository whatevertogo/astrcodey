//! Single-file SQLite authoritative storage (`memory.db`), atomic bi-temporal graph projection,
//! soft-preference state machine, undoable soft deletion, profile snapshots, and legacy migration.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use astrcode_extension_sdk::{hostpaths, time::format_rfc3339};
use jiff::Timestamp;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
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
        extract_deterministic_entities, is_generic_graph_term, is_self_reference,
        normalize_content, normalize_entity_name, token_jaccard,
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
    #[error("corrupt stored data: {0}")]
    CorruptData(String),
}

pub(crate) type DbResult<T> = Result<T, MemoryDbError>;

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

        let db = Self {
            root_dir,
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        db.ensure_namespace(OWNER_NAMESPACE, EXTENSION_ID, Some("Personal Owner"), None)?;
        db.migrate_legacy_files_if_needed()?;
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
        let kind = validate_namespace(namespace).map_err(MemoryDbError::InvalidInput)?;
        let now = now_rfc3339();
        let conn = self.conn.lock();

        if let Some(existing) = query_namespace(&conn, namespace)? {
            if let Some(name) = display_name
                && !name.trim().is_empty()
                && existing.display_name != name.trim()
            {
                conn.execute(
                    "UPDATE namespaces SET display_name = ?1, updated_at = ?2 WHERE namespace = ?3",
                    params![name.trim(), now, namespace],
                )?;
                let updated = query_namespace(&conn, namespace)?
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
        let created = query_namespace(&conn, namespace)?
            .ok_or_else(|| MemoryDbError::NotFound(namespace.to_owned()))?;
        Ok((created, true))
    }

    pub(crate) fn list_namespaces(&self) -> DbResult<Vec<NamespaceInfo>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT namespace, kind, owner_extension, display_name, trust_level, created_at, \
             updated_at
             FROM namespaces ORDER BY CASE WHEN namespace = 'owner' THEN 0 ELSE 1 END, namespace \
             ASC",
        )?;
        let rows = stmt.query_map([], map_namespace_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn namespace_trust(&self, namespace: &str) -> DbResult<TrustLevel> {
        let conn = self.conn.lock();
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
        self.ensure_namespace(namespace, bound_by, None, None)?;
        for extra in overlay_scopes {
            self.ensure_namespace(extra, bound_by, None, None)?;
        }
        let now = now_rfc3339();
        let overlay_json = serde_json::to_string(overlay_scopes)?;
        let conn = self.conn.lock();
        conn.execute(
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
        self.ensure_namespace(&input.namespace, EXTENSION_ID, None, None)?;

        let now = now_rfc3339();
        let today = now.get(..10).unwrap_or(&now).to_owned();
        let content_fp = sha256_hex(&format!(
            "{}\0{}\0{}",
            input.namespace,
            input.subject_id,
            normalize_content(&content)
        ));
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

        // 1. Rejection tombstone check: never resurrect previously rejected soft preferences.
        if input.soft_inferred
            && is_fingerprint_rejected(&tx, &input.namespace, &content_fp, memory_key.as_deref())?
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
                find_similar_active_tx(&tx, &input.namespace, input.kind, &content)?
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
                    let mut refs = existing.evidence_refs.clone();
                    let new_ref = evidence_from_raw(input.raw_ref.as_ref(), &today);
                    let independent = is_independent_evidence(&refs, &new_ref);
                    if independent {
                        refs.push(new_ref);
                    }
                    let new_count = if independent {
                        existing.evidence_count + 1
                    } else {
                        existing.evidence_count
                    };
                    let new_status = if new_count >= 2 {
                        MemoryStatus::Usable
                    } else {
                        MemoryStatus::Pending
                    };
                    let refs_json = serde_json::to_string(&refs)?;
                    let entities = merge_entities(
                        &content,
                        memory_key.as_deref(),
                        input.domain,
                        &input.entities,
                    );
                    let entities_json = serde_json::to_string(&entities)?;
                    tx.execute(
                        "UPDATE memories SET content = ?1, status = ?2, evidence_count = ?3, \
                         evidence_refs = ?4,
                         entities_json = ?5, updated_at = ?6 WHERE id = ?7",
                        params![
                            content,
                            new_status.as_str(),
                            new_count,
                            refs_json,
                            entities_json,
                            now,
                            existing.id
                        ],
                    )?;
                    close_edges_for_memory_tx(&tx, &existing.id, &now)?;
                    project_graph_for_memory_tx(
                        &tx,
                        &existing.id,
                        &input.namespace,
                        &input.subject_id,
                        importance,
                        &entities,
                        &input.triples,
                        &now,
                    )?;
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
        let entities = merge_entities(
            &content,
            memory_key.as_deref(),
            input.domain,
            &input.entities,
        );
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
            &id,
            &input.namespace,
            &input.subject_id,
            importance,
            &entities,
            &input.triples,
            &now,
        )?;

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
        let entities = merge_entities(
            &content,
            existing.memory_key.as_deref(),
            domain,
            &existing.entities,
        );
        let entities_json = serde_json::to_string(&entities)?;
        let content_fp = sha256_hex(&format!(
            "{}\0{}\0{}",
            existing.namespace,
            existing.subject_id,
            normalize_content(&content)
        ));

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
        close_edges_for_memory_tx(&tx, id, &now)?;
        project_graph_for_memory_tx(
            &tx,
            id,
            &existing.namespace,
            &existing.subject_id,
            importance,
            &entities,
            &[],
            &now,
        )?;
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
            let fp = sha256_hex(&format!(
                "{}\0{}\0{}",
                existing.namespace,
                existing.subject_id,
                normalize_content(&existing.content)
            ));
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
        tx.execute(
            "UPDATE memories SET status = ?1, invalid_at = ?2, rejected_fingerprints = ?3, \
             updated_at = ?4
             WHERE id = ?5",
            params![status.as_str(), invalid_at, fps_json, now, id],
        )?;
        if invalid_at.is_some() {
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
            let clear_key = rec.kind == MemoryKind::Semantic
                && rec.memory_key.as_deref().is_some_and(|k| {
                    find_active_by_slot(&tx, &rec.namespace, &rec.subject_id, k)
                        .ok()
                        .flatten()
                        .is_some()
                });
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

    pub(crate) fn load_active_graph(
        &self,
        namespace: &str,
    ) -> DbResult<(Vec<GraphNode>, Vec<GraphEdge>)> {
        let conn = self.conn.lock();
        let mut node_stmt = conn.prepare(
            "SELECT id, norm_name, subject_id
             FROM graph_nodes WHERE namespace = ?1",
        )?;
        let mut nodes = Vec::new();
        for row in node_stmt.query_map(params![namespace], |row| {
            Ok(GraphNode {
                id: row.get(0)?,
                norm_name: row.get(1)?,
                subject_id: row.get(2)?,
            })
        })? {
            nodes.push(row?);
        }

        let mut edge_stmt = conn.prepare(
            "SELECT source_node_id, target_node_id, weight, confidence, source_memory_id, \
             invalid_at
             FROM graph_edges WHERE namespace = ?1 AND invalid_at IS NULL",
        )?;
        let mut edges = Vec::new();
        for row in edge_stmt.query_map(params![namespace], |row| {
            Ok(GraphEdge {
                source_node_id: row.get(0)?,
                target_node_id: row.get(1)?,
                weight: row.get::<_, f64>(2)? as f32,
                confidence: row.get::<_, f64>(3)? as f32,
                source_memory_id: row.get(4)?,
                invalid_at: row.get(5)?,
            })
        })? {
            edges.push(row?);
        }
        Ok((nodes, edges))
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
        let records = self.load_recallable_memories(namespace)?;
        let mut out = Vec::new();
        for rec in records {
            let norm_old = normalize_content(&rec.content);
            if norm_new == norm_old
                || (norm_old.len() >= 12
                    && (norm_new.contains(&norm_old) || norm_old.contains(&norm_new)))
                || token_jaccard(&norm_new, &norm_old) >= 0.55
            {
                out.push(rec.content);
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
        for id in memory_ids {
            tx.execute(
                "UPDATE memories
                 SET access_count = access_count + 1,
                     last_accessed_at = ?1,
                     half_life_days = MIN(half_life_days * ?2, 365.0)
                 WHERE id = ?3 AND domain NOT IN ('health', 'constraint')",
                params![now, boost, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Archives stale, low-activity non-safety episodic memories older than `max_age_days`.
    pub(crate) fn run_decay_and_archive(&self, max_age_days: u64) -> DbResult<usize> {
        let now = Timestamp::now();
        let cutoff = now
            .checked_sub(jiff::Span::new().hours((max_age_days * 24) as i64))
            .unwrap_or(now);
        let cutoff_str = format_rfc3339(cutoff);
        let now_str = format_rfc3339(now);
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE memories
             SET status = 'archived', updated_at = ?1
             WHERE kind = 'episodic'
               AND status = 'usable'
               AND invalid_at IS NULL
               AND domain NOT IN ('health', 'constraint')
               AND importance <= 5
               AND access_count = 0
               AND recorded_at < ?2",
            params![now_str, cutoff_str],
        )?;
        Ok(changed)
    }

    // ─── Vectors (Isolated by model_id) ─────────────────────────────────

    pub(crate) fn upsert_vector(
        &self,
        memory_id: &str,
        model_id: &str,
        vector: &[f32],
    ) -> DbResult<()> {
        let now = now_rfc3339();
        let blob = f32_slice_to_le_bytes(vector);
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO memory_vectors(memory_id, model_id, dims, vector_blob, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(memory_id, model_id) DO UPDATE SET
                dims = excluded.dims,
                vector_blob = excluded.vector_blob,
                updated_at = excluded.updated_at",
            params![memory_id, model_id, vector.len() as i64, blob, now],
        )?;
        Ok(())
    }

    pub(crate) fn load_vectors_for_namespace(
        &self,
        namespace: &str,
        model_id: &str,
    ) -> DbResult<BTreeMap<String, Vec<f32>>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT v.memory_id, v.dims, v.vector_blob
             FROM memory_vectors v
             INNER JOIN memories m ON m.id = v.memory_id
             WHERE m.namespace = ?1 AND m.status = 'usable' AND m.invalid_at IS NULL
               AND v.model_id = ?2",
        )?;
        let mut out = BTreeMap::new();
        for row in stmt.query_map(params![namespace, model_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as usize,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })? {
            let (id, dims, blob) = row?;
            if let Some(vec) = le_bytes_to_f32_vec(&blob, dims) {
                out.insert(id, vec);
            }
        }
        Ok(out)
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
        let mut out = Vec::new();
        for row in stmt.query_map(params![model_id, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })? {
            out.push(row?);
        }
        Ok(out)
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

    pub(crate) fn list_profile_snapshots(&self, namespace: &str) -> DbResult<Vec<ProfileSnapshot>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, namespace, version, fingerprint, structured_json, rendered_prompt, \
             reason, created_at
             FROM profile_snapshots WHERE namespace = ?1 ORDER BY version DESC LIMIT ?2",
        )?;
        let mut out = Vec::new();
        for row in stmt.query_map(params![namespace, MAX_PROFILE_SNAPSHOTS], |row| {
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
        })? {
            out.push(row?);
        }
        Ok(out)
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upsert_memo(
        &self,
        namespace: &str,
        id: Option<&str>,
        title: &str,
        detail: &str,
        priority: u8,
        due_at: Option<&str>,
        raw_ref: Option<&RawRef>,
    ) -> DbResult<MemoItem> {
        let title = title.trim();
        if title.is_empty() {
            return Err(MemoryDbError::InvalidInput(
                "memo title cannot be empty".to_owned(),
            ));
        }
        self.ensure_namespace(namespace, EXTENSION_ID, None, None)?;
        let now = now_rfc3339();
        let priority = priority.clamp(1, 10);
        let conn = self.conn.lock();
        if let Some(existing_id) = id {
            let updated = conn.execute(
                "UPDATE memos SET title = ?1, detail = ?2, priority = ?3, due_at = ?4, updated_at \
                 = ?5
                 WHERE id = ?6 AND namespace = ?7",
                params![
                    title,
                    detail.trim(),
                    i64::from(priority),
                    due_at,
                    now,
                    existing_id,
                    namespace
                ],
            )?;
            if updated == 0 {
                return Err(MemoryDbError::NotFound(format!(
                    "memo '{existing_id}' in '{namespace}'"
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
                namespace,
                title,
                detail.trim(),
                i64::from(priority),
                due_at,
                raw_ref.map(|r| r.session_id.as_str()),
                raw_ref.map(|r| r.seq_from as i64),
                raw_ref.map(|r| r.seq_to as i64),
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
        let mut out = Vec::new();
        if let Some(st) = status {
            let mut stmt = conn.prepare(
                "SELECT id, namespace, title, detail, status, priority, due_at,
                        source_session_id, source_seq_from, source_seq_to, created_at, updated_at
                 FROM memos WHERE namespace = ?1 AND status = ?2
                 ORDER BY priority DESC, COALESCE(due_at, '9999') ASC, updated_at DESC LIMIT ?3",
            )?;
            for row in
                stmt.query_map(params![namespace, st.as_str(), limit as i64], map_memo_row)?
            {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, namespace, title, detail, status, priority, due_at,
                        source_session_id, source_seq_from, source_seq_to, created_at, updated_at
                 FROM memos WHERE namespace = ?1
                 ORDER BY CASE status WHEN 'open' THEN 0 WHEN 'snoozed' THEN 1 ELSE 2 END,
                          priority DESC, updated_at DESC LIMIT ?2",
            )?;
            for row in stmt.query_map(params![namespace, limit as i64], map_memo_row)? {
                out.push(row?);
            }
        }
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
        let mut ranges = Vec::new();
        for row in stmt.query_map(params![session_id], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64))
        })? {
            ranges.push(row?);
        }
        Ok(ranges)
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

    // ─── One-Time Lossless Legacy File Migration ────────────────────────

    fn migrate_legacy_files_if_needed(&self) -> DbResult<()> {
        {
            let conn = self.conn.lock();
            let migrated: Option<String> = conn
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = 'legacy_migrated'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if migrated.as_deref() == Some("1") {
                return Ok(());
            }
        }

        // 1. User-level legacy files at root_dir.
        self.import_legacy_dir(&self.root_dir, OWNER_NAMESPACE)?;

        // 2. Project-level legacy files under root_dir/projects/<key>/.
        let projects_dir = self.root_dir.join("projects");
        if projects_dir.is_dir() {
            for entry in std::fs::read_dir(&projects_dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(key) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let ns = format!("project:{key}");
                if validate_namespace(&ns).is_ok() {
                    self.import_legacy_dir(&path, &ns)?;
                }
            }
        }

        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES('legacy_migrated', '1')",
            [],
        )?;
        Ok(())
    }

    fn import_legacy_dir(&self, dir: &Path, namespace: &str) -> DbResult<()> {
        let idx_path = dir.join("memory_index.json");
        let md_path = dir.join("MEMORY.md");
        if !idx_path.exists() && !md_path.exists() {
            return Ok(());
        }

        self.ensure_namespace(namespace, EXTENSION_ID, None, None)?;
        let mut imported_norm = HashSet::new();

        #[derive(Deserialize)]
        struct LegacyIndex {
            #[serde(default)]
            records: Vec<LegacyRecord>,
        }
        #[derive(Deserialize)]
        struct LegacyRecord {
            content: String,
            category: String,
            #[serde(default)]
            entities: Vec<String>,
        }

        if idx_path.exists()
            && let Ok(raw) = std::fs::read_to_string(&idx_path)
            && let Ok(parsed) = serde_json::from_str::<LegacyIndex>(&raw)
        {
            for rec in parsed.records {
                let norm = normalize_content(&rec.content);
                if norm.is_empty() || !imported_norm.insert(norm) {
                    continue;
                }
                let _ = self.upsert_memory(UpsertMemoryInput {
                    namespace: namespace.to_owned(),
                    kind: MemoryKind::Semantic,
                    domain: MemoryDomain::parse_or_legacy(&rec.category),
                    subject_id: OWNER_NAMESPACE.to_owned(),
                    actor_id: None,
                    memory_key: None,
                    content: rec.content,
                    importance: 6,
                    confidence: 0.9,
                    source: MemorySource::Manual,
                    soft_inferred: false,
                    occurred_at: None,
                    raw_ref: None,
                    replaces: None,
                    entities: rec.entities,
                    triples: Vec::new(),
                });
            }
        }

        if md_path.exists()
            && let Ok(raw) = std::fs::read_to_string(&md_path)
        {
            let mut cur_domain = if namespace == OWNER_NAMESPACE {
                MemoryDomain::Preference
            } else {
                MemoryDomain::General
            };
            for line in raw.lines() {
                let trimmed = line.trim();
                if let Some(header) = trimmed.strip_prefix("## ") {
                    cur_domain = match header.trim().to_ascii_lowercase().as_str() {
                        "user preferences" => MemoryDomain::Preference,
                        "project context" => MemoryDomain::ProjectCtx,
                        "decisions" => MemoryDomain::Decision,
                        _ => MemoryDomain::General,
                    };
                } else if let Some(body) = trimmed.strip_prefix("- ") {
                    let norm = normalize_content(body);
                    if norm.is_empty() || !imported_norm.insert(norm) {
                        continue;
                    }
                    let _ = self.upsert_memory(UpsertMemoryInput {
                        namespace: namespace.to_owned(),
                        kind: MemoryKind::Semantic,
                        domain: cur_domain,
                        subject_id: OWNER_NAMESPACE.to_owned(),
                        actor_id: None,
                        memory_key: None,
                        content: body.to_owned(),
                        importance: 6,
                        confidence: 0.9,
                        source: MemorySource::Manual,
                        soft_inferred: false,
                        occurred_at: None,
                        raw_ref: None,
                        replaces: None,
                        entities: Vec::new(),
                        triples: Vec::new(),
                    });
                }
            }
        }

        Ok(())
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

fn reinforce_or_promote_existing(
    tx: &Transaction<'_>,
    existing: &MemoryRecord,
    raw_ref: Option<&RawRef>,
    today: &str,
    now: &str,
    explicit_confirm: bool,
) -> DbResult<UpsertMemoryOutcome> {
    let mut refs = existing.evidence_refs.clone();
    let new_ref = evidence_from_raw(raw_ref, today);
    let independent = is_independent_evidence(&refs, &new_ref);
    if independent {
        refs.push(new_ref);
    }
    let new_count = if independent {
        existing.evidence_count + 1
    } else {
        existing.evidence_count
    };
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
    Ok(UpsertMemoryOutcome {
        id: existing.id.clone(),
        action,
        status: new_status,
        previous_id: None,
    })
}

fn is_fingerprint_rejected(
    tx: &Transaction<'_>,
    namespace: &str,
    content_fp: &str,
    memory_key: Option<&str>,
) -> DbResult<bool> {
    let mut stmt = tx.prepare(
        "SELECT memory_key, rejected_fingerprints FROM memories
         WHERE namespace = ?1 AND status = 'rejected'",
    )?;
    for row in stmt.query_map(params![namespace], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
    })? {
        let (key_opt, fps_raw) = row?;
        if let Some(mk) = memory_key
            && key_opt.as_deref() == Some(mk)
        {
            return Ok(true);
        }
        if let Ok(fps) = serde_json::from_str::<Vec<String>>(&fps_raw)
            && fps.iter().any(|fp| fp == content_fp)
        {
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

fn merge_entities(
    content: &str,
    memory_key: Option<&str>,
    domain: MemoryDomain,
    explicit: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for e in explicit {
        let norm = normalize_entity_name(e);
        if norm.chars().count() >= 2 && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    for e in extract_deterministic_entities(content, memory_key, domain) {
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

#[allow(clippy::too_many_arguments)]
fn project_graph_for_memory_tx(
    tx: &Transaction<'_>,
    memory_id: &str,
    namespace: &str,
    subject_id: &str,
    importance: u8,
    entities: &[String],
    triples: &[crate::model::TripleInput],
    now: &str,
) -> DbResult<()> {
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
    let mut triple_nodes = Vec::new();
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
            triple_nodes.push(src_id);
            triple_nodes.push(dst_id);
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
    let active = list_memories_tx(conn, namespace, None, None, false, 2000)?;
    Ok(active.into_iter().find(|r| {
        matches!(
            r.status,
            MemoryStatus::Usable | MemoryStatus::Pending | MemoryStatus::Paused
        ) && (r.content.to_lowercase().contains(&pat_lower)
            || normalize_content(&r.content).contains(&pat_norm))
    }))
}

fn find_similar_active_tx(
    conn: &Connection,
    namespace: &str,
    kind: MemoryKind,
    content: &str,
) -> DbResult<Option<MemoryRecord>> {
    let norm_new = normalize_content(content);
    if norm_new.chars().count() < 6 {
        return Ok(None);
    }
    let active = list_memories_tx(conn, namespace, Some(kind), None, false, 2000)?;
    let mut best: Option<(f32, MemoryRecord)> = None;
    for rec in active {
        if !matches!(rec.status, MemoryStatus::Usable | MemoryStatus::Pending) {
            continue;
        }
        let norm_old = normalize_content(&rec.content);
        if norm_new == norm_old {
            return Ok(Some(rec));
        }
        let score = if norm_old.len() >= 12
            && (norm_new.contains(&norm_old) || norm_old.contains(&norm_new))
        {
            0.8
        } else {
            token_jaccard(&norm_new, &norm_old)
        };
        if score >= 0.58 && best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, rec));
        }
    }
    Ok(best.map(|(_, r)| r))
}

fn get_memory_tx(conn: &Connection, id: &str) -> DbResult<Option<MemoryRecord>> {
    let mut stmt = conn.prepare(&format!(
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
    if !include_invalid {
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
    let domain = MemoryDomain::parse_or_legacy(&domain_raw);
    let source_raw: String = row.get(10)?;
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

    let raw_ref = match (
        row.get::<_, Option<String>>(23)?,
        row.get::<_, Option<i64>>(24)?,
        row.get::<_, Option<i64>>(25)?,
    ) {
        (Some(sid), Some(from), Some(to)) => Some(RawRef {
            session_id: sid,
            seq_from: from.max(0) as u64,
            seq_to: to.max(0) as u64,
        }),
        _ => None,
    };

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
        source: MemorySource::parse(&source_raw),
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

fn map_namespace_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NamespaceInfo> {
    let kind_raw: String = row.get(1)?;
    let trust_raw: String = row.get(4)?;
    let kind = NamespaceKind::parse(&kind_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid namespace kind '{kind_raw}'"),
            )),
        )
    })?;
    let trust_level = TrustLevel::parse(&trust_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid trust_level '{trust_raw}'"),
            )),
        )
    })?;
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
    let raw_ref = match (
        row.get::<_, Option<String>>(7)?,
        row.get::<_, Option<i64>>(8)?,
        row.get::<_, Option<i64>>(9)?,
    ) {
        (Some(sid), Some(from), Some(to)) => Some(RawRef {
            session_id: sid,
            seq_from: from.max(0) as u64,
            seq_to: to.max(0) as u64,
        }),
        _ => None,
    };
    let status = MemoStatus::parse(&status_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid memo status '{status_raw}'"),
            )),
        )
    })?;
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

fn f32_slice_to_le_bytes(v: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(v.len() * 4);
    for &f in v {
        bytes.extend_from_slice(&f.to_le_bytes());
    }
    bytes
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
    fn soft_delete_supports_undo_and_migrates_legacy_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("MEMORY.md"),
            "# Memory\n\n## User Preferences\n- 喜欢使用 Rust 写后端\n",
        )
        .unwrap();

        let db = MemoryDb::open(dir.path()).unwrap();
        let migrated = db.load_recallable_memories(OWNER_NAMESPACE).unwrap();
        assert_eq!(migrated.len(), 1);
        assert!(migrated[0].content.contains("Rust"));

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
}
