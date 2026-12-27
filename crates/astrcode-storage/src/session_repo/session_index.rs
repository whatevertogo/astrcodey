//! 可重建的 SQLite WAL 会话索引层（Path C 派生索引）。
//!
//! 事实源（SSOT）仍然是按会话分目录的 `session-<id>.jsonl`。本模块在
//! `<projects_base>/.astrcode-session-index.sqlite3` 维护一份可随时删除重建的
//! 摘要、路径提示与 FTS5 全文搜索索引：
//! - 损坏、版本不匹配或无法打开时自动重建并降级回 `.jsonl` 扫描，绝不阻断核心读写；
//! - 仅在已刷盘或冷打开校验后的稳定 `LogStamp` 下写入，避免暴露未确认的写入。

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use astrcode_core::{
    event::{DurableEventPayload, EVENT_FORMAT_VERSION, Phase},
    llm::{LlmMessage, LlmRole},
    types::{SessionId, utf8_prefix},
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params, types::Value};

use super::{
    dir_scan::{has_any_session_dir, is_subagent_dir},
    log_stamp::LogStamp,
};
use crate::{
    SessionQuery,
    sqlite_wal::{
        WalInitOptions, incremental_vacuum, is_recoverable_sqlite_error, open_or_recreate_wal,
        remove_db_files,
    },
};

const FILE_NAME: &str = ".astrcode-session-index.sqlite3";
const SCHEMA_VERSION: i32 = 5;
const MAX_SEARCH_TEXT_BYTES: usize = 8 * 1024;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const INCREMENTAL_VACUUM_PAGES: usize = 64;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS index_meta (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    disk_reconciled INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS sessions (
    session_id             TEXT PRIMARY KEY,
    session_dir            TEXT NOT NULL,
    is_root                INTEGER NOT NULL,
    is_recycled            INTEGER NOT NULL,
    settled                INTEGER NOT NULL,
    event_format_version   INTEGER NOT NULL,
    log_stamp              TEXT NOT NULL,
    created_at             TEXT NOT NULL,
    updated_at             TEXT NOT NULL,
    working_dir            TEXT NOT NULL,
    model_id               TEXT NOT NULL,
    parent_session_id      TEXT,
    phase                  TEXT NOT NULL,
    latest_cursor          INTEGER NOT NULL,
    first_user_message     TEXT,
    source_extension       TEXT,
    search_text            TEXT NOT NULL DEFAULT ''
) STRICT;

CREATE INDEX IF NOT EXISTS idx_sessions_active_root_updated
    ON sessions (is_recycled, event_format_version, is_root, updated_at DESC, session_id ASC);

CREATE INDEX IF NOT EXISTS idx_sessions_working_dir
    ON sessions (is_recycled, event_format_version, working_dir, updated_at DESC, session_id ASC);

CREATE INDEX IF NOT EXISTS idx_sessions_parent
    ON sessions (is_recycled, event_format_version, parent_session_id, updated_at DESC, session_id ASC);

CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
    first_user_message,
    working_dir,
    model_id,
    search_text,
    content='sessions',
    content_rowid='rowid',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS sessions_ai AFTER INSERT ON sessions BEGIN
    INSERT INTO sessions_fts(rowid, first_user_message, working_dir, model_id, search_text)
    VALUES (
        new.rowid,
        coalesce(new.first_user_message, ''),
        new.working_dir,
        new.model_id,
        new.search_text
    );
END;

CREATE TRIGGER IF NOT EXISTS sessions_ad AFTER DELETE ON sessions BEGIN
    INSERT INTO sessions_fts(sessions_fts, rowid, first_user_message, working_dir, model_id, search_text)
    VALUES (
        'delete',
        old.rowid,
        coalesce(old.first_user_message, ''),
        old.working_dir,
        old.model_id,
        old.search_text
    );
END;

CREATE TRIGGER IF NOT EXISTS sessions_au
AFTER UPDATE OF first_user_message, working_dir, model_id, search_text ON sessions
WHEN old.first_user_message IS NOT new.first_user_message
  OR old.working_dir IS NOT new.working_dir
  OR old.model_id IS NOT new.model_id
  OR old.search_text IS NOT new.search_text
BEGIN
    INSERT INTO sessions_fts(sessions_fts, rowid, first_user_message, working_dir, model_id, search_text)
    VALUES (
        'delete',
        old.rowid,
        coalesce(old.first_user_message, ''),
        old.working_dir,
        old.model_id,
        old.search_text
    );
    INSERT INTO sessions_fts(rowid, first_user_message, working_dir, model_id, search_text)
    VALUES (
        new.rowid,
        coalesce(new.first_user_message, ''),
        new.working_dir,
        new.model_id,
        new.search_text
    );
END;
"#;

const UPSERT_SQL: &str = r#"
INSERT INTO sessions (
    session_id,
    session_dir,
    is_root,
    is_recycled,
    settled,
    event_format_version,
    log_stamp,
    created_at,
    updated_at,
    working_dir,
    model_id,
    parent_session_id,
    phase,
    latest_cursor,
    first_user_message,
    source_extension,
    search_text
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
)
ON CONFLICT(session_id) DO UPDATE SET
    session_dir = excluded.session_dir,
    is_root = excluded.is_root,
    is_recycled = excluded.is_recycled,
    settled = CASE
        WHEN sessions.log_stamp = excluded.log_stamp
             AND sessions.session_dir = excluded.session_dir
             AND sessions.event_format_version = excluded.event_format_version
        THEN max(sessions.settled, excluded.settled)
        ELSE excluded.settled
    END,
    event_format_version = excluded.event_format_version,
    log_stamp = excluded.log_stamp,
    created_at = excluded.created_at,
    updated_at = excluded.updated_at,
    working_dir = excluded.working_dir,
    model_id = excluded.model_id,
    parent_session_id = excluded.parent_session_id,
    phase = excluded.phase,
    latest_cursor = excluded.latest_cursor,
    first_user_message = excluded.first_user_message,
    source_extension = excluded.source_extension,
    search_text = excluded.search_text
"#;

const UPDATE_PROGRESS_SQL: &str = r#"
UPDATE sessions
SET settled = CASE
        WHEN log_stamp = ?3 THEN max(settled, ?2)
        ELSE ?2
    END,
    log_stamp = ?3,
    updated_at = ?4,
    phase = ?5,
    latest_cursor = ?6
WHERE session_id = ?1
  AND is_recycled = 0
  AND event_format_version = ?7
"#;

/// 从单个会话读出、用于写入索引的一条完整记录。
pub(super) struct IndexedSessionUpsert {
    pub(super) session_dir: PathBuf,
    pub(super) settled: bool,
    pub(super) stamp: LogStamp,
    pub(super) summary: SessionSummary,
    pub(super) search_text: String,
}

/// 从 SQLite 索引表读出的一条已缓存会话记录。
pub(super) struct IndexedSessionEntry {
    pub(super) session_dir: PathBuf,
    pub(super) settled: bool,
    pub(super) stamp: LogStamp,
    pub(super) summary: SessionSummary,
}

/// SQLite 冷查询页：携带当前页候选行、未分页前冷会话匹配总数以及查询时对应的库代数。
pub(super) struct ColdQueryResult {
    pub(super) summaries: Vec<SessionSummary>,
    pub(super) total_count: usize,
    pub(super) generation: u64,
}

/// 冷查询对账结果：稳态直接返回查询结果，仅在缺失行时要求调用方从 JSONL 补齐。
pub(super) enum ColdQueryPlan {
    Ready(ColdQueryResult),
    NeedsBackfill {
        missing: Vec<SessionId>,
        generation: u64,
    },
}

/// 在单次冷日志扫描中以有界内存收集可搜索对话摘录。
#[derive(Default)]
pub(crate) struct SearchTextCollector {
    /// `(updated_seq, snippet)` 片段，总字节数不超过 `MAX_SEARCH_TEXT_BYTES`；
    /// 遇到 `ContextCompacted` 时按 seq 区间淘汰旧摘录并前置摘要摘录，与 `SessionReadModel`
    /// 保持一致。
    entries: Vec<(u64, String)>,
    used_bytes: usize,
}

impl SearchTextCollector {
    pub(crate) fn observe(&mut self, seq: u64, payload: &DurableEventPayload) {
        match payload {
            DurableEventPayload::UserMessage { text, .. }
            | DurableEventPayload::AssistantMessage { text, .. }
            | DurableEventPayload::RecapGenerated { text, .. } => {
                self.push_entry(seq, text);
            },
            DurableEventPayload::ContextCompacted {
                replaced_through_seq,
                replacement,
                ..
            } => {
                let retained: Vec<(u64, String)> = self
                    .entries
                    .drain(..)
                    .filter(|(entry_seq, _)| *entry_seq > *replaced_through_seq)
                    .collect();
                self.used_bytes = 0;

                let mut replacement_text = String::new();
                collect_messages_search_text(
                    &mut replacement_text,
                    replacement.iter().map(|entry| &entry.message),
                );
                if !replacement_text.is_empty() {
                    self.push_entry(*replaced_through_seq, &replacement_text);
                }
                for (entry_seq, snippet) in retained {
                    self.push_entry(entry_seq, &snippet);
                }
            },
            _ => {},
        }
    }

    fn push_entry(&mut self, seq: u64, piece: &str) {
        let separator_cost = usize::from(!self.entries.is_empty());
        let Some(snippet) = bounded_snippet(piece, self.used_bytes, separator_cost) else {
            return;
        };
        self.used_bytes = self
            .used_bytes
            .saturating_add(separator_cost)
            .saturating_add(snippet.len());
        self.entries.push((seq, snippet.to_owned()));
    }

    pub(crate) fn finish(self) -> String {
        let mut text = String::with_capacity(self.used_bytes);
        for (_, snippet) in self.entries {
            push_search_snippet(&mut text, &snippet);
        }
        text
    }
}

/// 返回 `search_text` 是否已达到不可再追加任何非空摘录的饱和状态（预留 1 字节分隔符）。
pub(super) fn is_search_text_saturated(text: &str) -> bool {
    text.len().saturating_add(1) >= MAX_SEARCH_TEXT_BYTES
}

/// 从内存读模型中按对话顺序提取有界摘录（最多 `MAX_SEARCH_TEXT_BYTES`），
/// 与冷扫描 `SearchTextCollector` 语义保持一致，且在达到字节上限后保持内容稳定以避开 FTS5
/// 重复重建。
pub(super) fn extract_search_text_from_model(model: &SessionReadModel) -> String {
    let mut text = String::new();
    collect_messages_search_text(
        &mut text,
        model
            .model_context
            .messages
            .iter()
            .map(|sequenced| sequenced.message.as_ref()),
    );
    text
}

fn collect_messages_search_text<'a>(
    buffer: &mut String,
    messages: impl Iterator<Item = &'a LlmMessage>,
) {
    use astrcode_core::llm::LlmContent;

    for message in messages {
        if !matches!(message.role, LlmRole::User | LlmRole::Assistant) {
            continue;
        }
        if buffer.len() >= MAX_SEARCH_TEXT_BYTES {
            break;
        }
        let mut wrote_in_message = false;
        for content in &message.content {
            if buffer.len() >= MAX_SEARCH_TEXT_BYTES {
                break;
            }
            let owned;
            let piece = match content {
                LlmContent::Thinking { .. }
                | LlmContent::RedactedThinking { .. }
                | LlmContent::ToolReference { .. } => continue,
                LlmContent::Text { text } => text.as_str(),
                other => {
                    owned = other.to_display_text();
                    owned.as_str()
                },
            };
            let separator = if wrote_in_message {
                Some(' ')
            } else if !buffer.is_empty() {
                Some('\n')
            } else {
                None
            };
            if push_search_snippet_with_sep(buffer, piece, separator) {
                wrote_in_message = true;
            }
        }
    }
}

fn bounded_snippet(piece: &str, used_bytes: usize, separator_cost: usize) -> Option<&str> {
    let trimmed = piece.trim();
    if trimmed.is_empty() || used_bytes >= MAX_SEARCH_TEXT_BYTES {
        return None;
    }
    let allowed = MAX_SEARCH_TEXT_BYTES
        .saturating_sub(used_bytes)
        .saturating_sub(separator_cost);
    if allowed == 0 {
        return None;
    }
    let snippet = utf8_prefix(trimmed, allowed);
    (!snippet.is_empty()).then_some(snippet)
}

fn push_search_snippet_with_sep(buffer: &mut String, piece: &str, separator: Option<char>) -> bool {
    let Some(snippet) = bounded_snippet(piece, buffer.len(), usize::from(separator.is_some()))
    else {
        return false;
    };
    if let Some(sep) = separator {
        buffer.push(sep);
    }
    buffer.push_str(snippet);
    true
}

fn push_search_snippet(buffer: &mut String, piece: &str) {
    let separator = (!buffer.is_empty()).then_some('\n');
    let _ = push_search_snippet_with_sep(buffer, piece, separator);
}

pub(super) enum DirLookup {
    Found(PathBuf),
    MissAuthoritative,
    MissIncomplete,
}

pub(super) struct SessionIndex {
    projects_base: PathBuf,
    db_path: PathBuf,
    conn: Mutex<Option<Connection>>,
    /// 单调递增的库代数：每当数据库文件被新建、因 schema 升级重建或损坏自愈时递增，
    /// 供 `FileSystemSessionRepository::query_session_catalog` 零扫描检测是否需要重新与磁盘对账。
    generation: AtomicU64,
    /// SQLite 在已有会话目录的 `projects_base` 上被新建或重建后，在全量对账完成前可能缺少既有
    /// 子会话行；为 `true` 时新建会话需回退磁盘子树查重。
    needs_disk_reconcile: AtomicBool,
}

impl SessionIndex {
    pub(super) fn new(projects_base: &Path) -> Self {
        Self {
            projects_base: projects_base.to_path_buf(),
            db_path: projects_base.join(FILE_NAME),
            conn: Mutex::new(None),
            generation: AtomicU64::new(1),
            needs_disk_reconcile: AtomicBool::new(false),
        }
    }

    pub(super) fn needs_disk_reconcile(&self) -> bool {
        self.needs_disk_reconcile.load(Ordering::Acquire)
    }

    /// 撤销 `disk_reconciled` 标记：当已落盘会话未能写入 SQLite 时，强制后续新建查重回退磁盘扫描。
    pub(super) fn invalidate_disk_reconciled(&self) {
        let _ = self.with_conn("invalidate session index reconciled", |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO index_meta (id, disk_reconciled) VALUES (1, 0)",
                [],
            )?;
            Ok(())
        });
        self.needs_disk_reconcile.store(true, Ordering::Release);
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn db_path(&self) -> &Path {
        &self.db_path
    }

    #[cfg(test)]
    pub(super) fn close_connection(&self) {
        *self.conn.lock() = None;
    }

    /// 写入或更新单条会话索引记录；仅在索引写入成功时返回 `true`。
    pub(super) fn upsert_session(&self, entry: &IndexedSessionUpsert) -> bool {
        let projects_base = self.projects_base.as_path();
        self.with_conn("upsert session", |conn| {
            upsert_row(conn, projects_base, entry)
        })
        .is_some()
    }

    /// 仅更新非 FTS 进度列（`settled`/`log_stamp`/`updated_at`/`phase`/`latest_cursor`），
    /// 避开 `sessions_au` FTS5 触发器与搜索文本提取。
    ///
    /// 返回 `Some(true)` 表示命中并更新了既有活跃行，`Some(false)` 表示行缺失需回退全量 upsert，
    /// `None` 表示 SQLite 索引当前不可用。
    pub(super) fn update_progress_metadata(
        &self,
        session_id: &SessionId,
        settled: bool,
        stamp: &LogStamp,
        updated_at: &str,
        phase: Phase,
        latest_cursor: u64,
    ) -> Option<bool> {
        let latest_cursor = i64::try_from(latest_cursor).ok()?;
        let encoded_stamp = serde_json::to_string(stamp).ok()?;
        self.with_conn("update session progress", |conn| {
            let mut stmt = conn.prepare_cached(UPDATE_PROGRESS_SQL)?;
            let changed = stmt.execute(params![
                session_id.as_str(),
                i64::from(settled),
                encoded_stamp.as_str(),
                updated_at,
                phase_to_str(phase),
                latest_cursor,
                i64::from(EVENT_FORMAT_VERSION),
            ])?;
            Ok(changed > 0)
        })
    }

    /// 仅当索引中尚无完全一致（目录、印记、settled 状态）的记录时才构建并写入，
    /// 命中时跳过摘要与搜索文本提取以避免冷打开路径的无谓分配。
    pub(super) fn upsert_if_stale_with(
        &self,
        session_id: &SessionId,
        session_dir: &Path,
        settled: bool,
        stamp: &LogStamp,
        build: impl FnOnce() -> IndexedSessionUpsert,
    ) -> bool {
        let Ok(encoded_stamp) = serde_json::to_string(stamp) else {
            return false;
        };
        let projects_base = self.projects_base.as_path();
        let mut build = Some(build);
        self.with_conn("upsert session if stale", |conn| {
            let existing: Option<(String, String, i64, i64)> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT session_dir, log_stamp, settled, event_format_version
                     FROM sessions
                     WHERE session_id = ?1 AND is_recycled = 0",
                )?;
                stmt.query_row(params![session_id.as_str()], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .optional()?
            };
            if let Some((dir, existing_stamp, existing_settled, format_version)) = existing
                && dir == session_dir.to_string_lossy()
                && existing_stamp == encoded_stamp
                && format_version == i64::from(EVENT_FORMAT_VERSION)
                && (!settled || existing_settled != 0)
            {
                return Ok(true);
            }
            if let Some(builder) = build.take() {
                let entry = builder();
                upsert_row(conn, projects_base, &entry)?;
            }
            Ok(true)
        })
        .unwrap_or(false)
    }

    /// 在单一事务中批量写入多条冷扫描结果，避免逐行提交开销；返回是否成功写入。
    #[cfg(test)]
    pub(super) fn upsert_batch(&self, entries: &[IndexedSessionUpsert]) -> bool {
        if entries.is_empty() {
            return true;
        }
        let projects_base = self.projects_base.as_path();
        self.with_conn("batch upsert sessions", |conn| {
            upsert_batch_in_tx(conn, projects_base, entries)
        })
        .is_some()
    }

    /// 单事务完成冷对账的批量 upsert、过期行清理与 `disk_reconciled` 落盘，
    /// 并在库代数未变化时返回已同步的代数供稳态查询复用。
    pub(super) fn sync_reconciled_batch(
        &self,
        expected_generation: Option<u64>,
        entries: &[IndexedSessionUpsert],
        prune_ids: &[SessionId],
        disk_reconciled: Option<bool>,
    ) -> Option<u64> {
        let projects_base = self.projects_base.as_path();
        let synced = self
            .with_conn("sync reconciled sessions", |conn| {
                let generation_matches =
                    expected_generation.is_some_and(|expected| self.generation() == expected);
                let tx = conn.transaction()?;
                let mut skipped_entry = false;
                if !entries.is_empty() {
                    let mut stmt = tx.prepare_cached(UPSERT_SQL)?;
                    for entry in entries {
                        if let Err(error) = execute_upsert(&mut stmt, projects_base, entry) {
                            match error {
                                rusqlite::Error::ToSqlConversionFailure(_) => {
                                    skipped_entry = true;
                                    tracing::warn!(
                                        session_id = %entry.summary.session_id,
                                        error = %error,
                                        "skipping invalid session index entry during batch upsert"
                                    );
                                },
                                other => return Err(other),
                            }
                        }
                    }
                }
                let deleted = if prune_ids.is_empty() {
                    0
                } else {
                    delete_session_ids(&tx, prune_ids.iter().map(SessionId::as_str))?
                };
                let effective_reconciled = if skipped_entry {
                    Some(false)
                } else {
                    disk_reconciled
                };
                if let Some(reconciled) = effective_reconciled {
                    tx.execute(
                        "INSERT OR REPLACE INTO index_meta (id, disk_reconciled) VALUES (1, ?1)",
                        params![i64::from(reconciled)],
                    )?;
                }
                tx.commit()?;
                if let Some(reconciled) = effective_reconciled {
                    self.needs_disk_reconcile
                        .store(!reconciled, Ordering::Release);
                }
                if deleted > 0 {
                    incremental_vacuum(conn, INCREMENTAL_VACUUM_PAGES, "session_index");
                }
                Ok(generation_matches.then(|| self.generation()))
            })
            .flatten();
        if disk_reconciled == Some(false) {
            self.needs_disk_reconcile.store(true, Ordering::Release);
        }
        synced
    }

    /// 一次性读取全部活跃索引条目（`root_only = true` 仅根会话），并返回对应的库代数。
    pub(super) fn load_active_entries_with_generation(
        &self,
        root_only: bool,
    ) -> Option<(HashMap<SessionId, IndexedSessionEntry>, u64)> {
        macro_rules! active_entries_select {
            () => {
                "SELECT session_id, created_at, updated_at, working_dir, model_id,
                        parent_session_id, phase, latest_cursor, first_user_message,
                        source_extension, session_dir, settled, log_stamp
                 FROM sessions
                 WHERE is_recycled = 0 AND event_format_version = ?1"
            };
        }
        const ACTIVE_ENTRIES_SELECT: &str = active_entries_select!();
        const ACTIVE_ROOT_ENTRIES_SELECT: &str =
            concat!(active_entries_select!(), " AND is_root = 1");

        self.with_conn("load active session index", |conn| {
            let sql = if root_only {
                ACTIVE_ROOT_ENTRIES_SELECT
            } else {
                ACTIVE_ENTRIES_SELECT
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let mut rows = stmt.query(params![i64::from(EVENT_FORMAT_VERSION)])?;
            let mut entries = HashMap::new();
            while let Some(row) = rows.next()? {
                let (session_id, entry) = decode_indexed_entry(row)?;
                entries.insert(session_id, entry);
            }
            Ok((entries, self.generation()))
        })
    }

    /// 一次性读取全部活跃索引条目（`root_only = true` 仅根会话）。
    pub(super) fn load_active_entries(
        &self,
        root_only: bool,
    ) -> HashMap<SessionId, IndexedSessionEntry> {
        self.load_active_entries_with_generation(root_only)
            .map(|(entries, _)| entries)
            .unwrap_or_default()
    }

    /// O(1) 查询会话目录提示；调用方须在磁盘上二次验证目录仍存在。
    pub(super) fn lookup_dir(&self, session_id: &SessionId, recycled: bool) -> Option<PathBuf> {
        self.with_conn("lookup session dir", |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT session_dir FROM sessions
                 WHERE session_id = ?1 AND is_recycled = ?2",
            )?;
            let dir: Option<String> = stmt
                .query_row(params![session_id.as_str(), i64::from(recycled)], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok(dir.map(PathBuf::from))
        })
        .flatten()
    }

    /// 新建会话查重用的 O(1) 目录查询，同时标明索引未命中时是否需要回退递归子树扫描。
    pub(super) fn lookup_dir_for_create(&self, session_id: &SessionId) -> DirLookup {
        match self.with_conn("lookup session dir for create", |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT session_dir FROM sessions
                 WHERE session_id = ?1 AND is_recycled = 0",
            )?;
            let dir: Option<String> = stmt
                .query_row(params![session_id.as_str()], |row| row.get(0))
                .optional()?;
            Ok(dir.map(PathBuf::from))
        }) {
            Some(Some(path)) => DirLookup::Found(path),
            Some(None) if !self.needs_disk_reconcile.load(Ordering::Acquire) => {
                DirLookup::MissAuthoritative
            },
            Some(None) | None => DirLookup::MissIncomplete,
        }
    }

    /// 移除指定会话及其子树目录下的全部索引记录。
    pub(super) fn remove_under_dir(&self, dir: &Path) {
        let _ = self.with_conn("remove sessions under dir", |conn| {
            let tx = conn.transaction()?;
            let to_delete = {
                let mut stmt = tx.prepare_cached("SELECT session_id, session_dir FROM sessions")?;
                let mut rows = stmt.query([])?;
                let mut matched = Vec::new();
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    let row_dir: String = row.get(1)?;
                    if Path::new(&row_dir).starts_with(dir) {
                        matched.push(id);
                    }
                }
                matched
            };
            let deleted = delete_session_ids(&tx, to_delete.iter().map(String::as_str))?;
            tx.commit()?;
            if deleted > 0 {
                incremental_vacuum(conn, INCREMENTAL_VACUUM_PAGES, "session_index");
            }
            Ok(())
        });
    }

    /// 批量移除已删除、损坏或从磁盘消失的会话索引记录。
    pub(super) fn remove_sessions(&self, session_ids: &[SessionId]) {
        if session_ids.is_empty() {
            return;
        }
        let _ = self.with_conn("remove sessions", |conn| {
            let tx = conn.transaction()?;
            let deleted = delete_session_ids(&tx, session_ids.iter().map(SessionId::as_str))?;
            tx.commit()?;
            if deleted > 0 {
                incremental_vacuum(conn, INCREMENTAL_VACUUM_PAGES, "session_index");
            }
            Ok(())
        });
    }

    /// 会话目录被回收或还原时同步更新索引中的目录前缀与 `is_recycled` 状态，返回受影响行数。
    pub(super) fn move_subtree(&self, from_dir: &Path, to_dir: &Path, is_recycled: bool) -> usize {
        self.with_conn("move session subtree", |conn| {
            let tx = conn.transaction()?;
            let updates = {
                let mut stmt = tx.prepare_cached("SELECT session_id, session_dir FROM sessions")?;
                let mut rows = stmt.query([])?;
                let mut matched = Vec::new();
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    let row_dir: String = row.get(1)?;
                    if let Ok(relative) = Path::new(&row_dir).strip_prefix(from_dir) {
                        let new_dir = if relative.as_os_str().is_empty() {
                            to_dir.to_path_buf()
                        } else {
                            to_dir.join(relative)
                        };
                        matched.push((id, new_dir.to_string_lossy().into_owned()));
                    }
                }
                matched
            };
            let updated_count = updates.len();
            if !updates.is_empty() {
                let mut update_stmt = tx.prepare_cached(
                    "UPDATE sessions SET session_dir = ?2, is_recycled = ?3 WHERE session_id = ?1",
                )?;
                let recycled_flag = i64::from(is_recycled);
                for (id, new_dir) in updates {
                    update_stmt.execute(params![id, new_dir, recycled_flag])?;
                }
            }
            tx.commit()?;
            Ok(updated_count)
        })
        .unwrap_or(0)
    }

    /// 单次持锁完成过期行清理、缺口检测并在稳态下直接执行冷查询，避免二次阻塞调度。
    ///
    /// 若 SQLite 索引不可用则返回 `None`，调用方应回退到内存过滤。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile_or_query_cold_summaries(
        &self,
        valid_active_ids: &HashSet<SessionId>,
        cold_ids: &[SessionId],
        root_only: bool,
        query: &SessionQuery,
        exclude_ids: &HashSet<SessionId>,
        fetch_limit: Option<usize>,
        sql_offset: usize,
    ) -> Option<ColdQueryPlan> {
        self.with_conn("reconcile and query session summaries", |conn| {
            let sql = if root_only {
                "SELECT session_id FROM sessions WHERE is_recycled = 0 AND is_root = 1"
            } else {
                "SELECT session_id FROM sessions WHERE is_recycled = 0"
            };
            let indexed_ids = {
                let mut stmt = conn.prepare_cached(sql)?;
                let mut rows = stmt.query([])?;
                let mut ids = HashSet::new();
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    ids.insert(SessionId::new(id));
                }
                ids
            };
            let stale_ids: Vec<&SessionId> = indexed_ids
                .iter()
                .filter(|id| !valid_active_ids.contains(*id))
                .collect();
            if !stale_ids.is_empty() {
                let tx = conn.transaction()?;
                let deleted =
                    delete_session_ids(&tx, stale_ids.into_iter().map(SessionId::as_str))?;
                tx.commit()?;
                if deleted > 0 {
                    incremental_vacuum(conn, INCREMENTAL_VACUUM_PAGES, "session_index");
                }
            }
            let missing: Vec<SessionId> = cold_ids
                .iter()
                .filter(|id| !indexed_ids.contains(*id))
                .cloned()
                .collect();
            if !missing.is_empty() {
                return Ok(ColdQueryPlan::NeedsBackfill {
                    missing,
                    generation: self.generation(),
                });
            }
            Ok(ColdQueryPlan::Ready(run_cold_query(
                conn,
                query,
                exclude_ids,
                fetch_limit,
                sql_offset,
                self.generation(),
            )?))
        })
    }

    /// 稳态快速冷查询：校验 SQLite 库代数未发生变化后直接执行索引查询，零目录扫描、零冷文件打开。
    pub(super) fn query_cold_summaries_if_current(
        &self,
        expected_generation: u64,
        query: &SessionQuery,
        exclude_ids: &HashSet<SessionId>,
        fetch_limit: Option<usize>,
        sql_offset: usize,
    ) -> Option<ColdQueryResult> {
        self.with_conn("fast query session summaries", |conn| {
            let current_generation = self.generation();
            if current_generation != expected_generation {
                return Ok(None);
            }
            Ok(Some(run_cold_query(
                conn,
                query,
                exclude_ids,
                fetch_limit,
                sql_offset,
                current_generation,
            )?))
        })
        .flatten()
    }

    /// 在同一连接锁内校验库代数未变化、写入缺失补齐行并执行冷查询，
    /// 避免对账与记录代数间发生重建竞态。
    pub(super) fn upsert_and_query_cold_summaries(
        &self,
        expected_generation: u64,
        entries: &[IndexedSessionUpsert],
        query: &SessionQuery,
        exclude_ids: &HashSet<SessionId>,
        fetch_limit: Option<usize>,
        sql_offset: usize,
    ) -> Option<ColdQueryResult> {
        let projects_base = self.projects_base.as_path();
        self.with_conn("backfill and query session summaries", |conn| {
            let current_generation = self.generation();
            if current_generation != expected_generation {
                return Ok(None);
            }
            if !entries.is_empty() {
                upsert_batch_in_tx(conn, projects_base, entries)?;
            }
            Ok(Some(run_cold_query(
                conn,
                query,
                exclude_ids,
                fetch_limit,
                sql_offset,
                current_generation,
            )?))
        })
        .flatten()
    }

    fn with_conn<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
    ) -> Option<T> {
        let mut slot = self.conn.lock();
        for attempt in 0..2 {
            if slot.is_none() {
                match open_or_recreate(&self.db_path) {
                    Ok((conn, freshly_initialized)) => {
                        let reconciled = if freshly_initialized {
                            self.generation.fetch_add(1, Ordering::AcqRel);
                            let empty_disk = !has_any_session_dir(&self.projects_base);
                            let _ = conn.execute(
                                "INSERT OR REPLACE INTO index_meta (id, disk_reconciled)
                                 VALUES (1, ?1)",
                                params![i64::from(empty_disk)],
                            );
                            empty_disk
                        } else {
                            conn.query_row(
                                "SELECT disk_reconciled FROM index_meta WHERE id = 1",
                                [],
                                |row| row.get::<_, i64>(0),
                            )
                            .optional()
                            .ok()
                            .flatten()
                            .is_some_and(|flag| flag != 0)
                        };
                        self.needs_disk_reconcile
                            .store(!reconciled, Ordering::Release);
                        *slot = Some(conn);
                    },
                    Err(error) => {
                        tracing::warn!(
                            path = %self.db_path.display(),
                            op = op_name,
                            %error,
                            "session sqlite index unavailable; falling back to JSONL"
                        );
                        return None;
                    },
                }
            }
            let conn = slot.as_mut()?;
            match op(conn) {
                Ok(value) => return Some(value),
                Err(error) if attempt == 0 && is_recoverable_sqlite_error(&error) => {
                    tracing::warn!(
                        path = %self.db_path.display(),
                        op = op_name,
                        %error,
                        "rebuilding corrupted session sqlite index"
                    );
                    self.generation.fetch_add(1, Ordering::AcqRel);
                    *slot = None;
                    remove_db_files(&self.db_path);
                },
                Err(error) => {
                    tracing::warn!(
                        path = %self.db_path.display(),
                        op = op_name,
                        %error,
                        "session sqlite index operation failed; falling back to JSONL"
                    );
                    return None;
                },
            }
        }
        None
    }
}

fn delete_session_ids<'a>(
    tx: &rusqlite::Transaction<'_>,
    ids: impl IntoIterator<Item = &'a str>,
) -> rusqlite::Result<usize> {
    let mut stmt = tx.prepare_cached("DELETE FROM sessions WHERE session_id = ?1")?;
    let mut deleted = 0usize;
    for id in ids {
        deleted = deleted.saturating_add(stmt.execute(params![id])?);
    }
    Ok(deleted)
}

fn run_cold_query(
    conn: &Connection,
    query: &SessionQuery,
    exclude_ids: &HashSet<SessionId>,
    fetch_limit: Option<usize>,
    sql_offset: usize,
    generation: u64,
) -> rusqlite::Result<ColdQueryResult> {
    let mut from_clause = String::from(" FROM sessions AS s");
    let mut conditions = vec![
        "s.is_recycled = 0".to_owned(),
        "s.event_format_version = ?".to_owned(),
    ];
    let mut bind_values = vec![Value::Integer(i64::from(EVENT_FORMAT_VERSION))];

    let (fts_match, short_tokens) = split_search_tokens(query.text.as_deref());
    let has_text_search = fts_match.is_some() || !short_tokens.is_empty();
    if let Some(fts_expr) = fts_match {
        from_clause.push_str(" JOIN sessions_fts ON sessions_fts.rowid = s.rowid");
        conditions.push("sessions_fts MATCH ?".to_owned());
        bind_values.push(Value::Text(fts_expr));
    }
    for token in short_tokens {
        conditions.push(
            "instr(lower(coalesce(s.first_user_message, '') || ' ' || s.working_dir || ' ' || \
             s.model_id || ' ' || s.search_text), lower(?)) > 0"
                .to_owned(),
        );
        bind_values.push(Value::Text(token));
    }

    if let Some(working_dir) = query.working_dir.as_deref() {
        conditions.push("s.working_dir = ?".to_owned());
        bind_values.push(Value::Text(working_dir.to_owned()));
    }
    match query.parent_session_id.as_ref() {
        Some(None) => conditions.push("s.parent_session_id IS NULL".to_owned()),
        Some(Some(parent_id)) => {
            conditions.push("s.parent_session_id = ?".to_owned());
            bind_values.push(Value::Text(parent_id.as_str().to_owned()));
        },
        None if !query.include_subagents => {
            conditions.push("s.is_root = 1".to_owned());
        },
        None => {},
    }
    if let Some(model_id) = query.model_id.as_deref() {
        conditions.push("s.model_id = ?".to_owned());
        bind_values.push(Value::Text(model_id.to_owned()));
    }
    if let Some(phase) = query.phase {
        conditions.push("s.phase = ?".to_owned());
        bind_values.push(Value::Text(phase_to_str(phase).to_owned()));
    }
    if !exclude_ids.is_empty() {
        let placeholders = vec!["?"; exclude_ids.len()].join(", ");
        conditions.push(format!("s.session_id NOT IN ({placeholders})"));
        for id in exclude_ids {
            bind_values.push(Value::Text(id.as_str().to_owned()));
        }
    }

    let from_where = format!("{from_clause} WHERE {}", conditions.join(" AND "));
    let count_matching = |base_binds: &[Value]| -> rusqlite::Result<usize> {
        let count_sql = format!("SELECT count(*){from_where}");
        let mut stmt = conn.prepare_cached(&count_sql)?;
        let raw: i64 = stmt.query_row(rusqlite::params_from_iter(base_binds.iter()), |row| {
            row.get(0)
        })?;
        Ok(usize::try_from(raw).unwrap_or(0))
    };

    if fetch_limit == Some(0) {
        return Ok(ColdQueryResult {
            summaries: Vec::new(),
            total_count: count_matching(&bind_values)?,
            generation,
        });
    }

    let needs_count = fetch_limit.is_some() || sql_offset > 0;
    // FTS/text searches already evaluate all matching rows before sorting by `updated_at`,
    // so `count(*) OVER()` eliminates a second full FTS pass. Non-text paginated queries keep
    // a cheap index-only `count(*)` so SQLite can stop after `LIMIT` without materializing a
    // window.
    let use_window_count = needs_count && has_text_search;
    let total_count_from_sql = if needs_count && !use_window_count {
        Some(count_matching(&bind_values)?)
    } else {
        None
    };

    let base_bind_len = bind_values.len();
    let window_col = if use_window_count {
        ", count(*) OVER()"
    } else {
        ""
    };
    let mut select_sql = format!(
        "SELECT s.session_id, s.created_at, s.updated_at, s.working_dir, s.model_id,
                s.parent_session_id, s.phase, s.latest_cursor, s.first_user_message,
                s.source_extension{window_col}
         {from_where}
         ORDER BY s.updated_at DESC, s.session_id ASC"
    );
    match (fetch_limit, sql_offset) {
        (Some(limit), 0) => {
            select_sql.push_str(" LIMIT ?");
            bind_values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        },
        (Some(limit), offset) => {
            select_sql.push_str(" LIMIT ? OFFSET ?");
            bind_values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
            bind_values.push(Value::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
        },
        (None, 0) => {},
        (None, offset) => {
            select_sql.push_str(" LIMIT -1 OFFSET ?");
            bind_values.push(Value::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
        },
    }

    let mut stmt = conn.prepare_cached(&select_sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bind_values.iter()))?;
    let mut summaries =
        fetch_limit.map_or_else(Vec::new, |limit| Vec::with_capacity(limit.min(256)));
    let mut window_total: Option<usize> = None;
    while let Some(row) = rows.next()? {
        if use_window_count && window_total.is_none() {
            let raw: i64 = row.get(10)?;
            window_total = Some(usize::try_from(raw).unwrap_or(0));
        }
        summaries.push(decode_summary_columns(row)?);
    }
    let total_count = if let Some(total) = total_count_from_sql {
        total
    } else if let Some(total) = window_total {
        total
    } else if use_window_count && sql_offset > 0 {
        // Offset landed past the last matching row, so the window produced 0 rows.
        count_matching(&bind_values[..base_bind_len])?
    } else {
        summaries.len()
    };
    Ok(ColdQueryResult {
        summaries,
        total_count,
        generation,
    })
}

/// 将搜索文本拆分为 FTS5 trigram 表达式（>=3 字符词项）与短词项（1~2 字符），防止 FTS5 语法注入。
fn split_search_tokens(text: Option<&str>) -> (Option<String>, Vec<String>) {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return (None, Vec::new());
    };
    let mut fts_terms = Vec::new();
    let mut short_terms = Vec::new();
    for token in text.split_whitespace() {
        if token.chars().count() >= 3 {
            let escaped = token.replace('"', "\"\"");
            fts_terms.push(format!("\"{escaped}\""));
        } else {
            short_terms.push(token.to_owned());
        }
    }
    let fts_match = (!fts_terms.is_empty()).then(|| fts_terms.join(" "));
    (fts_match, short_terms)
}

fn open_or_recreate(db_path: &Path) -> rusqlite::Result<(Connection, bool)> {
    open_or_recreate_wal(
        db_path,
        WalInitOptions {
            schema_version: SCHEMA_VERSION,
            schema_sql: SCHEMA_SQL,
            busy_timeout_ms: BUSY_TIMEOUT_MS,
            configure_pragmas: "PRAGMA synchronous = NORMAL;
                                PRAGMA temp_store = MEMORY;
                                PRAGMA cache_size = -16000;
                                PRAGMA foreign_keys = OFF;",
            ensure_wal_on_existing: false,
            label: "session_index",
        },
        |conn| {
            let _: Option<i64> = conn
                .query_row(
                    "SELECT disk_reconciled FROM index_meta LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM sessions LIMIT 1", [], |row| row.get(0))
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM sessions_fts LIMIT 1", [], |row| row.get(0))
                .optional()?;
            Ok(())
        },
    )
}

fn upsert_batch_in_tx(
    conn: &mut Connection,
    projects_base: &Path,
    entries: &[IndexedSessionUpsert],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(UPSERT_SQL)?;
        for entry in entries {
            if let Err(error) = execute_upsert(&mut stmt, projects_base, entry) {
                match error {
                    rusqlite::Error::ToSqlConversionFailure(_) => {
                        tracing::warn!(
                            session_id = %entry.summary.session_id,
                            error = %error,
                            "skipping invalid session index entry during batch upsert"
                        );
                    },
                    other => return Err(other),
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn upsert_row(
    conn: &Connection,
    projects_base: &Path,
    entry: &IndexedSessionUpsert,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached(UPSERT_SQL)?;
    execute_upsert(&mut stmt, projects_base, entry)
}

fn execute_upsert(
    stmt: &mut rusqlite::Statement<'_>,
    projects_base: &Path,
    entry: &IndexedSessionUpsert,
) -> rusqlite::Result<()> {
    let log_stamp = serde_json::to_string(&entry.stamp)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let latest_cursor: u64 = entry
        .summary
        .latest_cursor
        .parse()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let latest_cursor = i64::try_from(latest_cursor)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    stmt.execute(params![
        entry.summary.session_id.as_str(),
        entry.session_dir.to_string_lossy().as_ref(),
        i64::from(!is_subagent_dir(&entry.session_dir, projects_base)),
        0i64,
        i64::from(entry.settled),
        i64::from(EVENT_FORMAT_VERSION),
        log_stamp,
        entry.summary.created_at.as_str(),
        entry.summary.updated_at.as_str(),
        entry.summary.working_dir.as_str(),
        entry.summary.model_id.as_str(),
        entry
            .summary
            .parent_session_id
            .as_ref()
            .map(SessionId::as_str),
        phase_to_str(entry.summary.phase),
        latest_cursor,
        entry.summary.first_user_message.as_deref(),
        entry.summary.source_extension.as_deref(),
        entry.search_text.as_str(),
    ])?;
    Ok(())
}

fn corrupt_index_row(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(message.into()),
    )
}

fn decode_indexed_entry(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(SessionId, IndexedSessionEntry)> {
    let summary = decode_summary_columns(row)?;
    let session_dir = PathBuf::from(row.get::<_, String>(10)?);
    let settled =
        row.get::<_, i64>(11)? != 0 && matches!(summary.phase, Phase::Idle | Phase::Error);
    let stamp_raw = row.get_ref(12)?.as_str()?;
    let stamp = serde_json::from_str::<LogStamp>(stamp_raw)
        .map_err(|error| corrupt_index_row(format!("corrupt log_stamp JSON in index: {error}")))?;
    Ok((
        summary.session_id.clone(),
        IndexedSessionEntry {
            session_dir,
            settled,
            stamp,
            summary,
        },
    ))
}

/// 解码列 0..10 的 `SessionSummary` 固定列序（`load_active_entries` 与 `run_cold_query` 共用）。
fn decode_summary_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let session_id = SessionId::new(row.get::<_, String>(0)?);
    let created_at: String = row.get(1)?;
    let updated_at: String = row.get(2)?;
    let working_dir: String = row.get(3)?;
    let model_id: String = row.get(4)?;
    let parent_session_id = row.get::<_, Option<String>>(5)?.map(SessionId::new);
    let phase_str = row.get_ref(6)?.as_str()?;
    let phase = str_to_phase(phase_str)
        .ok_or_else(|| corrupt_index_row(format!("invalid session phase '{phase_str}'")))?;
    let latest_cursor_raw: i64 = row.get(7)?;
    let latest_cursor = u64::try_from(latest_cursor_raw)
        .map_err(|_| corrupt_index_row(format!("negative latest_cursor {latest_cursor_raw}")))?;
    let first_user_message: Option<String> = row.get(8)?;
    let source_extension: Option<String> = row.get(9)?;
    Ok(SessionSummary {
        session_id,
        created_at,
        updated_at,
        working_dir,
        model_id,
        parent_session_id,
        phase,
        latest_cursor: latest_cursor.to_string(),
        first_user_message,
        source_extension,
    })
}

const fn phase_to_str(phase: Phase) -> &'static str {
    match phase {
        Phase::Idle => "idle",
        Phase::Thinking => "thinking",
        Phase::Streaming => "streaming",
        Phase::CallingTool => "calling_tool",
        Phase::Compacting => "compacting",
        Phase::Error => "error",
    }
}

fn str_to_phase(value: &str) -> Option<Phase> {
    match value {
        "idle" => Some(Phase::Idle),
        "thinking" => Some(Phase::Thinking),
        "streaming" => Some(Phase::Streaming),
        "calling_tool" => Some(Phase::CallingTool),
        "compacting" => Some(Phase::Compacting),
        "error" => Some(Phase::Error),
        _ => None,
    }
}
