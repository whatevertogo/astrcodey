//! SQLite WAL 持久化句柄、并发只读连接池、事件投影与损坏自愈。

use std::path::{Path, PathBuf};

use astrcode_core::{
    event::{DurableEventPayload, EVENT_FORMAT_VERSION, StoredEvent},
    message_attachment::MessageAttachment,
    types::SessionId,
};
use astrcode_protocol::http::ConversationBlockDto;
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use super::super::{
    PageBudget, TimelineEntry, TimelinePosition, block_id, durable_block_from_payload,
    externalized_attachments_hydrated_bytes, fork_user_attachments_by_id,
    persisted_transcript_blocks, tool_call_status, tool_terminal_metadata,
};

// testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
#[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
pub(super) const FILE_NAME: &str = ".astrcode-conversation-timeline.sqlite3";
const TIMELINE_SCHEMA_VERSION: i32 = 2;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const EVENT_ITEM_INDEX: i64 = -1;
const MAX_IDLE_READERS: usize = 8;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS timeline_sessions (
    session_id           TEXT PRIMARY KEY,
    projected_seq        INTEGER NOT NULL,
    session_created_ns   TEXT NOT NULL,
    event_format_version INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS timeline_items (
    session_id           TEXT NOT NULL,
    event_seq            INTEGER NOT NULL,
    item_index           INTEGER NOT NULL,
    block_id             TEXT NOT NULL,
    encoded_bytes        INTEGER NOT NULL,
    block_json           TEXT NOT NULL,
    raw_attachments_json TEXT,
    PRIMARY KEY (session_id, event_seq, item_index)
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_timeline_items_session_block
    ON timeline_items (session_id, block_id);

CREATE TABLE IF NOT EXISTS timeline_forks (
    session_id TEXT NOT NULL,
    event_seq  INTEGER NOT NULL,
    item_count INTEGER NOT NULL,
    PRIMARY KEY (session_id, event_seq)
) STRICT;
"#;

#[derive(Clone)]
enum DbTarget {
    // testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
    #[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
    File(PathBuf),
    #[cfg(any(test, feature = "testing"))]
    InMemory,
}

#[derive(Debug, Default)]
struct DbLifecycle {
    initialized: bool,
}

/// 读写分离的 SQLite WAL 连接容器。
///
/// 锁获取顺序不变式：`lifecycle` -> `readers` / `writer`；绝不在持有 `readers` 或 `writer` 时
/// 获取 `lifecycle`，且 `readers` 仅在弹出/归还空闲连接时短暂加锁，查询全程无锁并发执行。
/// 常规 WAL 读与写都只持 `lifecycle.read()`，彼此并发；仅建库、重置与损坏重建持
/// `lifecycle.write()`，确保删库前关闭全部句柄（防止 Windows 共享冲突）。
pub(super) struct SqliteTimelineDb {
    target: DbTarget,
    lifecycle: RwLock<DbLifecycle>,
    writer: Mutex<Option<Connection>>,
    readers: Mutex<Vec<Connection>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConfirmedSessionHead {
    pub(super) confirmed_seq: u64,
    pub(super) session_created_ns: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProjectedSessionState {
    pub(super) projected_seq: u64,
    pub(super) session_created_ns: String,
    pub(super) event_format_version: u32,
}

impl ProjectedSessionState {
    pub(super) fn matches_head(&self, head: &ConfirmedSessionHead) -> bool {
        self.event_format_version == EVENT_FORMAT_VERSION
            && self.session_created_ns == head.session_created_ns
            && self.projected_seq == head.confirmed_seq
    }

    pub(super) fn can_increment_to(&self, head: &ConfirmedSessionHead) -> bool {
        self.event_format_version == EVENT_FORMAT_VERSION
            && self.session_created_ns == head.session_created_ns
            && self.projected_seq < head.confirmed_seq
    }
}

enum SqlOpError {
    MissingToolDeclaration,
    Encode(serde_json::Error),
    Sqlite(rusqlite::Error),
}

pub(super) enum QueryPageResult {
    Ready {
        entries: Vec<TimelineEntry>,
        dropped_items: bool,
        align_to_turn_start: bool,
    },
    NeedsResync,
    InvalidCursor,
}

pub(super) enum DbOpError {
    MissingToolDeclaration,
    Encode(serde_json::Error),
    Unavailable,
}

impl SqliteTimelineDb {
    // testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
    #[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
    pub(super) fn open_file(db_path: PathBuf) -> Self {
        Self {
            target: DbTarget::File(db_path),
            lifecycle: RwLock::new(DbLifecycle::default()),
            writer: Mutex::new(None),
            readers: Mutex::new(Vec::new()),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn in_memory() -> Self {
        Self {
            target: DbTarget::InMemory,
            lifecycle: RwLock::new(DbLifecycle::default()),
            writer: Mutex::new(None),
            readers: Mutex::new(Vec::new()),
        }
    }

    fn label(&self) -> String {
        match &self.target {
            DbTarget::File(path) => path.display().to_string(),
            #[cfg(any(test, feature = "testing"))]
            DbTarget::InMemory => ":memory:".into(),
        }
    }

    fn file_path(&self) -> Option<&Path> {
        match &self.target {
            DbTarget::File(path) => Some(path.as_path()),
            #[cfg(any(test, feature = "testing"))]
            DbTarget::InMemory => None,
        }
    }

    #[cfg(test)]
    pub(super) fn close_connections(&self) {
        let mut state = self.lifecycle.write();
        self.readers.lock().clear();
        *self.writer.lock() = None;
        state.initialized = false;
    }

    #[cfg(test)]
    pub(super) fn idle_reader_count(&self) -> usize {
        self.readers.lock().len()
    }

    pub(super) fn reset_database(&self) {
        let mut state = self.lifecycle.write();
        self.readers.lock().clear();
        *self.writer.lock() = None;
        state.initialized = false;
        if let Some(path) = self.file_path() {
            remove_db_files(path);
        }
    }

    fn ensure_initialized(&self, op_name: &'static str) -> Result<(), DbOpError> {
        if self.lifecycle.read().initialized {
            return Ok(());
        }
        let mut state = self.lifecycle.write();
        if state.initialized {
            return Ok(());
        }
        match open_or_recreate(&self.target) {
            Ok(conn) => {
                *self.writer.lock() = Some(conn);
                state.initialized = true;
                Ok(())
            },
            Err(error) => {
                tracing::warn!(
                    target_db = %self.label(),
                    op = op_name,
                    %error,
                    "conversation timeline sqlite unavailable; falling back to JSONL"
                );
                Err(DbOpError::Unavailable)
            },
        }
    }

    fn rebuild_after_corruption(&self, op_name: &'static str, error: &rusqlite::Error) {
        tracing::warn!(
            target_db = %self.label(),
            op = op_name,
            %error,
            "rebuilding corrupted conversation timeline sqlite database"
        );
        self.reset_database();
    }

    fn with_writer<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> Result<T, SqlOpError>,
    ) -> Result<T, DbOpError> {
        for attempt in 0..2 {
            self.ensure_initialized(op_name)?;
            let outcome = {
                let state = self.lifecycle.read();
                if !state.initialized {
                    continue;
                }
                let mut slot = self.writer.lock();
                let Some(conn) = slot.as_mut() else {
                    continue;
                };
                op(conn)
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(SqlOpError::MissingToolDeclaration) => {
                    return Err(DbOpError::MissingToolDeclaration);
                },
                Err(SqlOpError::Encode(error)) => return Err(DbOpError::Encode(error)),
                Err(SqlOpError::Sqlite(error))
                    if attempt == 0 && is_recoverable_sqlite_error(&error) =>
                {
                    self.rebuild_after_corruption(op_name, &error);
                },
                Err(SqlOpError::Sqlite(error)) => {
                    tracing::warn!(
                        target_db = %self.label(),
                        op = op_name,
                        %error,
                        "conversation timeline sqlite write failed; falling back to JSONL"
                    );
                    return Err(DbOpError::Unavailable);
                },
            }
        }
        Err(DbOpError::Unavailable)
    }

    fn with_reader<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> Result<T, SqlOpError>,
    ) -> Result<T, DbOpError> {
        let Some(db_path) = self.file_path() else {
            return self.with_writer(op_name, op);
        };

        for attempt in 0..2 {
            self.ensure_initialized(op_name)?;
            let outcome = {
                let state = self.lifecycle.read();
                if !state.initialized {
                    continue;
                }
                let mut conn = match self.readers.lock().pop() {
                    Some(conn) => conn,
                    None => match open_read_only_file(db_path) {
                        Ok(conn) => conn,
                        Err(error) if attempt == 0 && is_recoverable_sqlite_error(&error) => {
                            drop(state);
                            self.rebuild_after_corruption(op_name, &error);
                            continue;
                        },
                        Err(error) => {
                            tracing::warn!(
                                target_db = %self.label(),
                                op = op_name,
                                %error,
                                "conversation timeline sqlite reader unavailable; falling back to JSONL"
                            );
                            return Err(DbOpError::Unavailable);
                        },
                    },
                };
                let result = op(&mut conn);
                if !matches!(result, Err(SqlOpError::Sqlite(_))) {
                    let mut pool = self.readers.lock();
                    if pool.len() < MAX_IDLE_READERS {
                        pool.push(conn);
                    }
                }
                result
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(SqlOpError::MissingToolDeclaration) => {
                    return Err(DbOpError::MissingToolDeclaration);
                },
                Err(SqlOpError::Encode(error)) => return Err(DbOpError::Encode(error)),
                Err(SqlOpError::Sqlite(error))
                    if attempt == 0 && is_recoverable_sqlite_error(&error) =>
                {
                    self.rebuild_after_corruption(op_name, &error);
                },
                Err(SqlOpError::Sqlite(error)) => {
                    tracing::warn!(
                        target_db = %self.label(),
                        op = op_name,
                        %error,
                        "conversation timeline sqlite read failed; falling back to JSONL"
                    );
                    return Err(DbOpError::Unavailable);
                },
            }
        }
        Err(DbOpError::Unavailable)
    }

    pub(super) fn session_state(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<ProjectedSessionState>, DbOpError> {
        self.with_reader("read timeline session state", |conn| {
            read_session_state(conn, session_id.as_str())
        })
    }

    pub(super) fn delete_session(&self, session_id: &SessionId) {
        let _ = self.with_writer("delete timeline session", |conn| {
            let tx = conn.transaction().map_err(SqlOpError::Sqlite)?;
            delete_session_tx(&tx, session_id.as_str()).map_err(SqlOpError::Sqlite)?;
            tx.commit().map_err(SqlOpError::Sqlite)?;
            Ok(())
        });
    }

    pub(super) fn apply_event_chunk(
        &self,
        session_id: &SessionId,
        session_created_ns: &str,
        reset_session: bool,
        events: &[StoredEvent],
    ) -> Result<Option<u64>, DbOpError> {
        self.with_writer("project timeline chunk", |conn| {
            let tx = conn.transaction().map_err(SqlOpError::Sqlite)?;
            let mut current_projected_seq: Option<u64> = if reset_session {
                delete_session_tx(&tx, session_id.as_str()).map_err(SqlOpError::Sqlite)?;
                None
            } else {
                tx.query_row(
                    "SELECT projected_seq FROM timeline_sessions WHERE session_id = ?1",
                    params![session_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(SqlOpError::Sqlite)?
                .and_then(|seq| u64::try_from(seq).ok())
            };

            let mut last_applied_seq = current_projected_seq;
            for stored in events {
                if current_projected_seq.is_some_and(|projected| stored.seq <= projected) {
                    continue;
                }
                project_stored_event(&tx, session_id.as_str(), stored)?;
                current_projected_seq = Some(stored.seq);
                last_applied_seq = Some(stored.seq);
            }

            if let Some(projected_seq) = last_applied_seq {
                let seq_i64 = i64::try_from(projected_seq).map_err(|_| {
                    SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
                })?;
                tx.execute(
                    "INSERT INTO timeline_sessions (
                         session_id, projected_seq, session_created_ns, event_format_version
                     ) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(session_id) DO UPDATE SET
                         projected_seq = excluded.projected_seq,
                         session_created_ns = excluded.session_created_ns,
                         event_format_version = excluded.event_format_version",
                    params![
                        session_id.as_str(),
                        seq_i64,
                        session_created_ns,
                        i64::from(EVENT_FORMAT_VERSION),
                    ],
                )
                .map_err(SqlOpError::Sqlite)?;
            }

            tx.commit().map_err(SqlOpError::Sqlite)?;
            Ok(last_applied_seq)
        })
    }

    pub(super) fn query_page_if_current(
        &self,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
        before: Option<TimelinePosition>,
        budget: PageBudget,
    ) -> Result<QueryPageResult, DbOpError> {
        self.with_reader("query timeline page", |conn| {
            let state = read_session_state(conn, session_id.as_str())?;
            if !state
                .as_ref()
                .is_some_and(|existing| existing.matches_head(head))
            {
                return Ok(QueryPageResult::NeedsResync);
            }

            match before {
                Some(TimelinePosition::ForkItem {
                    event_seq,
                    item_index,
                }) => {
                    let Ok(seq_i64) = i64::try_from(event_seq) else {
                        return Ok(QueryPageResult::InvalidCursor);
                    };
                    let Ok(idx_i64) = i64::try_from(item_index) else {
                        return Ok(QueryPageResult::InvalidCursor);
                    };
                    let item_count: Option<i64> = conn
                        .query_row(
                            "SELECT item_count FROM timeline_forks
                             WHERE session_id = ?1 AND event_seq = ?2",
                            params![session_id.as_str(), seq_i64],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(SqlOpError::Sqlite)?;
                    let Some(item_count) = item_count else {
                        return Ok(QueryPageResult::InvalidCursor);
                    };
                    if idx_i64 > item_count {
                        return Ok(QueryPageResult::InvalidCursor);
                    }
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT event_seq, item_index, encoded_bytes, block_json,
                                    raw_attachments_json
                             FROM timeline_items
                             WHERE session_id = ?1 AND event_seq = ?2
                               AND item_index >= 0 AND item_index < ?3
                             ORDER BY item_index DESC",
                        )
                        .map_err(SqlOpError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str(), seq_i64, idx_i64])
                        .map_err(SqlOpError::Sqlite)?;
                    let (entries, dropped_items) = collect_bounded_rows(rows, budget)?;
                    Ok(QueryPageResult::Ready {
                        entries,
                        dropped_items,
                        align_to_turn_start: false,
                    })
                },
                Some(TimelinePosition::Event(before_seq)) => {
                    let seq_i64 = i64::try_from(before_seq).unwrap_or(i64::MAX);
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT event_seq, item_index, encoded_bytes, block_json,
                                    raw_attachments_json
                             FROM timeline_items
                             WHERE session_id = ?1 AND event_seq < ?2
                             ORDER BY event_seq DESC, item_index DESC",
                        )
                        .map_err(SqlOpError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str(), seq_i64])
                        .map_err(SqlOpError::Sqlite)?;
                    let (entries, dropped_items) = collect_bounded_rows(rows, budget)?;
                    Ok(QueryPageResult::Ready {
                        entries,
                        dropped_items,
                        align_to_turn_start: true,
                    })
                },
                None => {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT event_seq, item_index, encoded_bytes, block_json,
                                    raw_attachments_json
                             FROM timeline_items
                             WHERE session_id = ?1
                             ORDER BY event_seq DESC, item_index DESC",
                        )
                        .map_err(SqlOpError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str()])
                        .map_err(SqlOpError::Sqlite)?;
                    let (entries, dropped_items) = collect_bounded_rows(rows, budget)?;
                    Ok(QueryPageResult::Ready {
                        entries,
                        dropped_items,
                        align_to_turn_start: true,
                    })
                },
            }
        })
    }
}

fn read_session_state(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ProjectedSessionState>, SqlOpError> {
    let row: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT projected_seq, session_created_ns, event_format_version
             FROM timeline_sessions
             WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(SqlOpError::Sqlite)?;
    let Some((projected_seq, session_created_ns, event_format_version)) = row else {
        return Ok(None);
    };
    let (Ok(projected_seq), Ok(event_format_version)) = (
        u64::try_from(projected_seq),
        u32::try_from(event_format_version),
    ) else {
        return Ok(None);
    };
    Ok(Some(ProjectedSessionState {
        projected_seq,
        session_created_ns,
        event_format_version,
    }))
}

fn delete_session_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM timeline_items WHERE session_id = ?1",
        params![session_id],
    )?;
    tx.execute(
        "DELETE FROM timeline_forks WHERE session_id = ?1",
        params![session_id],
    )?;
    tx.execute(
        "DELETE FROM timeline_sessions WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

fn project_stored_event(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    stored: &StoredEvent,
) -> Result<(), SqlOpError> {
    let seq_i64 = i64::try_from(stored.seq)
        .map_err(|_| SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;

    match &stored.event.payload {
        DurableEventPayload::ToolCallSettled {
            call_id,
            outcome,
            result,
        } => {
            let block_json: Option<String> = tx
                .query_row(
                    "SELECT block_json
                     FROM timeline_items
                     WHERE session_id = ?1 AND block_id = ?2",
                    params![session_id, call_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(SqlOpError::Sqlite)?;
            let Some(block_json) = block_json else {
                return Err(SqlOpError::MissingToolDeclaration);
            };
            let mut block: ConversationBlockDto =
                serde_json::from_str(&block_json).map_err(SqlOpError::Encode)?;
            if let ConversationBlockDto::ToolCall {
                status,
                text,
                metadata,
                ..
            } = &mut block
            {
                *status = tool_call_status(*outcome);
                *text = result.content.clone();
                *metadata = tool_terminal_metadata(&result.metadata, result.duration_ms);
            } else {
                return Err(SqlOpError::MissingToolDeclaration);
            }
            let updated_json = serde_json::to_string(&block).map_err(SqlOpError::Encode)?;
            let bytes_i64 = i64::try_from(updated_json.len()).unwrap_or(i64::MAX);
            tx.execute(
                "UPDATE timeline_items
                 SET encoded_bytes = ?3, block_json = ?4
                 WHERE session_id = ?1 AND block_id = ?2",
                params![session_id, call_id.as_str(), bytes_i64, updated_json],
            )
            .map_err(SqlOpError::Sqlite)?;
        },
        DurableEventPayload::SessionForked { messages, .. } => {
            let fork_blocks = persisted_transcript_blocks(messages, stored.seq);
            let fork_attachments = fork_user_attachments_by_id(messages);
            let item_count = i64::try_from(fork_blocks.len()).unwrap_or(i64::MAX);
            tx.execute(
                "INSERT INTO timeline_forks (session_id, event_seq, item_count)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id, event_seq) DO UPDATE SET
                     item_count = excluded.item_count",
                params![session_id, seq_i64, item_count],
            )
            .map_err(SqlOpError::Sqlite)?;

            for (item_index, block) in fork_blocks.into_iter().enumerate() {
                let idx_i64 = i64::try_from(item_index).unwrap_or(i64::MAX);
                let id = block_id(&block).to_owned();
                let raw = fork_attachments.get(&id).map(Vec::as_slice);
                upsert_timeline_item(tx, session_id, seq_i64, idx_i64, &block, raw)?;
            }
        },
        payload => {
            let raw_attachments = match payload {
                DurableEventPayload::UserMessage { attachments, .. }
                    if attachments.iter().any(|att| att.is_externalized()) =>
                {
                    Some(attachments.as_slice())
                },
                _ => None,
            };
            let Some(block) =
                durable_block_from_payload(payload, &stored.event.id, Some(stored.seq))
            else {
                return Ok(());
            };
            upsert_timeline_item(
                tx,
                session_id,
                seq_i64,
                EVENT_ITEM_INDEX,
                &block,
                raw_attachments,
            )?;
        },
    }
    Ok(())
}

fn upsert_timeline_item(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    event_seq: i64,
    item_index: i64,
    block: &ConversationBlockDto,
    raw_attachments: Option<&[MessageAttachment]>,
) -> Result<(), SqlOpError> {
    let id = block_id(block);
    let block_json = serde_json::to_string(block).map_err(SqlOpError::Encode)?;
    let encoded_bytes = block_json
        .len()
        .saturating_add(externalized_attachments_hydrated_bytes(raw_attachments));
    let bytes_i64 = i64::try_from(encoded_bytes).unwrap_or(i64::MAX);
    let raw_json = raw_attachments
        .map(serde_json::to_string)
        .transpose()
        .map_err(SqlOpError::Encode)?;

    // 若同 block_id 已在更早位置存在（例如多次 compaction 产生的 compact-current），
    // 删除旧位置并在当前位置写入，保持与 EventLogConversationTimeline 倒序去重完全一致。
    tx.execute(
        "DELETE FROM timeline_items WHERE session_id = ?1 AND block_id = ?2",
        params![session_id, id],
    )
    .map_err(SqlOpError::Sqlite)?;
    tx.execute(
        "INSERT INTO timeline_items (
             session_id, event_seq, item_index, block_id,
             encoded_bytes, block_json, raw_attachments_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session_id, event_seq, item_index, id, bytes_i64, block_json, raw_json,
        ],
    )
    .map_err(SqlOpError::Sqlite)?;
    Ok(())
}

fn collect_bounded_rows(
    mut rows: rusqlite::Rows<'_>,
    budget: PageBudget,
) -> Result<(Vec<TimelineEntry>, bool), SqlOpError> {
    let max_items = budget.max_items.max(1);
    let mut entries = Vec::with_capacity(max_items.min(128));
    let mut bytes = 0usize;
    let mut dropped_items = false;

    while let Some(row) = rows.next().map_err(SqlOpError::Sqlite)? {
        let encoded_bytes_raw: i64 = row.get(2).map_err(SqlOpError::Sqlite)?;
        let encoded_bytes = usize::try_from(encoded_bytes_raw).unwrap_or(usize::MAX);
        if entries.len() >= max_items
            || (!entries.is_empty() && bytes.saturating_add(encoded_bytes) > budget.max_bytes)
        {
            dropped_items = true;
            break;
        }
        let seq_raw: i64 = row.get(0).map_err(SqlOpError::Sqlite)?;
        let item_index_raw: i64 = row.get(1).map_err(SqlOpError::Sqlite)?;
        let block_json: String = row.get(3).map_err(SqlOpError::Sqlite)?;
        let raw_attachments_json: Option<String> = row.get(4).map_err(SqlOpError::Sqlite)?;

        let event_seq = u64::try_from(seq_raw).map_err(|_| {
            SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, seq_raw))
        })?;
        let position = if item_index_raw < 0 {
            TimelinePosition::Event(event_seq)
        } else {
            let item_index = usize::try_from(item_index_raw).map_err(|_| {
                SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(1, item_index_raw))
            })?;
            TimelinePosition::ForkItem {
                event_seq,
                item_index,
            }
        };
        let block: ConversationBlockDto =
            serde_json::from_str(&block_json).map_err(SqlOpError::Encode)?;
        let raw_attachments = raw_attachments_json
            .as_deref()
            .map(serde_json::from_str::<Vec<MessageAttachment>>)
            .transpose()
            .map_err(SqlOpError::Encode)?;

        bytes = bytes.saturating_add(encoded_bytes);
        entries.push(TimelineEntry {
            position,
            block,
            encoded_bytes,
            raw_attachments,
        });
    }

    entries.reverse();
    Ok((entries, dropped_items))
}

fn open_or_recreate(target: &DbTarget) -> rusqlite::Result<Connection> {
    match target {
        #[cfg(any(test, feature = "testing"))]
        DbTarget::InMemory => {
            let conn = Connection::open_in_memory()?;
            configure_writer_connection(&conn, false)?;
            conn.execute_batch(SCHEMA_SQL)?;
            conn.execute_batch(&format!("PRAGMA user_version = {TIMELINE_SCHEMA_VERSION};"))?;
            Ok(conn)
        },
        DbTarget::File(db_path) => match open_and_initialize_file(db_path) {
            Ok(conn) => Ok(conn),
            Err(error) if is_recoverable_sqlite_error(&error) => {
                tracing::warn!(
                    path = %db_path.display(),
                    %error,
                    "corrupted or incompatible conversation timeline sqlite detected on open; recreating"
                );
                remove_db_files(db_path);
                open_and_initialize_file(db_path)
            },
            Err(error) => Err(error),
        },
    }
}

fn open_and_initialize_file(db_path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = db_path.parent()
        && !parent.exists()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(db_path)?;
    configure_writer_connection(&conn, true)?;
    let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version == TIMELINE_SCHEMA_VERSION {
        // 确保重新打开既有库时仍处于 WAL 模式，供并发只读连接使用。
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        return Ok(conn);
    }
    let conn = if current_version != 0 {
        drop(conn);
        remove_db_files(db_path);
        let fresh = Connection::open(db_path)?;
        configure_writer_connection(&fresh, true)?;
        fresh
    } else {
        conn
    };
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(&format!("PRAGMA user_version = {TIMELINE_SCHEMA_VERSION};"))?;
    let _: Option<i64> = conn
        .query_row("SELECT 1 FROM timeline_sessions LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()?;
    let _: Option<i64> = conn
        .query_row("SELECT 1 FROM timeline_items LIMIT 1", [], |row| row.get(0))
        .optional()?;
    Ok(conn)
}

fn open_read_only_file(db_path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")?;
    Ok(conn)
}

fn configure_writer_connection(conn: &Connection, file_backed: bool) -> rusqlite::Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))?;
    if file_backed {
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;")?;
    } else {
        conn.execute_batch("PRAGMA temp_store = MEMORY;")?;
    }
    Ok(())
}

fn is_recoverable_sqlite_error(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(ffi_err, message) => {
            matches!(
                ffi_err.code,
                ErrorCode::DatabaseCorrupt
                    | ErrorCode::NotADatabase
                    | ErrorCode::SchemaChanged
                    | ErrorCode::CannotOpen
            ) || message.as_deref().is_some_and(|text| {
                let lower = text.to_ascii_lowercase();
                lower.contains("malformed")
                    || lower.contains("no such table")
                    || lower.contains("no such column")
            })
        },
        _ => false,
    }
}

pub(super) fn remove_db_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}
