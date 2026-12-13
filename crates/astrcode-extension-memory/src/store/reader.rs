//! Read-only WAL queries for a single Memory v2 SQLite database.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};

use crate::{
    model::{
        AuditEntry, AuditOp, CodeRef, Episode, EvidenceRef, EvidenceRole, ExtractionRun,
        MemoryRecord, OwnerKind, PendingPromotion, ProfileDoc, PromotionTarget, RecordKind,
        RecordOrigin, RecordStatus, RecordUsage, Scope, ScopeKind, SessionBinding, SessionDigest,
        SurfaceKind, TimeRange,
    },
    retrieval::vector_cache::CachedVector,
    store::schema::SchemaError,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    #[error(transparent)]
    Schema(#[from] SchemaError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("optimistic concurrency conflict: {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("corrupt stored data: {0}")]
    CorruptData(String),
    #[error("writer channel closed")]
    WriterClosed,
}

pub(crate) type StoreResult<T> = Result<T, StoreError>;

pub(crate) struct ScopeStats {
    pub scope: Scope,
    pub active_count: usize,
    pub pending_count: usize,
    pub stale_count: usize,
    pub superseded_count: usize,
    pub archived_count: usize,
}

/// Lightweight active-record projection used to build the L1 Topic Index without loading
/// evidence or code-reference child rows.
#[derive(Debug, Clone)]
pub(crate) struct TopicIndexCandidate {
    pub topic: Option<String>,
    pub kind: RecordKind,
    pub content: String,
    pub latest_at: String,
}

pub(crate) fn get_meta_value(conn: &Connection, key: &str) -> StoreResult<Option<String>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(StoreError::from)
}

pub(crate) fn list_active_topic_candidates(
    conn: &Connection,
    scope: &Scope,
) -> StoreResult<Vec<TopicIndexCandidate>> {
    let mut stmt = conn.prepare(
        "SELECT topic, kind, content, COALESCE(occurred_at, valid_from, updated_at)
         FROM records
         WHERE scope_kind = ?1 AND scope_id = ?2 AND status = 'active'
         ORDER BY updated_at DESC, id DESC",
    )?;
    let rows = stmt
        .query_map(params![scope.kind.as_str(), &scope.id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (topic, kind_s, content, latest_at) in rows {
        let Some(kind) = RecordKind::parse(&kind_s) else {
            continue;
        };
        out.push(TopicIndexCandidate {
            topic,
            kind,
            content,
            latest_at,
        });
    }
    Ok(out)
}

pub(crate) fn open_read_only(db_path: &Path) -> StoreResult<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

pub(crate) fn get_scope_write_seq(conn: &Connection, scope: &Scope) -> StoreResult<i64> {
    let seq: Option<i64> = conn
        .query_row(
            "SELECT write_seq FROM scope_state WHERE scope_kind = ?1 AND scope_id = ?2",
            params![scope.kind.as_str(), &scope.id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(seq.unwrap_or(0))
}

pub(crate) fn get_record(conn: &Connection, id: &str) -> StoreResult<Option<MemoryRecord>> {
    let Some(mut rec) = conn
        .query_row(
            "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                    superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                    updated_at
             FROM records WHERE id = ?1",
            params![id],
            map_record_row,
        )
        .optional()?
    else {
        return Ok(None);
    };
    rec.evidence = load_evidence(conn, &rec.id)?;
    rec.code_refs = load_code_refs(conn, &rec.id)?;
    Ok(Some(rec))
}

pub(crate) fn get_records_by_ids(
    conn: &Connection,
    ids: &[String],
) -> StoreResult<HashMap<String, MemoryRecord>> {
    let mut out = HashMap::with_capacity(ids.len());
    for id in ids {
        if let Some(rec) = get_record(conn, id)? {
            out.insert(rec.id.clone(), rec);
        }
    }
    Ok(out)
}

pub(crate) fn list_records(
    conn: &Connection,
    scope: Option<&Scope>,
    status: Option<RecordStatus>,
    limit: usize,
) -> StoreResult<Vec<MemoryRecord>> {
    let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
    let mut records = match (scope, status) {
        (Some(s), Some(st)) => {
            let mut stmt = conn.prepare(
                "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                        superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                        updated_at
                 FROM records
                 WHERE scope_kind = ?1 AND scope_id = ?2 AND status = ?3
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?4",
            )?;
            stmt.query_map(
                params![s.kind.as_str(), &s.id, st.as_str(), limit],
                map_record_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        },
        (Some(s), None) => {
            let mut stmt = conn.prepare(
                "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                        superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                        updated_at
                 FROM records
                 WHERE scope_kind = ?1 AND scope_id = ?2
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![s.kind.as_str(), &s.id, limit], map_record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        },
        (None, Some(st)) => {
            let mut stmt = conn.prepare(
                "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                        superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                        updated_at
                 FROM records
                 WHERE status = ?1
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?2",
            )?;
            stmt.query_map(params![st.as_str(), limit], map_record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        },
        (None, None) => {
            let mut stmt = conn.prepare(
                "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                        superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                        updated_at
                 FROM records
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?1",
            )?;
            stmt.query_map(params![limit], map_record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        },
    };
    for rec in &mut records {
        rec.evidence = load_evidence(conn, &rec.id)?;
        rec.code_refs = load_code_refs(conn, &rec.id)?;
    }
    Ok(records)
}

/// Walks backward along `superseded_by` from `record_id` to collect prior historical versions.
pub(crate) fn load_supersede_history(
    conn: &Connection,
    record_id: &str,
    max_depth: usize,
) -> StoreResult<Vec<MemoryRecord>> {
    let mut history = Vec::new();
    let mut frontier = vec![record_id.to_owned()];
    let mut visited = HashSet::from([record_id.to_owned()]);
    for _ in 0..max_depth {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT id, scope_kind, scope_id, kind, topic, content, origin, status, sensitive,
                    superseded_by, occurred_at, valid_from, valid_until, revision, created_at,
                    updated_at
             FROM records WHERE superseded_by = ?1",
        )?;
        for cur in frontier {
            let preds = stmt
                .query_map(params![cur], map_record_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for mut rec in preds {
                if visited.insert(rec.id.clone()) {
                    rec.evidence = load_evidence(conn, &rec.id)?;
                    rec.code_refs = load_code_refs(conn, &rec.id)?;
                    next.push(rec.id.clone());
                    history.push(rec);
                }
            }
        }
        frontier = next;
    }
    Ok(history)
}

/// Returns BM25-ordered `(record_id, bm25_score)` for active records in `allowed_scopes`.
///
/// Groups scopes by `scope_kind` using `IN (...)` rather than nested `OR` trees so wide social
/// queries (`scope="social"`) never exceed `SQLITE_MAX_EXPR_DEPTH`.
pub(crate) fn search_fts_top_k(
    conn: &Connection,
    fts_match: &str,
    allowed_scopes: &[Scope],
    k: usize,
) -> StoreResult<Vec<(String, f64)>> {
    if allowed_scopes.is_empty() || k == 0 {
        return Ok(Vec::new());
    }
    let mut by_kind: std::collections::BTreeMap<&'static str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for scope in allowed_scopes {
        let ids = by_kind.entry(scope.kind.as_str()).or_default();
        if !ids.contains(&scope.id.as_str()) {
            ids.push(scope.id.as_str());
        }
    }

    let mut param_values: Vec<rusqlite::types::Value> = Vec::new();
    param_values.push(rusqlite::types::Value::Text(fts_match.to_owned()));
    let mut scope_clauses: Vec<String> = Vec::with_capacity(by_kind.len());
    let mut next_param = 2usize;

    for (kind, ids) in by_kind {
        let kind_idx = next_param;
        next_param += 1;
        param_values.push(rusqlite::types::Value::Text(kind.to_owned()));
        let mut placeholders = Vec::with_capacity(ids.len());
        for id in ids {
            placeholders.push(format!("?{next_param}"));
            next_param += 1;
            param_values.push(rusqlite::types::Value::Text(id.to_owned()));
        }
        scope_clauses.push(format!(
            "(r.scope_kind = ?{kind_idx} AND r.scope_id IN ({}))",
            placeholders.join(", ")
        ));
    }
    let limit_param = next_param;
    param_values.push(rusqlite::types::Value::Integer(
        i64::try_from(k).unwrap_or(30),
    ));

    let sql = format!(
        "SELECT m.record_id, bm25(records_fts) AS rank_score
         FROM records_fts
         JOIN records_fts_map m ON m.fts_rowid = records_fts.rowid
         JOIN records r ON r.id = m.record_id
         WHERE records_fts MATCH ?1
           AND r.status = 'active'
           AND ({})
         ORDER BY rank_score ASC
         LIMIT ?{limit_param}",
        scope_clauses.join(" OR ")
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(param_values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Lists distinct `person` and `group` scopes stored in the global DB for Owner root sessions'
/// opt-in read-only `memory_search(scope="social")`.
pub(crate) fn list_social_scopes(conn: &Connection) -> StoreResult<Vec<Scope>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT scope_kind, scope_id
         FROM records
         WHERE scope_kind IN ('person', 'group')
         ORDER BY scope_kind ASC, scope_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let (sk, sid) = item?;
        if let Some(kind) = ScopeKind::parse(&sk)
            && matches!(kind, ScopeKind::Person | ScopeKind::Group)
            && let Ok(scope) = Scope::from_parts(kind, sid)
        {
            out.push(scope);
        }
    }
    Ok(out)
}

/// Returns total active indexed document count `N` from `records_fts_map` (§6.3).
pub(crate) fn fts_doc_count(conn: &Connection) -> StoreResult<usize> {
    let count: i64 =
        conn.query_row("SELECT COUNT(*) FROM records_fts_map", [], |row| row.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Looks up per-term document frequency `df_t` from `records_fts_vocab` (`'row'` mode, §5.1, §6.3).
pub(crate) fn fts_term_doc_freqs(
    conn: &Connection,
    terms: &[String],
) -> StoreResult<HashMap<String, usize>> {
    let mut out = HashMap::with_capacity(terms.len());
    let mut stmt = conn.prepare("SELECT doc FROM records_fts_vocab WHERE term = ?1")?;
    for term in terms {
        let df: Option<i64> = stmt.query_row(params![term], |row| row.get(0)).optional()?;
        if let Some(df) = df {
            out.insert(term.clone(), usize::try_from(df).unwrap_or(0));
        }
    }
    Ok(out)
}

pub(crate) fn load_all_vectors_for_model(
    conn: &Connection,
    model_id: &str,
) -> StoreResult<Vec<CachedVector>> {
    let mut stmt = conn.prepare(
        "SELECT v.record_id, r.scope_kind, r.scope_id, r.status, v.scale, v.vec
         FROM record_vectors v
         JOIN records r ON r.id = v.record_id
         WHERE v.model_id = ?1",
    )?;
    let rows = stmt.query_map(params![model_id], |row| {
        let record_id: String = row.get(0)?;
        let scope_kind: String = row.get(1)?;
        let scope_id: String = row.get(2)?;
        let status: String = row.get(3)?;
        let scale: f64 = row.get(4)?;
        let bytes: Vec<u8> = row.get(5)?;
        Ok((record_id, scope_kind, scope_id, status, scale as f32, bytes))
    })?;

    let mut out = Vec::new();
    for item in rows {
        let (record_id, scope_kind, scope_id, status, scale, bytes) = item?;
        let Some(kind) = ScopeKind::parse(&scope_kind) else {
            continue;
        };
        let Ok(scope) = Scope::from_parts(kind, scope_id) else {
            continue;
        };
        out.push(CachedVector {
            record_id,
            scope,
            is_active: status == "active",
            scale,
            bytes,
        });
    }
    Ok(out)
}

/// Returns active records missing a vector for `model_id` (for background vector backfill).
pub(crate) fn list_records_missing_vector(
    conn: &Connection,
    model_id: &str,
    limit: usize,
) -> StoreResult<Vec<(String, String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.content, r.topic
         FROM records r
         LEFT JOIN record_vectors v ON v.record_id = r.id AND v.model_id = ?1
         WHERE r.status = 'active' AND v.record_id IS NULL
         ORDER BY r.updated_at DESC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(
            params![model_id, i64::try_from(limit).unwrap_or(64)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn has_vectors_for_other_models(
    conn: &Connection,
    keep_model_id: &str,
) -> StoreResult<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM record_vectors WHERE model_id != ?1 LIMIT 1",
            params![keep_model_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn get_profile(conn: &Connection, scope: &Scope) -> StoreResult<Option<ProfileDoc>> {
    let row = conn
        .query_row(
            "SELECT scope_kind, scope_id, generated, manual, revision, renderer, updated_at
             FROM profiles WHERE scope_kind = ?1 AND scope_id = ?2",
            params![scope.kind.as_str(), &scope.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((sk, sid, generated, manual, revision, renderer, updated_at)) = row else {
        return Ok(None);
    };
    let kind = ScopeKind::parse(&sk)
        .ok_or_else(|| StoreError::CorruptData(format!("invalid profile scope_kind `{sk}`")))?;
    let parsed_scope = Scope::from_parts(kind, sid).map_err(StoreError::CorruptData)?;
    Ok(Some(ProfileDoc {
        scope: parsed_scope,
        generated,
        manual,
        revision,
        renderer,
        updated_at,
    }))
}

pub(crate) fn get_extraction_cursor(conn: &Connection, session_id: &str) -> StoreResult<u64> {
    let seq: Option<i64> = conn
        .query_row(
            "SELECT last_event_seq FROM extraction_cursors WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(seq.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
}

pub(crate) fn list_session_digests(
    conn: &Connection,
    scope: &Scope,
    limit: usize,
) -> StoreResult<Vec<SessionDigest>> {
    // Prefer multi-segment `episodes` when present so L1.5 reflects ongoing long-session continuity;
    // fall back to `session_digests` for legacy data.
    let episodes = list_episodes(conn, scope, None, limit, false)?;
    if !episodes.is_empty() {
        return Ok(episodes
            .into_iter()
            .map(|ep| SessionDigest {
                session_id: ep.session_id,
                scope: ep.scope,
                title: ep.title,
                summary: ep.summary,
                ended_at: ep.ended_at,
            })
            .collect());
    }

    let mut stmt = conn.prepare(
        "SELECT session_id, scope_kind, scope_id, title, summary, ended_at
         FROM session_digests
         WHERE scope_kind = ?1 AND scope_id = ?2
         ORDER BY ended_at DESC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![
            scope.kind.as_str(),
            &scope.id,
            i64::try_from(limit).unwrap_or(8)
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for item in rows {
        let (session_id, sk, sid, title, summary, ended_at) = item?;
        if let Some(kind) = ScopeKind::parse(&sk)
            && let Ok(parsed) = Scope::from_parts(kind, sid)
        {
            out.push(SessionDigest {
                session_id,
                scope: parsed,
                title,
                summary,
                ended_at,
            });
        }
    }
    Ok(out)
}

pub(crate) fn list_episodes(
    conn: &Connection,
    scope: &Scope,
    time_range: Option<&TimeRange>,
    limit: usize,
    ascending: bool,
) -> StoreResult<Vec<Episode>> {
    let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
    let order = if ascending {
        "ORDER BY ended_at ASC, id ASC"
    } else {
        "ORDER BY ended_at DESC, id DESC"
    };
    let sql = format!(
        "SELECT id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
                started_at, ended_at, title, summary, created_at
         FROM episodes
         WHERE scope_kind = ?1 AND scope_id = ?2
         {order}
         LIMIT ?3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            params![scope.kind.as_str(), &scope.id, limit],
            map_episode_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for mut ep in rows {
        if let Some(tr) = time_range
            && !episode_matches_time_range(&ep, tr)
        {
            continue;
        }
        ep.record_ids = load_episode_record_ids(conn, &ep.id)?;
        out.push(ep);
    }
    Ok(out)
}

/// Finds episodes in `scope` linked to any of `record_ids` via `episode_records`.
pub(crate) fn find_episodes_for_records(
    conn: &Connection,
    scope: &Scope,
    record_ids: &[String],
) -> StoreResult<Vec<Episode>> {
    if record_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT e.id, e.scope_kind, e.scope_id, e.session_id, e.trigger, e.seq_from, e.seq_to,
                e.started_at, e.ended_at, e.title, e.summary, e.created_at
         FROM episodes e
         JOIN episode_records er ON er.episode_id = e.id
         WHERE er.record_id = ?1 AND e.scope_kind = ?2 AND e.scope_id = ?3
         ORDER BY e.ended_at ASC, e.id ASC",
    )?;
    for rid in record_ids {
        let rows = stmt
            .query_map(
                params![rid, scope.kind.as_str(), &scope.id],
                map_episode_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for mut ep in rows {
            if seen.insert(ep.id.clone()) {
                ep.record_ids = load_episode_record_ids(conn, &ep.id)?;
                out.push(ep);
            }
        }
    }
    out.sort_by(|a, b| a.ended_at.cmp(&b.ended_at).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Fetches ±`radius_per_side` neighboring episodes strictly within `scope` using the
/// `(scope_kind, scope_id, ended_at, id)` composite index (no physical `prev_id/next_id` FKs).
pub(crate) fn adjacent_episodes(
    conn: &Connection,
    scope: &Scope,
    seed_episodes: &[Episode],
    radius_per_side: usize,
) -> StoreResult<Vec<Episode>> {
    if seed_episodes.is_empty() || radius_per_side == 0 {
        return Ok(Vec::new());
    }
    let k = i64::try_from(radius_per_side).unwrap_or(1);
    let mut seen: HashSet<String> = seed_episodes.iter().map(|e| e.id.clone()).collect();
    let mut neighbors: Vec<Episode> = Vec::new();

    let mut prev_stmt = conn.prepare(
        "SELECT id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
                started_at, ended_at, title, summary, created_at
         FROM episodes
         WHERE scope_kind = ?1 AND scope_id = ?2
           AND (ended_at < ?3 OR (ended_at = ?3 AND id < ?4))
         ORDER BY ended_at DESC, id DESC
         LIMIT ?5",
    )?;
    let mut next_stmt = conn.prepare(
        "SELECT id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
                started_at, ended_at, title, summary, created_at
         FROM episodes
         WHERE scope_kind = ?1 AND scope_id = ?2
           AND (ended_at > ?3 OR (ended_at = ?3 AND id > ?4))
         ORDER BY ended_at ASC, id ASC
         LIMIT ?5",
    )?;

    for seed in seed_episodes {
        let prevs = prev_stmt
            .query_map(
                params![scope.kind.as_str(), &scope.id, &seed.ended_at, &seed.id, k],
                map_episode_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for mut ep in prevs {
            if seen.insert(ep.id.clone()) {
                ep.record_ids = load_episode_record_ids(conn, &ep.id)?;
                neighbors.push(ep);
            }
        }
        let nexts = next_stmt
            .query_map(
                params![scope.kind.as_str(), &scope.id, &seed.ended_at, &seed.id, k],
                map_episode_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for mut ep in nexts {
            if seen.insert(ep.id.clone()) {
                ep.record_ids = load_episode_record_ids(conn, &ep.id)?;
                neighbors.push(ep);
            }
        }
    }

    neighbors.sort_by(|a, b| a.ended_at.cmp(&b.ended_at).then_with(|| a.id.cmp(&b.id)));
    Ok(neighbors)
}

/// Returns which of `record_ids` currently supersede at least one existing `status = 'superseded'`
/// predecessor. Physically forgotten predecessors have already been deleted from `records`, so
/// forgotten facts are structurally excluded.
pub(crate) fn find_records_with_superseded_predecessor(
    conn: &Connection,
    record_ids: &[String],
) -> StoreResult<HashSet<String>> {
    let mut out = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT 1 FROM records WHERE superseded_by = ?1 AND status = 'superseded' LIMIT 1",
    )?;
    for id in record_ids {
        let exists: Option<i64> = stmt.query_row(params![id], |r| r.get(0)).optional()?;
        if exists.is_some() {
            out.insert(id.clone());
        }
    }
    Ok(out)
}

/// Loads all `record_usage` rows for active records in `scope`.
pub(crate) fn load_usage_map_for_scope(
    conn: &Connection,
    scope: &Scope,
) -> StoreResult<HashMap<String, RecordUsage>> {
    let mut stmt = conn.prepare(
        "SELECT u.record_id, u.last_used_at, u.use_count
         FROM record_usage u
         JOIN records r ON r.id = u.record_id
         WHERE r.scope_kind = ?1 AND r.scope_id = ?2 AND r.status = 'active'",
    )?;
    let rows = stmt
        .query_map(params![scope.kind.as_str(), &scope.id], |row| {
            Ok(RecordUsage {
                record_id: row.get(0)?,
                last_used_at: row.get(1)?,
                use_count: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().map(|u| (u.record_id.clone(), u)).collect())
}

/// Loads ALL active records in `scope` paired with optional `RecordUsage` (no 300-row truncation)
/// so multi-bucket `dream` consolidation can inspect aging tail records.
pub(crate) fn list_active_records_with_usage(
    conn: &Connection,
    scope: &Scope,
) -> StoreResult<Vec<(MemoryRecord, Option<RecordUsage>)>> {
    let records = list_records(conn, Some(scope), Some(RecordStatus::Active), usize::MAX)?;
    let usage_map = load_usage_map_for_scope(conn, scope)?;
    Ok(records
        .into_iter()
        .map(|rec| {
            let u = usage_map.get(&rec.id).cloned();
            (rec, u)
        })
        .collect())
}

/// Finds active record IDs belonging to crowded `topic` clusters (`>= min_cluster_size`) across
/// the ENTIRE scope history (no 300-row recency cutoff).
pub(crate) fn list_crowded_cluster_record_ids(
    conn: &Connection,
    scope: &Scope,
    min_cluster_size: usize,
    limit: usize,
) -> StoreResult<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let min_n = i64::try_from(min_cluster_size.max(2)).unwrap_or(3);
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // Oldest-updated crowded topics first so legacy clusters never starve.
    let mut topic_stmt = conn.prepare(
        "SELECT LOWER(TRIM(topic)) AS norm_topic, COUNT(*) AS cnt, MIN(updated_at) AS oldest
         FROM records
         WHERE scope_kind = ?1 AND scope_id = ?2
           AND status = 'active'
           AND topic IS NOT NULL AND TRIM(topic) != ''
         GROUP BY LOWER(TRIM(topic))
         HAVING cnt >= ?3
         ORDER BY cnt DESC, oldest ASC
         LIMIT 16",
    )?;
    let topics: Vec<String> = topic_stmt
        .query_map(params![scope.kind.as_str(), &scope.id, min_n], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(topic_stmt);

    let mut topic_recs = conn.prepare(
        "SELECT id FROM records
         WHERE scope_kind = ?1 AND scope_id = ?2
           AND status = 'active'
           AND LOWER(TRIM(topic)) = ?3
         ORDER BY updated_at ASC
         LIMIT 12",
    )?;
    for topic in topics {
        let ids = topic_recs
            .query_map(params![scope.kind.as_str(), &scope.id, topic], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            if seen.insert(id.clone()) {
                out.push(id);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

fn load_episode_record_ids(conn: &Connection, episode_id: &str) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT record_id FROM episode_records WHERE episode_id = ?1 ORDER BY record_id ASC",
    )?;
    let ids = stmt
        .query_map(params![episode_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn episode_matches_time_range(ep: &Episode, tr: &TimeRange) -> bool {
    if tr.is_empty() {
        return true;
    }
    if let Some(ref from) = tr.from
        && ep.ended_at.as_str() < from.as_str()
    {
        return false;
    }
    if let Some(ref to) = tr.to
        && ep.started_at.as_str() > to.as_str()
    {
        return false;
    }
    true
}

pub(crate) fn get_session_binding(
    conn: &Connection,
    session_id: &str,
) -> StoreResult<Option<SessionBinding>> {
    let row = conn
        .query_row(
            "SELECT session_id, root_session_id, owner_kind, surface, counterpart, project_key,
                    updated_at
             FROM session_bindings WHERE session_id = ?1",
            params![session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        session_id,
        root_session_id,
        owner_raw,
        surface_raw,
        counterpart,
        project_key,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let owner_kind = OwnerKind::from_stored(&owner_raw)
        .ok_or_else(|| StoreError::CorruptData(format!("invalid owner_kind `{owner_raw}`")))?;
    let surface = surface_raw.as_deref().and_then(SurfaceKind::parse);
    Ok(Some(SessionBinding {
        session_id,
        root_session_id,
        owner_kind,
        surface,
        counterpart,
        project_key,
        updated_at,
    }))
}

pub(crate) fn list_user_root_session_bindings(
    conn: &Connection,
    limit: usize,
) -> StoreResult<Vec<SessionBinding>> {
    let limit = i64::try_from(limit.max(1)).unwrap_or(500);
    let mut stmt = conn.prepare(
        "SELECT session_id, root_session_id, owner_kind, surface, counterpart, project_key, updated_at
         FROM session_bindings
         WHERE owner_kind = 'user' AND session_id = root_session_id
         ORDER BY updated_at ASC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (
        session_id,
        root_session_id,
        owner_raw,
        surface_raw,
        counterpart,
        project_key,
        updated_at,
    ) in rows
    {
        let Some(owner_kind) = OwnerKind::from_stored(&owner_raw) else {
            continue;
        };
        out.push(SessionBinding {
            session_id,
            root_session_id,
            owner_kind,
            surface: surface_raw.as_deref().and_then(SurfaceKind::parse),
            counterpart,
            project_key,
            updated_at,
        });
    }
    Ok(out)
}

pub(crate) fn list_suppressed_ranges(
    conn: &Connection,
    session_id: &str,
) -> StoreResult<Vec<(u64, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT seq_from, seq_to FROM suppressed_ranges WHERE session_id = ?1 ORDER BY seq_from ASC",
    )?;
    let rows = stmt
        .query_map(params![session_id], |row| {
            let from: i64 = row.get(0)?;
            let to: i64 = row.get(1)?;
            Ok((
                u64::try_from(from).unwrap_or(0),
                u64::try_from(to).unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn list_extraction_runs_since(
    conn: &Connection,
    since_rfc3339: &str,
    limit: usize,
) -> StoreResult<Vec<ExtractionRun>> {
    let mut stmt = conn.prepare(
        "SELECT id, at, trigger, session_id, input_tokens, cached_tokens, output_tokens,
                ops_applied, ops_dropped, extractor_version, error
         FROM extraction_runs
         WHERE at >= ?1
         ORDER BY at DESC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(
            params![since_rfc3339, i64::try_from(limit).unwrap_or(500)],
            |row| {
                Ok(ExtractionRun {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    trigger: row.get(2)?,
                    session_id: row.get(3)?,
                    input_tokens: row.get(4)?,
                    cached_tokens: row.get(5)?,
                    output_tokens: row.get(6)?,
                    ops_applied: row.get(7)?,
                    ops_dropped: row.get(8)?,
                    extractor_version: row.get(9)?,
                    error: row.get(10)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn list_audit_log(
    conn: &Connection,
    record_id: Option<&str>,
    limit: usize,
) -> StoreResult<Vec<AuditEntry>> {
    let limit = i64::try_from(limit.max(1)).unwrap_or(200);
    let rows = match record_id {
        Some(rid) => {
            let mut stmt = conn.prepare(
                "SELECT seq, at, actor, op, record_id, before, after, extractor_version, reason
                 FROM audit_log WHERE record_id = ?1 ORDER BY seq DESC LIMIT ?2",
            )?;
            stmt.query_map(params![rid, limit], map_audit_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        },
        None => {
            let mut stmt = conn.prepare(
                "SELECT seq, at, actor, op, record_id, before, after, extractor_version, reason
                 FROM audit_log ORDER BY seq DESC LIMIT ?1",
            )?;
            stmt.query_map(params![limit], map_audit_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        },
    };
    Ok(rows)
}

pub(crate) fn list_scope_stats(conn: &Connection) -> StoreResult<Vec<ScopeStats>> {
    let mut stmt = conn.prepare(
        "SELECT scope_kind, scope_id, status, COUNT(*)
         FROM records
         GROUP BY scope_kind, scope_id, status
         ORDER BY scope_kind ASC, scope_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut grouped: HashMap<(ScopeKind, String), ScopeStats> = HashMap::new();
    for item in rows {
        let (sk, sid, st, cnt) = item?;
        let Some(kind) = ScopeKind::parse(&sk) else {
            continue;
        };
        let Ok(scope) = Scope::from_parts(kind, sid.clone()) else {
            continue;
        };
        let entry = grouped.entry((kind, sid)).or_insert_with(|| ScopeStats {
            scope,
            active_count: 0,
            pending_count: 0,
            stale_count: 0,
            superseded_count: 0,
            archived_count: 0,
        });
        let n = usize::try_from(cnt).unwrap_or(0);
        match RecordStatus::parse(&st) {
            Some(RecordStatus::Active) => entry.active_count += n,
            Some(RecordStatus::Pending) => entry.pending_count += n,
            Some(RecordStatus::Stale) => entry.stale_count += n,
            Some(RecordStatus::Superseded) => entry.superseded_count += n,
            Some(RecordStatus::Archived) => entry.archived_count += n,
            None => {},
        }
    }
    let mut out: Vec<ScopeStats> = grouped.into_values().collect();
    out.sort_by(|a, b| a.scope.cmp(&b.scope));
    Ok(out)
}

pub(crate) fn list_pending_promotions(conn: &Connection) -> StoreResult<Vec<PendingPromotion>> {
    let mut stmt = conn.prepare(
        "SELECT id, target, scope_kind, scope_id, topic, suggested_text, source_record_ids_json,
                status, created_at
         FROM pending_promotions
         WHERE status = 'pending'
         ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let (id, target_s, sk, sid, topic, suggested_text, src_json, status, created_at) = item?;
        let Some(target) = PromotionTarget::parse(&target_s) else {
            continue;
        };
        let Some(kind) = ScopeKind::parse(&sk) else {
            continue;
        };
        let Ok(source_scope) = Scope::from_parts(kind, sid) else {
            continue;
        };
        let source_record_ids: Vec<String> = serde_json::from_str(&src_json).unwrap_or_default();
        out.push(PendingPromotion {
            id,
            target,
            source_scope,
            topic,
            suggested_text,
            source_record_ids,
            status,
            created_at,
        });
    }
    Ok(out)
}

pub(crate) fn list_stale_inferred_project_record_ids(
    conn: &Connection,
    cutoff_rfc3339: &str,
) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT r.id
         FROM records r
         LEFT JOIN record_usage u ON u.record_id = r.id
         WHERE r.scope_kind = 'project'
           AND r.origin = 'inferred'
           AND r.sensitive = 0
           AND r.status = 'active'
           AND COALESCE(u.last_used_at, r.updated_at) < ?1",
    )?;
    let ids = stmt
        .query_map(params![cutoff_rfc3339], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// Lists active non-sensitive `inferred` records that are either `event` or belong to `person`/`group`
/// scopes and have not been used/updated since `cutoff_rfc3339` (permanently exempts `manual`,
/// `sensitive`, and `explicit` core records).
pub(crate) fn list_stale_ephemeral_record_ids(
    conn: &Connection,
    scope: &Scope,
    cutoff_rfc3339: &str,
) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT r.id
         FROM records r
         LEFT JOIN record_usage u ON u.record_id = r.id
         WHERE r.scope_kind = ?1 AND r.scope_id = ?2
           AND r.status = 'active'
           AND r.origin = 'inferred'
           AND r.sensitive = 0
           AND (r.kind = 'event' OR r.scope_kind IN ('person', 'group'))
           AND COALESCE(u.last_used_at, r.updated_at) < ?3",
    )?;
    let ids = stmt
        .query_map(
            params![scope.kind.as_str(), &scope.id, cutoff_rfc3339],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// Lists active records whose `valid_until` timestamp is already strictly in the past.
pub(crate) fn list_expired_valid_until_record_ids(
    conn: &Connection,
    scope: &Scope,
    now_rfc3339: &str,
) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id
         FROM records
         WHERE scope_kind = ?1 AND scope_id = ?2
           AND status = 'active'
           AND valid_until IS NOT NULL AND valid_until != '' AND valid_until < ?3",
    )?;
    let ids = stmt
        .query_map(
            params![scope.kind.as_str(), &scope.id, now_rfc3339],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

pub(crate) fn load_evidence(conn: &Connection, record_id: &str) -> StoreResult<Vec<EvidenceRef>> {
    let mut stmt = conn.prepare(
        "SELECT session_id, message_id, role, event_seq FROM record_evidence WHERE record_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![record_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (session_id, message_id, role_str, seq_opt) in rows {
        if let Some(role) = EvidenceRole::parse(&role_str) {
            out.push(EvidenceRef {
                session_id,
                message_id,
                role,
                event_seq: seq_opt.and_then(|s| u64::try_from(s).ok()),
            });
        }
    }
    Ok(out)
}

pub(crate) fn load_code_refs(conn: &Connection, record_id: &str) -> StoreResult<Vec<CodeRef>> {
    let mut stmt = conn
        .prepare("SELECT path, symbol, snippet_hash FROM record_code_refs WHERE record_id = ?1")?;
    let rows = stmt
        .query_map(params![record_id], |row| {
            Ok(CodeRef {
                path: row.get(0)?,
                symbol: row.get(1)?,
                snippet_hash: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn map_record_row(row: &Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let sk: String = row.get(1)?;
    let sid: String = row.get(2)?;
    let kind_s: String = row.get(3)?;
    let origin_s: String = row.get(6)?;
    let status_s: String = row.get(7)?;
    let sensitive_i: i64 = row.get(8)?;

    let scope_kind = ScopeKind::parse(&sk).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown scope_kind `{sk}`"),
            )),
        )
    })?;
    let scope = Scope::from_parts(scope_kind, sid).map_err(|msg| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
        )
    })?;
    let kind = RecordKind::parse(&kind_s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown record kind `{kind_s}`"),
            )),
        )
    })?;
    let origin = RecordOrigin::parse(&origin_s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown record origin `{origin_s}`"),
            )),
        )
    })?;
    let status = RecordStatus::parse(&status_s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            7,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown record status `{status_s}`"),
            )),
        )
    })?;

    Ok(MemoryRecord {
        id: row.get(0)?,
        scope,
        kind,
        topic: row.get(4)?,
        content: row.get(5)?,
        origin,
        status,
        sensitive: sensitive_i != 0,
        superseded_by: row.get(9)?,
        occurred_at: row.get(10)?,
        valid_from: row.get(11)?,
        valid_until: row.get(12)?,
        revision: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        evidence: Vec::new(),
        code_refs: Vec::new(),
    })
}

fn map_audit_row(row: &Row<'_>) -> rusqlite::Result<AuditEntry> {
    let op_s: String = row.get(3)?;
    let op = AuditOp::parse(&op_s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown audit op `{op_s}`"),
            )),
        )
    })?;
    Ok(AuditEntry {
        seq: row.get(0)?,
        at: row.get(1)?,
        actor: row.get(2)?,
        op,
        record_id: row.get(4)?,
        before: row.get(5)?,
        after: row.get(6)?,
        extractor_version: row.get(7)?,
        reason: row.get(8)?,
    })
}

fn map_episode_row(row: &Row<'_>) -> rusqlite::Result<Episode> {
    let sk: String = row.get(1)?;
    let sid: String = row.get(2)?;
    let scope_kind = ScopeKind::parse(&sk).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown episode scope_kind `{sk}`"),
            )),
        )
    })?;
    let scope = Scope::from_parts(scope_kind, sid).map_err(|msg| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
        )
    })?;
    let seq_from: i64 = row.get(5)?;
    let seq_to: i64 = row.get(6)?;
    Ok(Episode {
        id: row.get(0)?,
        scope,
        session_id: row.get(3)?,
        trigger: row.get(4)?,
        seq_from: u64::try_from(seq_from).unwrap_or(0),
        seq_to: u64::try_from(seq_to).unwrap_or(0),
        started_at: row.get(7)?,
        ended_at: row.get(8)?,
        title: row.get(9)?,
        summary: row.get(10)?,
        created_at: row.get(11)?,
        record_ids: Vec::new(),
    })
}
