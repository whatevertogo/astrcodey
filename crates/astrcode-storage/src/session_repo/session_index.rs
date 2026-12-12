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
    sync::atomic::{AtomicU64, Ordering},
};

use astrcode_core::{
    config::SessionModelOverride,
    event::{DurableEventPayload, EVENT_FORMAT_VERSION, Phase, StoredEvent},
    llm::{LlmMessage, LlmRole},
    time::format_rfc3339,
    tokenizer::{tokenize_for_index, tokenize_query},
    types::{SessionId, utf8_prefix},
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params, types::Value};

use super::{dir_scan::is_subagent_dir, log_stamp::LogStamp};
use crate::{
    SessionMessageContextEntry, SessionMessageHit, SessionMessageQuery, SessionMessageRole,
    SessionQuery, SessionSourceFilter,
    sqlite_wal::{
        WalInitOptions, incremental_vacuum, is_recoverable_sqlite_error, open_or_recreate_wal,
        remove_db_files,
    },
};

const FILE_NAME: &str = ".astrcode-session-index.sqlite3";
const SCHEMA_VERSION: i32 = 3;
const MAX_SEARCH_TEXT_BYTES: usize = 8 * 1024;
pub(crate) const MAX_MESSAGE_PREVIEW_BYTES: usize = 4 * 1024;
const MAX_CONTEXT_PREVIEW_BYTES: usize = 512;
const MAX_HIT_SNIPPET_BYTES: usize = 512;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const INCREMENTAL_VACUUM_PAGES: usize = 64;

const SCHEMA_SQL: &str = r#"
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
    model_override_profile TEXT,
    model_override_id      TEXT,
    parent_session_id      TEXT,
    phase                  TEXT NOT NULL,
    latest_cursor          INTEGER NOT NULL,
    first_user_message     TEXT,
    source_extension       TEXT,
    search_text            TEXT NOT NULL DEFAULT '',
    indexed_msg_seq        INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE IF NOT EXISTS session_messages (
    id           INTEGER PRIMARY KEY,
    session_id   TEXT NOT NULL,
    seq          INTEGER NOT NULL,
    message_id   TEXT,
    role         TEXT NOT NULL,
    timestamp    TEXT NOT NULL,
    text_preview TEXT NOT NULL,
    UNIQUE(session_id, seq)
) STRICT;

CREATE INDEX IF NOT EXISTS idx_session_messages_session_seq
    ON session_messages (session_id, seq ASC);

CREATE INDEX IF NOT EXISTS idx_session_messages_timestamp
    ON session_messages (timestamp DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
    bi,
    uni,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TABLE IF NOT EXISTS session_messages_fts_map (
    fts_rowid  INTEGER PRIMARY KEY,
    message_pk INTEGER UNIQUE NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_sessions_active_root_updated
    ON sessions (is_recycled, is_root, updated_at DESC, session_id ASC);

CREATE INDEX IF NOT EXISTS idx_sessions_working_dir
    ON sessions (working_dir, updated_at DESC, session_id ASC);

CREATE INDEX IF NOT EXISTS idx_sessions_parent
    ON sessions (parent_session_id);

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
    model_override_profile,
    model_override_id,
    parent_session_id,
    phase,
    latest_cursor,
    first_user_message,
    source_extension,
    search_text
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19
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
    model_override_profile = excluded.model_override_profile,
    model_override_id = excluded.model_override_id,
    parent_session_id = excluded.parent_session_id,
    phase = excluded.phase,
    latest_cursor = excluded.latest_cursor,
    first_user_message = excluded.first_user_message,
    source_extension = excluded.source_extension,
    search_text = excluded.search_text
"#;

/// 单条待写入 `session_messages` 的用户或助手消息摘录。
#[derive(Debug, Clone)]
pub(crate) struct IndexedMessageRow {
    pub(crate) seq: u64,
    pub(crate) message_id: Option<String>,
    pub(crate) role: SessionMessageRole,
    pub(crate) timestamp: String,
    pub(crate) text_preview: String,
}

/// 从持久事件中提取可索引的 `user_message` / `assistant_message`，跳过大块工具输出与内部事件。
pub(crate) fn extract_indexed_message(event: &StoredEvent) -> Option<IndexedMessageRow> {
    let (role, message_id, text) = match &event.event.payload {
        DurableEventPayload::UserMessage {
            message_id, text, ..
        } => (
            SessionMessageRole::User,
            Some(message_id.as_str()),
            text.as_str(),
        ),
        DurableEventPayload::AssistantMessage {
            message_id, text, ..
        } => (
            SessionMessageRole::Assistant,
            Some(message_id.as_str()),
            text.as_str(),
        ),
        _ => return None,
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(IndexedMessageRow {
        seq: event.seq,
        message_id: message_id.map(str::to_owned),
        role,
        timestamp: format_rfc3339(event.event.timestamp),
        text_preview: utf8_prefix(trimmed, MAX_MESSAGE_PREVIEW_BYTES).to_owned(),
    })
}

/// 在单次冷日志扫描中与 `SearchTextCollector` 并行收集消息级索引行。
#[derive(Default)]
pub(crate) struct MessageRowCollector {
    rows: Vec<IndexedMessageRow>,
    max_seq: u64,
}

impl MessageRowCollector {
    pub(crate) fn observe(&mut self, event: &StoredEvent) {
        self.max_seq = self.max_seq.max(event.seq);
        if let Some(row) = extract_indexed_message(event) {
            self.rows.push(row);
        }
    }

    pub(crate) fn finish(self) -> (u64, Vec<IndexedMessageRow>) {
        (self.max_seq, self.rows)
    }
}

/// 从单个会话读出、用于写入索引的一条完整记录。
pub(super) struct IndexedSessionUpsert {
    pub(super) session_dir: PathBuf,
    pub(super) settled: bool,
    pub(super) stamp: LogStamp,
    pub(super) summary: SessionSummary,
    pub(super) search_text: String,
    /// 可选增量消息批次 `(through_seq, rows)`；仅追加 `seq > sessions.indexed_msg_seq` 的行。
    pub(super) messages: Option<(u64, Vec<IndexedMessageRow>)>,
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
    text: String,
}

impl SearchTextCollector {
    pub(crate) fn observe(&mut self, payload: &DurableEventPayload) {
        match payload {
            DurableEventPayload::UserMessage { text, .. }
            | DurableEventPayload::AssistantMessage { text, .. }
            | DurableEventPayload::RecapGenerated { text, .. } => {
                push_search_snippet(&mut self.text, text);
            },
            DurableEventPayload::TranscriptRewritten { messages, .. } => {
                // 压缩重写替换历史前缀；重置摘录以与 SessionReadModel 保持一致。
                self.text.clear();
                collect_messages_search_text(
                    &mut self.text,
                    messages.iter().map(|entry| &entry.message),
                );
            },
            _ => {},
        }
    }

    pub(crate) fn finish(self) -> String {
        self.text
    }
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

fn push_search_snippet_with_sep(buffer: &mut String, piece: &str, separator: Option<char>) -> bool {
    let trimmed = piece.trim();
    if trimmed.is_empty() || buffer.len() >= MAX_SEARCH_TEXT_BYTES {
        return false;
    }
    let separator_cost = usize::from(separator.is_some());
    let allowed = MAX_SEARCH_TEXT_BYTES
        .saturating_sub(buffer.len())
        .saturating_sub(separator_cost);
    if allowed == 0 {
        return false;
    }
    let snippet = utf8_prefix(trimmed, allowed);
    if snippet.is_empty() {
        return false;
    }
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

/// 稳态 SQLite 冷查询结果：命中索引直接返回，库重建/损坏后触发一次全量磁盘对账，
/// 不可用则回退内存过滤。
pub(super) enum FastColdQueryOutcome {
    Hit(ColdQueryResult),
    NeedsReconcile,
    Unavailable,
}

pub(super) struct SessionIndex {
    projects_base: PathBuf,
    db_path: PathBuf,
    conn: Mutex<Option<Connection>>,
    /// 单调递增的库代数：每当数据库文件被新建、因 schema 升级重建或损坏自愈时递增，
    /// 供 `FileSystemSessionRepository::query_session_catalog` 零扫描检测是否需要重新与磁盘对账。
    generation: AtomicU64,
}

impl SessionIndex {
    pub(super) fn new(projects_base: &Path) -> Self {
        Self {
            projects_base: projects_base.to_path_buf(),
            db_path: projects_base.join(FILE_NAME),
            conn: Mutex::new(None),
            generation: AtomicU64::new(1),
        }
    }

    pub(super) fn generation(&self) -> u64 {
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

    /// 返回指定活跃会话已增量索引到的最大消息序号（未入库时返回 `None`）。
    pub(super) fn indexed_msg_seq(&self, session_id: &SessionId) -> Option<u64> {
        self.with_conn("query indexed_msg_seq", |conn| {
            let seq: Option<i64> = conn
                .query_row(
                    "SELECT indexed_msg_seq FROM sessions
                     WHERE session_id = ?1 AND is_recycled = 0",
                    params![session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(seq.and_then(|v| u64::try_from(v).ok()))
        })
        .flatten()
    }

    /// 增量追加某会话 `seq > indexed_msg_seq` 的消息级 FTS5 索引行。
    pub(super) fn append_session_messages(
        &self,
        session_id: &SessionId,
        through_seq: u64,
        rows: &[IndexedMessageRow],
    ) -> bool {
        self.with_conn("append session messages", |conn| {
            let tx = conn.transaction()?;
            append_messages_in_tx(&tx, session_id.as_str(), through_seq, rows)?;
            tx.commit()
        })
        .is_some()
    }

    /// 列举活跃索引中消息水位仍落后于 `latest_cursor` 的会话，供检索前惰性增量补齐。
    pub(super) fn sessions_needing_message_backfill(
        &self,
    ) -> Option<Vec<(SessionId, PathBuf, u64)>> {
        self.with_conn("list sessions needing message backfill", |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT session_id, session_dir, indexed_msg_seq
                 FROM sessions
                 WHERE is_recycled = 0
                   AND event_format_version = ?1
                   AND indexed_msg_seq < latest_cursor",
            )?;
            let mut rows = stmt.query(params![i64::from(EVENT_FORMAT_VERSION)])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let sid = SessionId::new(row.get::<_, String>(0)?);
                let dir = PathBuf::from(row.get::<_, String>(1)?);
                let seq = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
                out.push((sid, dir, seq));
            }
            Ok(out)
        })
    }

    /// 原生消息级 FTS5 BM25 检索；若 SQLite 不可用则返回 `None` 供调用方降级回受限 JSONL 扫描。
    pub(super) fn search_messages(
        &self,
        query: &SessionMessageQuery,
        exclude_session_ids: &HashSet<SessionId>,
    ) -> Option<Vec<SessionMessageHit>> {
        let q_tokens = tokenize_query(&query.query);
        let Some(fts_expr) = q_tokens.to_fts5_match() else {
            return Some(Vec::new());
        };
        self.with_conn("search session messages", |conn| {
            run_message_fts_query(conn, query, &fts_expr, exclude_session_ids)
        })
    }

    /// 写入或更新单条会话索引记录；仅在索引写入成功时返回 `true`。
    pub(super) fn upsert_session(&self, entry: &IndexedSessionUpsert) -> bool {
        let projects_base = self.projects_base.as_path();
        self.with_conn("upsert session", |conn| {
            let tx = conn.transaction()?;
            upsert_row(&tx, projects_base, entry)?;
            if let Some((through_seq, ref rows)) = entry.messages {
                append_messages_in_tx(&tx, entry.summary.session_id.as_str(), through_seq, rows)?;
            }
            tx.commit()
        })
        .is_some()
    }

    /// 仅当索引中尚无完全一致（目录、印记、settled 状态）的记录时才构建并写入，
    /// 命中时跳过摘要与搜索文本提取以避免冷打开路径的无谓分配。
    /// `build` 收到该会话当前已落库的 `indexed_msg_seq`（若尚无记录则为 `None`），
    /// 避免回调再重入 `self.conn` 锁。
    pub(super) fn upsert_if_stale_with(
        &self,
        session_id: &SessionId,
        session_dir: &Path,
        settled: bool,
        stamp: &LogStamp,
        build: impl FnOnce(Option<u64>) -> IndexedSessionUpsert,
    ) -> bool {
        let Ok(encoded_stamp) = serde_json::to_string(stamp) else {
            return false;
        };
        let projects_base = self.projects_base.as_path();
        let mut build = Some(build);
        self.with_conn("upsert session if stale", |conn| {
            let existing: Option<(String, String, i64, i64, i64)> = conn
                .query_row(
                    "SELECT session_dir, log_stamp, settled, event_format_version, indexed_msg_seq
                     FROM sessions
                     WHERE session_id = ?1 AND is_recycled = 0",
                    params![session_id.as_str()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;
            let existing_msg_seq = existing.as_ref().and_then(|row| u64::try_from(row.4).ok());
            if let Some((dir, existing_stamp, existing_settled, format_version, _)) = existing
                && dir == session_dir.to_string_lossy()
                && existing_stamp == encoded_stamp
                && format_version == i64::from(EVENT_FORMAT_VERSION)
                && (!settled || existing_settled != 0)
            {
                return Ok(true);
            }
            if let Some(builder) = build.take() {
                let entry = builder(existing_msg_seq);
                let tx = conn.transaction()?;
                upsert_row(&tx, projects_base, &entry)?;
                if let Some((through_seq, ref rows)) = entry.messages {
                    append_messages_in_tx(
                        &tx,
                        entry.summary.session_id.as_str(),
                        through_seq,
                        rows,
                    )?;
                }
                tx.commit()?;
            }
            Ok(true)
        })
        .unwrap_or(false)
    }

    /// 在单一事务中批量写入多条冷扫描结果，避免逐行提交开销。
    pub(super) fn upsert_batch(&self, entries: &[IndexedSessionUpsert]) {
        if entries.is_empty() {
            return;
        }
        let projects_base = self.projects_base.as_path();
        let _ = self.with_conn("batch upsert sessions", |conn| {
            upsert_batch_in_tx(conn, projects_base, entries)
        });
    }

    /// 一次性读取全部活跃索引条目（`root_only = true` 仅根会话）。
    pub(super) fn load_active_entries(
        &self,
        root_only: bool,
    ) -> HashMap<SessionId, IndexedSessionEntry> {
        macro_rules! active_entries_select {
            () => {
                "SELECT session_id, created_at, updated_at, working_dir, model_id,
                        model_override_profile, model_override_id, parent_session_id,
                        phase, latest_cursor, first_user_message, source_extension,
                        session_dir, settled, log_stamp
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
            Ok(entries)
        })
        .unwrap_or_default()
    }

    /// O(1) 查询会话目录提示；调用方须在磁盘上二次验证目录仍存在。
    pub(super) fn lookup_dir(&self, session_id: &SessionId, recycled: bool) -> Option<PathBuf> {
        self.with_conn("lookup session dir", |conn| {
            let dir: Option<String> = conn
                .query_row(
                    "SELECT session_dir FROM sessions
                     WHERE session_id = ?1 AND is_recycled = ?2",
                    params![session_id.as_str(), i64::from(recycled)],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(dir.map(PathBuf::from))
        })
        .flatten()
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
    pub(super) fn reconcile_or_query_cold_summaries(
        &self,
        valid_active_ids: &HashSet<SessionId>,
        cold_ids: &[SessionId],
        root_only: bool,
        query: &SessionQuery,
        exclude_ids: &HashSet<SessionId>,
        fetch_limit: Option<usize>,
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
    ) -> FastColdQueryOutcome {
        match self.with_conn("fast query session summaries", |conn| {
            let current_generation = self.generation();
            if current_generation != expected_generation {
                return Ok(FastColdQueryOutcome::NeedsReconcile);
            }
            Ok(FastColdQueryOutcome::Hit(run_cold_query(
                conn,
                query,
                exclude_ids,
                fetch_limit,
                current_generation,
            )?))
        }) {
            Some(outcome) => outcome,
            None => FastColdQueryOutcome::Unavailable,
        }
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
                        if freshly_initialized {
                            self.generation.fetch_add(1, Ordering::AcqRel);
                        }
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
    let mut find_fts_stmt = tx.prepare_cached(
        "SELECT map.fts_rowid
         FROM session_messages_fts_map map
         JOIN session_messages m ON m.id = map.message_pk
         WHERE m.session_id = ?1",
    )?;
    let mut del_fts_stmt =
        tx.prepare_cached("DELETE FROM session_messages_fts WHERE rowid = ?1")?;
    let mut del_map_stmt = tx.prepare_cached(
        "DELETE FROM session_messages_fts_map
         WHERE message_pk IN (SELECT id FROM session_messages WHERE session_id = ?1)",
    )?;
    let mut del_msgs_stmt =
        tx.prepare_cached("DELETE FROM session_messages WHERE session_id = ?1")?;
    let mut del_sess_stmt = tx.prepare_cached("DELETE FROM sessions WHERE session_id = ?1")?;
    let mut deleted = 0usize;
    for id in ids {
        let fts_rowids: Vec<i64> = find_fts_stmt
            .query_map(params![id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for rowid in fts_rowids {
            del_fts_stmt.execute(params![rowid])?;
        }
        del_map_stmt.execute(params![id])?;
        del_msgs_stmt.execute(params![id])?;
        deleted = deleted.saturating_add(del_sess_stmt.execute(params![id])?);
    }
    Ok(deleted)
}

fn append_messages_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    through_seq: u64,
    rows: &[IndexedMessageRow],
) -> rusqlite::Result<()> {
    let current_seq: Option<i64> = tx
        .query_row(
            "SELECT indexed_msg_seq FROM sessions WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current_raw) = current_seq else {
        return Ok(());
    };
    let current = u64::try_from(current_raw).unwrap_or(0);

    let mut insert_msg = tx.prepare_cached(
        "INSERT OR IGNORE INTO session_messages
            (session_id, seq, message_id, role, timestamp, text_preview)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut insert_fts =
        tx.prepare_cached("INSERT INTO session_messages_fts (bi, uni) VALUES (?1, ?2)")?;
    let mut insert_map = tx.prepare_cached(
        "INSERT INTO session_messages_fts_map (fts_rowid, message_pk) VALUES (?1, ?2)",
    )?;

    let mut max_seen = current;
    for row in rows {
        if row.seq <= current {
            continue;
        }
        max_seen = max_seen.max(row.seq);
        let Ok(seq_i64) = i64::try_from(row.seq) else {
            continue;
        };
        let inserted = insert_msg.execute(params![
            session_id,
            seq_i64,
            row.message_id.as_deref(),
            row.role.as_str(),
            row.timestamp.as_str(),
            row.text_preview.as_str(),
        ])?;
        if inserted == 1 {
            let message_pk = tx.last_insert_rowid();
            let tokenized = tokenize_for_index(&row.text_preview, None);
            if !tokenized.bi.is_empty() || !tokenized.uni.is_empty() {
                insert_fts.execute(params![tokenized.bi_fts_text(), tokenized.uni_fts_text()])?;
                let fts_rowid = tx.last_insert_rowid();
                insert_map.execute(params![fts_rowid, message_pk])?;
            }
        }
    }

    let next_indexed = max_seen.max(through_seq);
    if next_indexed > current
        && let Ok(next_i64) = i64::try_from(next_indexed)
    {
        tx.execute(
            "UPDATE sessions SET indexed_msg_seq = ?2 WHERE session_id = ?1",
            params![session_id, next_i64],
        )?;
    }
    Ok(())
}

fn run_message_fts_query(
    conn: &Connection,
    query: &SessionMessageQuery,
    fts_expr: &str,
    exclude_session_ids: &HashSet<SessionId>,
) -> rusqlite::Result<Vec<SessionMessageHit>> {
    let limit = query.effective_limit();
    let ctx_win = query.effective_context_window();

    let mut conditions = vec![
        "session_messages_fts MATCH ?".to_owned(),
        "s.is_recycled = 0".to_owned(),
        "s.event_format_version = ?".to_owned(),
    ];
    let mut bind_values = vec![
        Value::Text(fts_expr.to_owned()),
        Value::Integer(i64::from(EVENT_FORMAT_VERSION)),
    ];

    if let Some(ref wd) = query.working_dir {
        conditions.push("s.working_dir = ?".to_owned());
        bind_values.push(Value::Text(wd.clone()));
    }
    match &query.source_extension {
        SessionSourceFilter::UserOnly => {
            conditions.push("s.source_extension IS NULL".to_owned());
        },
        SessionSourceFilter::Extension(ext) => {
            conditions.push("s.source_extension = ?".to_owned());
            bind_values.push(Value::Text(ext.clone()));
        },
        SessionSourceFilter::Any => {},
    }
    if let Some(ref session_ids) = query.session_ids {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; session_ids.len()].join(", ");
        conditions.push(format!("m.session_id IN ({placeholders})"));
        for sid in session_ids {
            bind_values.push(Value::Text(sid.as_str().to_owned()));
        }
    }
    if !exclude_session_ids.is_empty() {
        let placeholders = vec!["?"; exclude_session_ids.len()].join(", ");
        conditions.push(format!("m.session_id NOT IN ({placeholders})"));
        for sid in exclude_session_ids {
            bind_values.push(Value::Text(sid.as_str().to_owned()));
        }
    }
    if let Some(ref roles) = query.roles {
        if roles.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; roles.len()].join(", ");
        conditions.push(format!("m.role IN ({placeholders})"));
        for role in roles {
            bind_values.push(Value::Text(role.as_str().to_owned()));
        }
    }
    if let Some(ref from) = query.time_from {
        conditions.push("m.timestamp >= ?".to_owned());
        bind_values.push(Value::Text(from.clone()));
    }
    if let Some(ref to) = query.time_to {
        conditions.push("m.timestamp <= ?".to_owned());
        bind_values.push(Value::Text(to.clone()));
    }

    let sql = format!(
        "SELECT m.session_id, s.working_dir, s.source_extension,
                m.seq, m.message_id, m.role, m.timestamp, m.text_preview,
                (-bm25(session_messages_fts)) AS score
         FROM session_messages_fts
         JOIN session_messages_fts_map map ON map.fts_rowid = session_messages_fts.rowid
         JOIN session_messages m ON m.id = map.message_pk
         JOIN sessions s ON s.session_id = m.session_id
         WHERE {}
         ORDER BY bm25(session_messages_fts) ASC, m.timestamp DESC, m.seq DESC
         LIMIT ?",
        conditions.join(" AND ")
    );
    bind_values.push(Value::Integer(i64::try_from(limit).unwrap_or(30)));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bind_values.iter()))?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        let session_id = SessionId::new(row.get::<_, String>(0)?);
        let working_dir: String = row.get(1)?;
        let source_extension: Option<String> = row.get(2)?;
        let seq = u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0);
        let message_id: Option<String> = row.get(4)?;
        let role_str: String = row.get(5)?;
        let Some(role) = SessionMessageRole::parse(&role_str) else {
            continue;
        };
        let timestamp: String = row.get(6)?;
        let preview: String = row.get(7)?;
        let raw_score: f64 = row.get(8)?;
        let score = if raw_score.is_finite() {
            raw_score.max(0.0)
        } else {
            0.0
        };
        hits.push(SessionMessageHit {
            session_id,
            working_dir,
            source_extension,
            seq,
            message_id,
            role,
            timestamp,
            snippet: utf8_prefix(&preview, MAX_HIT_SNIPPET_BYTES).to_owned(),
            score,
            context: Vec::new(),
        });
    }
    drop(rows);
    drop(stmt);

    if ctx_win > 0 && !hits.is_empty() {
        let mut prev_stmt = conn.prepare_cached(
            "SELECT seq, message_id, role, timestamp, text_preview
             FROM session_messages
             WHERE session_id = ?1 AND seq < ?2
             ORDER BY seq DESC
             LIMIT ?3",
        )?;
        let mut next_stmt = conn.prepare_cached(
            "SELECT seq, message_id, role, timestamp, text_preview
             FROM session_messages
             WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let win_i64 = i64::try_from(ctx_win).unwrap_or(1);
        for hit in &mut hits {
            let Ok(seq_i64) = i64::try_from(hit.seq) else {
                continue;
            };
            let mut prev_entries: Vec<SessionMessageContextEntry> = prev_stmt
                .query_map(
                    params![hit.session_id.as_str(), seq_i64, win_i64],
                    decode_context_row,
                )?
                .filter_map(Result::ok)
                .flatten()
                .collect();
            prev_entries.reverse();
            let next_entries: Vec<SessionMessageContextEntry> = next_stmt
                .query_map(
                    params![hit.session_id.as_str(), seq_i64, win_i64],
                    decode_context_row,
                )?
                .filter_map(Result::ok)
                .flatten()
                .collect();
            hit.context.extend(prev_entries);
            hit.context.extend(next_entries);
        }
    }

    Ok(hits)
}

fn decode_context_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Option<SessionMessageContextEntry>> {
    let seq = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
    let message_id: Option<String> = row.get(1)?;
    let role_str: String = row.get(2)?;
    let Some(role) = SessionMessageRole::parse(&role_str) else {
        return Ok(None);
    };
    let timestamp: String = row.get(3)?;
    let text_preview: String = row.get(4)?;
    Ok(Some(SessionMessageContextEntry {
        seq,
        message_id,
        role,
        timestamp,
        text_preview: utf8_prefix(&text_preview, MAX_CONTEXT_PREVIEW_BYTES).to_owned(),
    }))
}

fn run_cold_query(
    conn: &Connection,
    query: &SessionQuery,
    exclude_ids: &HashSet<SessionId>,
    fetch_limit: Option<usize>,
    generation: u64,
) -> rusqlite::Result<ColdQueryResult> {
    let mut from_clause = String::from(" FROM sessions AS s");
    let mut conditions = vec![
        "s.is_recycled = 0".to_owned(),
        "s.event_format_version = ?".to_owned(),
    ];
    let mut bind_values = vec![Value::Integer(i64::from(EVENT_FORMAT_VERSION))];

    let (fts_match, short_tokens) = split_search_tokens(query.text.as_deref());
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
    let count_matching = || -> rusqlite::Result<usize> {
        let count_sql = format!("SELECT count(*){from_where}");
        let raw: i64 = conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(bind_values.iter()),
            |row| row.get(0),
        )?;
        Ok(usize::try_from(raw).unwrap_or(0))
    };

    if fetch_limit == Some(0) {
        return Ok(ColdQueryResult {
            summaries: Vec::new(),
            total_count: count_matching()?,
            generation,
        });
    }

    let total_count_from_sql = if fetch_limit.is_some() {
        Some(count_matching()?)
    } else {
        None
    };

    let mut select_sql = format!(
        "SELECT s.session_id, s.created_at, s.updated_at, s.working_dir, s.model_id,
                s.model_override_profile, s.model_override_id, s.parent_session_id,
                s.phase, s.latest_cursor, s.first_user_message, s.source_extension
         {from_where}
         ORDER BY s.updated_at DESC, s.session_id ASC"
    );
    if let Some(limit) = fetch_limit {
        select_sql.push_str(" LIMIT ?");
        bind_values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    }

    let mut stmt = conn.prepare(&select_sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(bind_values.iter()))?;
    let mut summaries = Vec::new();
    while let Some(row) = rows.next()? {
        summaries.push(decode_summary_columns(row)?);
    }
    let total_count = total_count_from_sql.unwrap_or(summaries.len());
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
                                PRAGMA foreign_keys = OFF;",
            ensure_wal_on_existing: false,
            label: "session_index",
        },
        |conn| {
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM sessions LIMIT 1", [], |row| row.get(0))
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM sessions_fts LIMIT 1", [], |row| row.get(0))
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM session_messages LIMIT 1", [], |row| {
                    row.get(0)
                })
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM session_messages_fts LIMIT 1", [], |row| {
                    row.get(0)
                })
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
    for entry in entries {
        let upserted = {
            let mut stmt = tx.prepare_cached(UPSERT_SQL)?;
            execute_upsert(&mut stmt, projects_base, entry)
        };
        match upserted {
            Ok(()) => {
                if let Some((through_seq, ref rows)) = entry.messages {
                    append_messages_in_tx(
                        &tx,
                        entry.summary.session_id.as_str(),
                        through_seq,
                        rows,
                    )?;
                }
            },
            Err(rusqlite::Error::ToSqlConversionFailure(error)) => {
                tracing::warn!(
                    session_id = %entry.summary.session_id,
                    error = %error,
                    "skipping invalid session index entry during batch upsert"
                );
            },
            Err(other) => return Err(other),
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
    let (override_profile, override_id) = match entry.summary.model_override.as_ref() {
        Some(override_cfg) => (
            Some(override_cfg.profile_name.as_str()),
            Some(override_cfg.model_id.as_str()),
        ),
        None => (None, None),
    };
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
        override_profile,
        override_id,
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
    let session_dir = PathBuf::from(row.get::<_, String>(12)?);
    let settled =
        row.get::<_, i64>(13)? != 0 && matches!(summary.phase, Phase::Idle | Phase::Error);
    let stamp_json: String = row.get(14)?;
    let stamp = serde_json::from_str::<LogStamp>(&stamp_json)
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

/// 解码列 0..12 的 `SessionSummary` 固定列序（`load_active_entries` 与 `run_cold_query` 共用）。
fn decode_summary_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let session_id = SessionId::new(row.get::<_, String>(0)?);
    let created_at: String = row.get(1)?;
    let updated_at: String = row.get(2)?;
    let working_dir: String = row.get(3)?;
    let model_id: String = row.get(4)?;
    let override_profile: Option<String> = row.get(5)?;
    let override_id: Option<String> = row.get(6)?;
    let parent_session_id = row.get::<_, Option<String>>(7)?.map(SessionId::new);
    let phase_str: String = row.get(8)?;
    let phase = str_to_phase(&phase_str)
        .ok_or_else(|| corrupt_index_row(format!("invalid session phase '{phase_str}'")))?;
    let latest_cursor_raw: i64 = row.get(9)?;
    let latest_cursor = u64::try_from(latest_cursor_raw)
        .map_err(|_| corrupt_index_row(format!("negative latest_cursor {latest_cursor_raw}")))?;
    let first_user_message: Option<String> = row.get(10)?;
    let source_extension: Option<String> = row.get(11)?;
    let model_override = match (override_profile, override_id) {
        (Some(profile_name), Some(model_id)) => Some(SessionModelOverride {
            profile_name,
            model_id,
        }),
        (None, None) => None,
        _ => {
            return Err(corrupt_index_row(
                "malformed partial model_override columns in session index",
            ));
        },
    };
    Ok(SessionSummary {
        session_id,
        created_at,
        updated_at,
        working_dir,
        model_id,
        model_override,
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
