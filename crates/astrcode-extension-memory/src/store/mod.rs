//! Multi-database SQLite store manager (`memory.db` global + lazy `projects/<key>/memory.db`),
//! JSONL export/import, idle project eviction, and Windows-safe project cleanup (§5).

pub(crate) mod reader;
pub(crate) mod schema;
pub(crate) mod writer;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::{Mutex, RwLock};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{
    model::{
        CodeRef, Episode, EvidenceRef, EvidenceRole, MemoryRecord, ProfileDoc, RecordKind,
        RecordOrigin, RecordStatus, Scope, now_rfc3339,
    },
    retrieval::vector_cache::VectorCache,
    store::{
        reader::{
            StoreError, StoreResult, get_profile, list_episodes, list_records, open_read_only,
        },
        schema::CURRENT_SCHEMA_VERSION,
        writer::{DbWriter, WriteCommand},
    },
};

pub(crate) struct DbHandle {
    db_path: PathBuf,
    writer: DbWriter,
    last_used: Mutex<Instant>,
    /// Coordinates read-only SQLite connections against project directory removal so Windows
    /// never fails `remove_dir_all` with a sharing violation while a reader holds the DB open.
    io_gate: tokio::sync::RwLock<()>,
}

impl DbHandle {
    pub(crate) fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub(crate) fn writer(&self) -> &DbWriter {
        &self.writer
    }

    pub(crate) fn touch(&self) {
        *self.last_used.lock() = Instant::now();
    }

    pub(crate) fn idle_elapsed(&self) -> Duration {
        self.last_used.lock().elapsed()
    }
}

pub(crate) struct StoreManager {
    data_root: PathBuf,
    global: Arc<DbHandle>,
    projects: RwLock<HashMap<String, Arc<DbHandle>>>,
    /// Serializes opening, evicting, and deleting project databases without holding `projects`
    /// across `.await` points.
    project_lifecycle_gate: tokio::sync::Mutex<()>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ImportSummary {
    pub records_imported: usize,
    pub scopes_touched: Vec<String>,
}

impl StoreManager {
    pub(crate) fn open(data_root: PathBuf) -> StoreResult<Self> {
        std::fs::create_dir_all(&data_root)?;
        // On Windows, `canonicalize` yields a verbatim extended-length path (`\\?\...`),
        // preventing SQLite's `memory.db-wal` / `memory.db-shm` from failing with `SQLITE_CANTOPEN`
        // when `<data_root>/projects/<project_key>/memory.db` exceeds 260-char MAX_PATH.
        #[cfg(windows)]
        let data_root = std::fs::canonicalize(&data_root).unwrap_or(data_root);
        let global_path = data_root.join("memory.db");
        let writer = DbWriter::spawn(global_path.clone(), true, Arc::new(VectorCache::default()))?;
        let global = Arc::new(DbHandle {
            db_path: global_path,
            writer,
            last_used: Mutex::new(Instant::now()),
            io_gate: tokio::sync::RwLock::new(()),
        });
        Ok(Self {
            data_root,
            global,
            projects: RwLock::new(HashMap::new()),
            project_lifecycle_gate: tokio::sync::Mutex::new(()),
        })
    }

    pub(crate) fn global(&self) -> &Arc<DbHandle> {
        &self.global
    }

    pub(crate) fn project_dir(&self, project_key: &str) -> PathBuf {
        self.data_root.join("projects").join(project_key)
    }

    pub(crate) fn project_db_path(&self, project_key: &str) -> PathBuf {
        self.project_dir(project_key).join("memory.db")
    }

    /// Opens (or creates) the SQLite database for `project_key`.
    pub(crate) async fn open_project(&self, project_key: &str) -> StoreResult<Arc<DbHandle>> {
        validate_project_key(project_key)?;
        if let Some(existing) = self.projects.read().get(project_key).cloned() {
            existing.touch();
            return Ok(existing);
        }

        let _gate = self.project_lifecycle_gate.lock().await;
        if let Some(existing) = self.projects.read().get(project_key).cloned() {
            existing.touch();
            return Ok(existing);
        }

        let db_path = self.project_db_path(project_key);
        let db_path_clone = db_path.clone();
        let writer = tokio::task::spawn_blocking(move || {
            DbWriter::spawn(db_path_clone, false, Arc::new(VectorCache::default()))
        })
        .await
        .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))??;

        let handle = Arc::new(DbHandle {
            db_path,
            writer,
            last_used: Mutex::new(Instant::now()),
            io_gate: tokio::sync::RwLock::new(()),
        });
        self.projects
            .write()
            .insert(project_key.to_owned(), Arc::clone(&handle));
        Ok(handle)
    }

    /// Opens the project database only if it already exists on disk (avoids creating empty DBs
    /// for projects that have never written a memory record).
    pub(crate) async fn open_project_if_exists(
        &self,
        project_key: &str,
    ) -> StoreResult<Option<Arc<DbHandle>>> {
        validate_project_key(project_key)?;
        if let Some(existing) = self.projects.read().get(project_key).cloned() {
            existing.touch();
            return Ok(Some(existing));
        }
        if !self.project_db_path(project_key).exists() {
            return Ok(None);
        }
        self.open_project(project_key).await.map(Some)
    }

    pub(crate) async fn handle_for_scope(
        &self,
        scope: &Scope,
        create_if_missing: bool,
    ) -> StoreResult<Option<Arc<DbHandle>>> {
        if !scope.kind.lives_in_project_db() {
            self.global.touch();
            return Ok(Some(Arc::clone(&self.global)));
        }
        if create_if_missing {
            self.open_project(&scope.id).await.map(Some)
        } else {
            self.open_project_if_exists(&scope.id).await
        }
    }

    /// Executes a read-only SQLite closure on a short-lived WAL connection off the async runtime.
    pub(crate) async fn read<T, F>(&self, handle: &Arc<DbHandle>, f: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
    {
        handle.touch();
        let _read_guard = handle.io_gate.read().await;
        let path = handle.db_path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let conn = open_read_only(&path)?;
            f(&conn)
        })
        .await
        .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?
    }

    pub(crate) async fn read_global<T, F>(&self, f: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
    {
        self.read(&self.global, f).await
    }

    /// Lists all `project_key` directories under `<data_root>/projects/` that hold a `memory.db`.
    pub(crate) fn list_project_keys(&self) -> StoreResult<Vec<String>> {
        let projects_root = self.data_root.join("projects");
        if !projects_root.exists() {
            return Ok(Vec::new());
        }
        let mut keys = Vec::new();
        for entry in std::fs::read_dir(projects_root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.path().join("memory.db").exists()
                && let Some(name) = entry.file_name().to_str()
            {
                keys.push(name.to_owned());
            }
        }
        keys.sort();
        Ok(keys)
    }

    /// Closes any open SQLite writer for `project_key` and deletes its project memory directory.
    /// Closing before removal guarantees Windows does not fail with sharing violations (§5.4).
    pub(crate) async fn delete_project_memory(&self, project_key: &str) -> StoreResult<bool> {
        validate_project_key(project_key)?;
        let _gate = self.project_lifecycle_gate.lock().await;
        let handle = self.projects.write().remove(project_key);
        if let Some(handle) = handle {
            // Drain active read-only connections and shut down the writer before removing files.
            let _write_guard = handle.io_gate.write().await;
            handle.writer.shutdown().await;
            drop(_write_guard);
            drop(handle);
        }
        let dir = self.project_dir(project_key);
        if !dir.exists() {
            return Ok(false);
        }
        let dir_clone = dir.clone();
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir_clone))
            .await
            .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))??;
        tracing::info!(project_key, "deleted project memory database directory");
        Ok(true)
    }

    /// Closes idle project databases that have no active sessions so file handles are released.
    pub(crate) async fn evict_idle_projects(
        &self,
        max_idle: Duration,
        active_project_keys: &HashSet<String>,
    ) -> usize {
        let _gate = self.project_lifecycle_gate.lock().await;
        let to_evict: Vec<(String, Arc<DbHandle>)> = {
            let mut map = self.projects.write();
            let keys: Vec<String> = map
                .iter()
                .filter(|(k, h)| !active_project_keys.contains(*k) && h.idle_elapsed() >= max_idle)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k).map(|h| (k, h)))
                .collect()
        };
        let count = to_evict.len();
        for (key, handle) in to_evict {
            handle.writer.shutdown().await;
            tracing::debug!(project_key = %key, "evicted idle project memory database");
        }
        count
    }

    /// Drains all database writer queues and checkpoints WAL files cleanly on plugin shutdown.
    pub(crate) async fn shutdown(&self) {
        let _gate = self.project_lifecycle_gate.lock().await;
        let project_handles: Vec<Arc<DbHandle>> =
            self.projects.write().drain().map(|(_, h)| h).collect();
        for handle in project_handles {
            handle.writer.shutdown().await;
        }
        self.global.writer.shutdown().await;
    }

    /// Rebuilds FTS5 indexes on any open DB whose tokenizer version changed, driven by the
    /// lifecycle-managed pipeline worker (no detached tasks, §5.2).
    pub(crate) async fn rebuild_pending_fts_indices(&self) {
        let mut targets: Vec<(String, Arc<DbHandle>)> = Vec::new();
        if self.global.writer.is_fts_rebuilding() {
            targets.push(("global".to_owned(), Arc::clone(&self.global)));
        }
        {
            let map = self.projects.read();
            for (key, handle) in map.iter() {
                if handle.writer.is_fts_rebuilding() {
                    targets.push((key.clone(), Arc::clone(handle)));
                }
            }
        }
        for (label, handle) in targets {
            tracing::info!(db = %label, "tokenizer version changed; rebuilding FTS5 index");
            match handle
                .writer
                .send_and_wait(|reply| WriteCommand::RebuildFts { reply })
                .await
            {
                Ok(count) => {
                    tracing::info!(db = %label, indexed = count, "completed FTS5 index rebuild");
                },
                Err(error) => {
                    tracing::error!(db = %label, %error, "FTS5 index rebuild failed");
                },
            }
        }
    }

    /// Hard-forgets a record and scrubs any dream `pending_promotions` in `global.db` that copied
    /// its content (`source_record_ids_json`), guaranteeing zero residual text (§4.3).
    pub(crate) async fn forget_record(
        &self,
        handle: &Arc<DbHandle>,
        id: &str,
        actor: &str,
        profile_budget: usize,
    ) -> StoreResult<Option<Scope>> {
        let id_owned = id.to_owned();
        let actor_owned = actor.to_owned();
        let scope = handle
            .writer
            .send_and_wait(|reply| WriteCommand::Forget {
                id: id_owned,
                actor: actor_owned,
                profile_budget,
                reply,
            })
            .await?;
        if scope.is_some() {
            let rid = id.to_owned();
            if let Err(error) = self
                .global
                .writer
                .send_and_wait(|reply| WriteCommand::DeletePromotionsForRecord {
                    record_id: rid,
                    reply,
                })
                .await
            {
                tracing::warn!(record_id = id, %error, "failed to scrub pending promotions after forget");
            }
        }
        Ok(scope)
    }

    /// Exports one scope (records + evidence + code_refs + profile) to versioned JSONL (§5.5).
    pub(crate) async fn export_scope_jsonl(&self, scope: &Scope) -> StoreResult<String> {
        let mut lines = Vec::new();
        let header = ExportLine::Meta {
            schema_version: CURRENT_SCHEMA_VERSION,
            scope: scope.display_label(),
            exported_at: now_rfc3339(),
        };
        lines.push(serde_json::to_string(&header)?);

        let Some(handle) = self.handle_for_scope(scope, false).await? else {
            return Ok(lines.join("\n"));
        };
        let scope_clone = scope.clone();
        let (records, profile, episodes) = self
            .read(&handle, move |conn| {
                let records = list_records(conn, Some(&scope_clone), None, usize::MAX)?;
                let profile = get_profile(conn, &scope_clone)?;
                let episodes = list_episodes(conn, &scope_clone, None, usize::MAX, true)?;
                Ok((records, profile, episodes))
            })
            .await?;

        if let Some(p) = profile {
            lines.push(serde_json::to_string(&ExportLine::Profile(
                ExportProfile::from_domain(&p),
            ))?);
        }
        for rec in &records {
            lines.push(serde_json::to_string(&ExportLine::Record(Box::new(
                ExportRecord::from_domain(rec),
            )))?);
        }
        for ep in &episodes {
            lines.push(serde_json::to_string(&ExportLine::Episode(
                ExportEpisode::from_domain(ep),
            ))?);
        }
        Ok(lines.join("\n"))
    }

    /// Imports versioned JSONL idempotently through the normal per-DB writer queues (§5.5).
    pub(crate) async fn import_jsonl(
        &self,
        jsonl: &str,
        actor: &str,
        owner_budget: usize,
        project_budget: usize,
        entity_budget: usize,
    ) -> StoreResult<ImportSummary> {
        let mut global_records = Vec::new();
        let mut global_profiles = Vec::new();
        let mut global_episodes = Vec::new();
        let mut project_records: HashMap<String, Vec<MemoryRecord>> = HashMap::new();
        let mut project_profiles: HashMap<String, Vec<ProfileDoc>> = HashMap::new();
        let mut project_episodes: HashMap<String, Vec<Episode>> = HashMap::new();
        let mut scopes_touched = HashSet::new();

        for (idx, raw_line) in jsonl.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let line: ExportLine = serde_json::from_str(trimmed).map_err(|e| {
                StoreError::InvalidInput(format!("invalid JSONL at line {}: {e}", idx + 1))
            })?;
            match line {
                ExportLine::Meta { schema_version, .. } => {
                    if schema_version > CURRENT_SCHEMA_VERSION {
                        return Err(StoreError::InvalidInput(format!(
                            "export schemaVersion {schema_version} exceeds supported {CURRENT_SCHEMA_VERSION}"
                        )));
                    }
                },
                ExportLine::Profile(p) => {
                    let doc = p.into_domain().map_err(StoreError::InvalidInput)?;
                    scopes_touched.insert(doc.scope.display_label());
                    if doc.scope.kind.lives_in_project_db() {
                        project_profiles
                            .entry(doc.scope.id.clone())
                            .or_default()
                            .push(doc);
                    } else {
                        global_profiles.push(doc);
                    }
                },
                ExportLine::Record(r) => {
                    let rec = r.into_domain().map_err(StoreError::InvalidInput)?;
                    scopes_touched.insert(rec.scope.display_label());
                    if rec.scope.kind.lives_in_project_db() {
                        project_records
                            .entry(rec.scope.id.clone())
                            .or_default()
                            .push(rec);
                    } else {
                        global_records.push(rec);
                    }
                },
                ExportLine::Episode(ep) => {
                    let dom = ep.into_domain().map_err(StoreError::InvalidInput)?;
                    scopes_touched.insert(dom.scope.display_label());
                    if dom.scope.kind.lives_in_project_db() {
                        project_episodes
                            .entry(dom.scope.id.clone())
                            .or_default()
                            .push(dom);
                    } else {
                        global_episodes.push(dom);
                    }
                },
            }
        }

        let mut total_imported = 0usize;
        if !global_records.is_empty() || !global_profiles.is_empty() || !global_episodes.is_empty()
        {
            let budget = owner_budget.max(entity_budget);
            let actor_s = actor.to_owned();
            total_imported += self
                .global
                .writer
                .send_and_wait(|reply| WriteCommand::ImportData {
                    records: global_records,
                    profiles: global_profiles,
                    episodes: global_episodes,
                    actor: actor_s,
                    profile_budget: budget,
                    reply,
                })
                .await?;
        }

        let mut all_project_keys: HashSet<String> = project_records.keys().cloned().collect();
        all_project_keys.extend(project_profiles.keys().cloned());
        all_project_keys.extend(project_episodes.keys().cloned());
        for key in all_project_keys {
            let handle = self.open_project(&key).await?;
            let recs = project_records.remove(&key).unwrap_or_default();
            let profs = project_profiles.remove(&key).unwrap_or_default();
            let eps = project_episodes.remove(&key).unwrap_or_default();
            let actor_s = actor.to_owned();
            total_imported += handle
                .writer
                .send_and_wait(|reply| WriteCommand::ImportData {
                    records: recs,
                    profiles: profs,
                    episodes: eps,
                    actor: actor_s,
                    profile_budget: project_budget,
                    reply,
                })
                .await?;
        }

        let mut scopes: Vec<String> = scopes_touched.into_iter().collect();
        scopes.sort();
        Ok(ImportSummary {
            records_imported: total_imported,
            scopes_touched: scopes,
        })
    }
}

fn validate_project_key(project_key: &str) -> StoreResult<()> {
    let trimmed = project_key.trim();
    if trimmed.is_empty()
        || trimmed != project_key
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err(StoreError::InvalidInput(format!(
            "invalid project_key `{project_key}`"
        )));
    }
    Ok(())
}

// ===== JSONL Export / Import Wire Format (versioned persistence boundary) =====

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ExportLine {
    Meta {
        #[serde(rename = "schemaVersion")]
        schema_version: i32,
        scope: String,
        #[serde(rename = "exportedAt")]
        exported_at: String,
    },
    Profile(ExportProfile),
    Record(Box<ExportRecord>),
    Episode(ExportEpisode),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportProfile {
    scope: String,
    generated: String,
    manual: String,
    revision: i64,
    renderer: String,
    updated_at: String,
}

impl ExportProfile {
    fn from_domain(p: &ProfileDoc) -> Self {
        Self {
            scope: p.scope.display_label(),
            generated: p.generated.clone(),
            manual: p.manual.clone(),
            revision: p.revision,
            renderer: p.renderer.clone(),
            updated_at: p.updated_at.clone(),
        }
    }

    fn into_domain(self) -> Result<ProfileDoc, String> {
        Ok(ProfileDoc {
            scope: Scope::parse_wire(&self.scope)?,
            generated: self.generated,
            manual: self.manual,
            revision: self.revision,
            renderer: self.renderer,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportEvidence {
    session_id: String,
    message_id: String,
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event_seq: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportCodeRef {
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snippet_hash: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportRecord {
    id: String,
    scope: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    content: String,
    origin: String,
    status: String,
    #[serde(default)]
    sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurred_at: Option<String>,
    valid_from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_until: Option<String>,
    revision: i64,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    evidence: Vec<ExportEvidence>,
    #[serde(default)]
    code_refs: Vec<ExportCodeRef>,
}

impl ExportRecord {
    fn from_domain(r: &MemoryRecord) -> Self {
        Self {
            id: r.id.clone(),
            scope: r.scope.display_label(),
            kind: r.kind.as_str().to_owned(),
            topic: r.topic.clone(),
            content: r.content.clone(),
            origin: r.origin.as_str().to_owned(),
            status: r.status.as_str().to_owned(),
            sensitive: r.sensitive,
            superseded_by: r.superseded_by.clone(),
            occurred_at: r.occurred_at.clone(),
            valid_from: r.valid_from.clone(),
            valid_until: r.valid_until.clone(),
            revision: r.revision,
            created_at: r.created_at.clone(),
            updated_at: r.updated_at.clone(),
            evidence: r
                .evidence
                .iter()
                .map(|e| ExportEvidence {
                    session_id: e.session_id.clone(),
                    message_id: e.message_id.clone(),
                    role: e.role.as_str().to_owned(),
                    event_seq: e.event_seq,
                })
                .collect(),
            code_refs: r
                .code_refs
                .iter()
                .map(|c| ExportCodeRef {
                    path: c.path.clone(),
                    symbol: c.symbol.clone(),
                    snippet_hash: c.snippet_hash.clone(),
                })
                .collect(),
        }
    }

    fn into_domain(self) -> Result<MemoryRecord, String> {
        let scope = Scope::parse_wire(&self.scope)?;
        let kind = RecordKind::parse(&self.kind)
            .ok_or_else(|| format!("unknown record kind `{}`", self.kind))?;
        let origin = RecordOrigin::parse(&self.origin)
            .ok_or_else(|| format!("unknown record origin `{}`", self.origin))?;
        let status = RecordStatus::parse(&self.status)
            .ok_or_else(|| format!("unknown record status `{}`", self.status))?;
        let mut evidence = Vec::with_capacity(self.evidence.len());
        for ev in self.evidence {
            let role = EvidenceRole::parse(&ev.role)
                .ok_or_else(|| format!("unknown evidence role `{}`", ev.role))?;
            evidence.push(EvidenceRef {
                session_id: ev.session_id,
                message_id: ev.message_id,
                role,
                event_seq: ev.event_seq,
            });
        }
        let code_refs = self
            .code_refs
            .into_iter()
            .map(|c| CodeRef {
                path: c.path,
                symbol: c.symbol,
                snippet_hash: c.snippet_hash,
            })
            .collect();
        Ok(MemoryRecord {
            id: self.id,
            scope,
            kind,
            topic: self.topic,
            content: self.content,
            origin,
            status,
            sensitive: self.sensitive,
            superseded_by: self.superseded_by,
            occurred_at: self.occurred_at,
            valid_from: self.valid_from,
            valid_until: self.valid_until,
            revision: self.revision,
            created_at: self.created_at,
            updated_at: self.updated_at,
            evidence,
            code_refs,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportEpisode {
    id: String,
    scope: String,
    session_id: String,
    trigger: String,
    #[serde(default)]
    seq_from: u64,
    #[serde(default)]
    seq_to: u64,
    started_at: String,
    ended_at: String,
    title: String,
    summary: String,
    created_at: String,
    #[serde(default)]
    record_ids: Vec<String>,
}

impl ExportEpisode {
    fn from_domain(ep: &Episode) -> Self {
        Self {
            id: ep.id.clone(),
            scope: ep.scope.display_label(),
            session_id: ep.session_id.clone(),
            trigger: ep.trigger.clone(),
            seq_from: ep.seq_from,
            seq_to: ep.seq_to,
            started_at: ep.started_at.clone(),
            ended_at: ep.ended_at.clone(),
            title: ep.title.clone(),
            summary: ep.summary.clone(),
            created_at: ep.created_at.clone(),
            record_ids: ep.record_ids.clone(),
        }
    }

    fn into_domain(self) -> Result<Episode, String> {
        Ok(Episode {
            id: self.id,
            scope: Scope::parse_wire(&self.scope)?,
            session_id: self.session_id,
            trigger: self.trigger,
            seq_from: self.seq_from,
            seq_to: self.seq_to,
            started_at: self.started_at,
            ended_at: self.ended_at,
            title: self.title,
            summary: self.summary,
            created_at: self.created_at,
            record_ids: self.record_ids,
        })
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        model::{AuditOp, RecordKind, RecordOrigin, RecordStatus},
        policy::DETERMINISTIC_RENDERER_VERSION,
        retrieval::tokenizer::{QueryColumn, tokenize_query},
        store::{
            reader::{
                fts_doc_count, fts_term_doc_freqs, get_profile, get_record, list_audit_log,
                load_supersede_history, search_fts_top_k,
            },
            schema::SchemaError,
            writer::{ApplyBatchRequest, BatchWriteOp, NewRecordInput},
        },
    };

    #[tokio::test]
    async fn sqlite_fts5_contentless_delete_vocab_forget_occ_and_version_guard_work() {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();
        let global = Arc::clone(store.global());

        // 1. Insert two records via writer and verify FTS5 + fts5vocab('col').
        let add_res = global
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: Some(0),
                    expected_revisions: Vec::new(),
                    ops: vec![
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Preference,
                            topic: Some("pkg_manager".into()),
                            content: "在上海项目里统一使用 pnpm".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: None,
                            content: "养了一只橘猫".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-01-02T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                    ],
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        assert_eq!(add_res.added_ids.len(), 2);
        let id_pnpm = add_res.added_ids[0].clone();
        let id_cat = add_res.added_ids[1].clone();

        // Check FTS5 two-column search (bi for "上海", uni for "猫") and fts5vocab('col').
        let (hits_bi, hits_uni, n_docs, df_bi) = store
            .read_global(move |conn| {
                let q_bi = tokenize_query("上海").to_fts5_match().unwrap();
                let q_uni = tokenize_query("猫").to_fts5_match().unwrap();
                let bi = search_fts_top_k(conn, &q_bi, &[Scope::owner()], 10)?;
                let uni = search_fts_top_k(conn, &q_uni, &[Scope::owner()], 10)?;
                let n = fts_doc_count(conn)?;
                let df = fts_term_doc_freqs(conn, QueryColumn::Bi, &["上海".to_owned()])?;
                Ok((bi, uni, n, df))
            })
            .await
            .unwrap();
        assert_eq!(hits_bi.len(), 1);
        assert_eq!(hits_bi[0].0, id_pnpm);
        assert_eq!(hits_uni.len(), 1);
        assert_eq!(hits_uni[0].0, id_cat);
        assert_eq!(n_docs, 2);
        assert_eq!(df_bi.get("上海").copied(), Some(1));

        // 2. Stale OCC write_seq must fail with StoreError::Conflict.
        let conflict = global
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: Some(0), // stale! actual is 1
                    expected_revisions: Vec::new(),
                    ops: vec![],
                    actor: "extraction".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await;
        assert!(matches!(conflict, Err(StoreError::Conflict(_))));

        // 3. Supersede pnpm with bun, check bi-temporal valid_until and supersede history.
        let sup_res = global
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: Some(add_res.new_write_seq),
                    expected_revisions: vec![(id_pnpm.clone(), 1)],
                    ops: vec![BatchWriteOp::Supersede {
                        old_ids: vec![id_pnpm.clone()],
                        replacement: NewRecordInput {
                            id: None,
                            kind: RecordKind::Preference,
                            topic: Some("pkg_manager".into()),
                            content: "在上海项目里统一使用 bun".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-06-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        },
                    }],
                    actor: "extraction".into(),
                    extractor_version: Some("v2.4".into()),
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        let id_bun = sup_res.superseded_pairs[0].1.clone();
        let id_pnpm_check = id_pnpm.clone();
        let id_bun_check = id_bun.clone();
        let (old_rec, history) = store
            .read_global(move |conn| {
                let old = get_record(conn, &id_pnpm_check)?.unwrap();
                let hist = load_supersede_history(conn, &id_bun_check, 5)?;
                Ok((old, hist))
            })
            .await
            .unwrap();
        assert_eq!(old_rec.status, RecordStatus::Superseded);
        assert_eq!(old_rec.valid_until.as_deref(), Some("2026-06-01T00:00:00Z"));
        assert_eq!(old_rec.superseded_by.as_deref(), Some(id_bun.as_str()));
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, id_pnpm);

        // 4. Simulate dream@1 profile containing id_bun's content, then hard-forget id_bun:
        //    - audit_log before/after for id_bun must become NULL
        //    - profiles.generated must synchronously revert to deterministic@1 without "bun"
        //    - old_rec.superseded_by must become NULL (ON DELETE SET NULL, no FK error!)
        global
            .writer()
            .send_and_wait(|reply| WriteCommand::SaveGeneratedProfile {
                scope: Scope::owner(),
                generated: "### 偏好\n- 在上海项目里统一使用 bun\n- 橘猫".into(),
                renderer: "dream@1".into(),
                actor: "dream".into(),
                reply,
            })
            .await
            .unwrap();

        global
            .writer()
            .send_and_wait(|reply| WriteCommand::Forget {
                id: id_bun.clone(),
                actor: "user".into(),
                profile_budget: 1500,
                reply,
            })
            .await
            .unwrap();

        let id_bun_audit = id_bun.clone();
        let id_pnpm_fk = id_pnpm.clone();
        let (audit_rows, profile, old_after_forget) = store
            .read_global(move |conn| {
                let a = list_audit_log(conn, Some(&id_bun_audit), 50)?;
                let p = get_profile(conn, &Scope::owner())?.unwrap();
                let o = get_record(conn, &id_pnpm_fk)?.unwrap();
                Ok((a, p, o))
            })
            .await
            .unwrap();
        assert!(audit_rows.iter().any(|e| e.op == AuditOp::Forget));
        assert!(
            audit_rows
                .iter()
                .all(|e| e.before.is_none() && e.after.is_none()),
            "hard forget must scrub all audit payloads for forgotten record"
        );
        assert_eq!(profile.renderer, DETERMINISTIC_RENDERER_VERSION);
        assert!(!profile.generated.contains("bun"));
        assert!(profile.generated.contains("橘猫"));
        assert!(old_after_forget.superseded_by.is_none());

        // 5. Export -> import into fresh store is idempotent and preserves records.
        let jsonl = store.export_scope_jsonl(&Scope::owner()).await.unwrap();
        let dir2 = TempDir::new().unwrap();
        let store2 = StoreManager::open(dir2.path().to_path_buf()).unwrap();
        let imp1 = store2
            .import_jsonl(&jsonl, "user", 1500, 1000, 300)
            .await
            .unwrap();
        assert_eq!(imp1.records_imported, 2); // id_cat + superseded id_pnpm
        let imp2 = store2
            .import_jsonl(&jsonl, "user", 1500, 1000, 300)
            .await
            .unwrap();
        assert_eq!(imp2.records_imported, 0);

        // 6. Project DB creation and Windows-safe deletion (including >260-char path).
        let _proj = store.open_project("demo-proj").await.unwrap();
        assert!(store.project_db_path("demo-proj").exists());
        assert!(store.delete_project_memory("demo-proj").await.unwrap());
        assert!(!store.project_dir("demo-proj").exists());

        let long_key = format!("C-Users-example-workspace-{}", "a".repeat(180));
        let long_proj = store.open_project(&long_key).await.unwrap();
        assert!(
            long_proj.db_path().to_string_lossy().len() > 260,
            "expected >260 char db path to test Windows MAX_PATH handling"
        );
        let long_scope = Scope::project(&long_key);
        let write_seq = store
            .read(&long_proj, move |conn| {
                crate::store::reader::get_scope_write_seq(conn, &long_scope)
            })
            .await
            .unwrap();
        assert_eq!(write_seq, 0);
        assert!(store.delete_project_memory(&long_key).await.unwrap());
        assert!(!store.project_dir(&long_key).exists());

        store.shutdown().await;
        store2.shutdown().await;

        // 7. Opening a DB with newer PRAGMA user_version must refuse cleanly.
        let conn = Connection::open(dir.path().join("memory.db")).unwrap();
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let reopened = StoreManager::open(dir.path().to_path_buf());
        assert!(matches!(
            reopened,
            Err(StoreError::Schema(
                SchemaError::UnsupportedNewerVersion { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn schema_v3_many_supersede_archive_and_zero_residual_episode_forget() {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();
        let proj_scope = Scope::project("demo-v21");
        let proj = store.open_project("demo-v21").await.unwrap();

        // 1. Add 2 old DB facts + 1 temp fact, then atomically 1-to-Many SUPERSEDE both DB facts
        //    and soft-ARCHIVE the temp fact.
        let add = proj
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: proj_scope.clone(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Decision,
                            topic: Some("db".into()),
                            content: "主数据库使用 Postgres".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-01-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: vec![EvidenceRef {
                                session_id: "sess-1".into(),
                                message_id: "m1".into(),
                                role: EvidenceRole::User,
                                event_seq: Some(10),
                            }],
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: Some("db".into()),
                            content: "Postgres 版本锁定 15".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-01-02T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Decision,
                            topic: Some("temp_flag".into()),
                            content: "临时开启灰度开关".into(),
                            origin: RecordOrigin::Inferred,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-01-03T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                    ],
                    actor: "extraction".into(),
                    extractor_version: Some("v2.5".into()),
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1000,
                },
                reply,
            })
            .await
            .unwrap();
        let db1 = add.added_ids[0].clone();
        let db2 = add.added_ids[1].clone();
        let flag_id = add.added_ids[2].clone();

        let sup = proj
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: proj_scope.clone(),
                    expected_write_seq: None,
                    expected_revisions: vec![
                        (db1.clone(), 1),
                        (db2.clone(), 1),
                        (flag_id.clone(), 1),
                    ],
                    ops: vec![
                        BatchWriteOp::Supersede {
                            old_ids: vec![db1.clone(), db2.clone()],
                            replacement: NewRecordInput {
                                id: None,
                                kind: RecordKind::Decision,
                                topic: Some("db".into()),
                                content: "主数据库全面迁移到 SQLite".into(),
                                origin: RecordOrigin::Inferred,
                                status: RecordStatus::Active,
                                sensitive: false,
                                occurred_at: None,
                                valid_from: "2026-06-01T00:00:00Z".into(),
                                valid_until: None,
                                evidence: Vec::new(),
                                code_refs: Vec::new(),
                                audit_reason: None,
                            },
                        },
                        BatchWriteOp::Archive {
                            id: flag_id.clone(),
                            reason: Some("flag_removed".into()),
                            evidence: Vec::new(),
                        },
                    ],
                    actor: "extraction".into(),
                    extractor_version: Some("v2.5".into()),
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1000,
                },
                reply,
            })
            .await
            .unwrap();
        assert_eq!(sup.superseded_pairs.len(), 2);
        assert_eq!(sup.archived_ids, vec![flag_id.clone()]);

        let (r1, r2, rflag) = {
            let id1 = db1.clone();
            let id2 = db2.clone();
            let idf = flag_id.clone();
            store
                .read(&proj, move |conn| {
                    Ok((
                        get_record(conn, &id1)?.unwrap(),
                        get_record(conn, &id2)?.unwrap(),
                        get_record(conn, &idf)?.unwrap(),
                    ))
                })
                .await
                .unwrap()
        };
        assert_eq!(r1.status, RecordStatus::Superseded);
        assert_eq!(r1.valid_until.as_deref(), Some("2026-06-01T00:00:00Z"));
        assert_eq!(r2.status, RecordStatus::Superseded);
        assert_eq!(r2.valid_until.as_deref(), Some("2026-06-01T00:00:00Z"));
        assert_eq!(rflag.status, RecordStatus::Archived);

        // 2. Zero-residual `forget` across linked episode (`episode_records`) AND range-fallback
        //    episode (`seq_from..=seq_to`) + `session_digests`.
        let g = Arc::clone(store.global());
        let owner_add = g
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: Some("secret".into()),
                            content: "老王的秘密代号 SECRET_XY99 在暗网登记".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: true,
                            occurred_at: None,
                            valid_from: "2026-12-01T10:00:00Z".into(),
                            valid_until: None,
                            evidence: vec![EvidenceRef {
                                session_id: "sess-forget".into(),
                                message_id: "m-sec".into(),
                                role: EvidenceRole::User,
                                event_seq: Some(42),
                            }],
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                        BatchWriteOp::Add(NewRecordInput {
                            id: None,
                            kind: RecordKind::Fact,
                            topic: Some("friend".into()),
                            content: "老王喜欢打羽毛球".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-12-01T10:01:00Z".into(),
                            valid_until: None,
                            evidence: vec![EvidenceRef {
                                session_id: "sess-forget".into(),
                                message_id: "m-safe".into(),
                                role: EvidenceRole::User,
                                event_seq: Some(43),
                            }],
                            code_refs: Vec::new(),
                            audit_reason: None,
                        }),
                    ],
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        let secret_id = owner_add.added_ids[0].clone();
        let safe_id = owner_add.added_ids[1].clone();

        // Episode A: linked via `episode_records` to BOTH `secret_id` and `safe_id`.
        let ep_linked = g
            .writer()
            .send_and_wait(|reply| WriteCommand::AppendEpisode {
                episode: crate::store::writer::NewEpisodeInput {
                    scope: Scope::owner(),
                    session_id: "sess-linked".into(),
                    trigger: "ingest".into(),
                    seq_from: 1,
                    seq_to: 10,
                    started_at: "2026-12-01T10:00:00Z".into(),
                    ended_at: "2026-12-01T10:05:00Z".into(),
                    title: "讨论 SECRET_XY99 与羽毛球".into(),
                    summary: "提到 SECRET_XY99 以及老王打羽毛球".into(),
                    record_ids: vec![secret_id.clone(), safe_id.clone()],
                },
                reply,
            })
            .await
            .unwrap();

        // Episode B: NOT linked via `episode_records`, ONLY overlaps `(sess-forget, seq 40..=50)`!
        let ep_range_only = g
            .writer()
            .send_and_wait(|reply| WriteCommand::AppendEpisode {
                episode: crate::store::writer::NewEpisodeInput {
                    scope: Scope::owner(),
                    session_id: "sess-forget".into(),
                    trigger: "ingest".into(),
                    seq_from: 40,
                    seq_to: 50,
                    started_at: "2026-12-01T10:00:00Z".into(),
                    ended_at: "2026-12-01T10:10:00Z".into(),
                    title: "纯叙事含 SECRET_XY99".into(),
                    summary: "叙事摘要里出现了 SECRET_XY99".into(),
                    record_ids: Vec::new(),
                },
                reply,
            })
            .await
            .unwrap();

        // Execute hard forget!
        store
            .forget_record(&g, &secret_id, "user", 1500)
            .await
            .unwrap();

        let episodes_after = store
            .read_global(|conn| list_episodes(conn, &Scope::owner(), None, 50, true))
            .await
            .unwrap();

        // Range-only Episode B (no remaining linked active records) MUST be physically deleted.
        assert!(
            !episodes_after.iter().any(|e| e.id == ep_range_only.id),
            "range-overlapping pure narrative episode must be deleted on forget"
        );
        // Linked Episode A MUST be synchronously rebuilt WITHOUT SECRET_XY99 in title OR summary.
        let rebuilt_ep = episodes_after
            .iter()
            .find(|e| e.id == ep_linked.id)
            .expect("episode with remaining active record should be deterministically rebuilt");
        assert!(!rebuilt_ep.title.contains("SECRET_XY99"));
        assert!(!rebuilt_ep.summary.contains("SECRET_XY99"));
        assert!(rebuilt_ep.summary.contains("羽毛球"));

        store.shutdown().await;
    }
}
