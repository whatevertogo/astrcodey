//! SQLite WAL 持久化句柄、并发只读连接池、事件投影与损坏自愈。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use astrcode_core::{
    event::{DurableEventPayload, EVENT_FORMAT_VERSION, StoredEvent, ToolCallOutcome},
    message_attachment::MessageAttachment,
    tool::ToolResult,
    types::{SessionId, ToolCallId},
};
use astrcode_protocol::http::{ConversationBlockDto, ToolCallStatusDto};
pub(super) use astrcode_storage::sqlite_wal::remove_db_files;
use astrcode_storage::sqlite_wal::{
    WalInitOptions, incremental_vacuum, is_recoverable_sqlite_error, open_or_recreate_wal,
    open_read_only_wal,
};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde_json::value::RawValue;

use crate::http::{
    conversation_timeline::{
        ConfirmedSessionHead, PageBudget, TimelineBlockJson, TimelineEntry, TimelinePosition,
        block_id, durable_block_from_payload, externalized_attachments_hydrated_bytes,
        fork_user_attachments_by_id, persisted_transcript_blocks, tool_call_status,
    },
    projection::{args::project_tool_arguments, blocks::tool_call_block, tool_terminal_metadata},
};

// testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
#[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
pub(super) const FILE_NAME: &str = ".astrcode-conversation-timeline.sqlite3";
const TIMELINE_SCHEMA_VERSION: i32 = 3;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const EVENT_ITEM_INDEX: i64 = -1;
const MAX_IDLE_READERS: usize = 8;
const INCREMENTAL_VACUUM_PAGES: usize = 64;

macro_rules! timeline_items_sql {
    ($rest:literal) => {
        concat!(
            "SELECT event_seq, item_index, encoded_bytes, block_json, raw_attachments_json, \
             is_user FROM timeline_items ",
            $rest
        )
    };
}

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
    is_user              INTEGER NOT NULL,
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

    pub(super) fn is_ahead_of(&self, head: &ConfirmedSessionHead) -> bool {
        self.event_format_version == EVENT_FORMAT_VERSION
            && self.session_created_ns == head.session_created_ns
            && self.projected_seq > head.confirmed_seq
    }
}

enum SqlOpError {
    MissingToolDeclaration,
    NeedsFullResync,
    Encode(serde_json::Error),
    Sqlite(rusqlite::Error),
}

pub(super) enum QueryPageResult<T = TimelineEntry> {
    Ready {
        entries: Vec<T>,
        dropped_items: bool,
        align_to_turn_start: bool,
    },
    NeedsResync,
    AheadOfHead,
    InvalidCursor,
}

type RowCollector<T> = fn(rusqlite::Rows<'_>, PageBudget) -> Result<(Vec<T>, bool), SqlOpError>;

pub(super) enum DbOpError {
    MissingToolDeclaration,
    NeedsFullResync,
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

    fn run_with_retry<T>(
        &self,
        op_name: &'static str,
        access_kind: &'static str,
        mut run_once: impl FnMut(u8) -> Option<Result<T, SqlOpError>>,
    ) -> Result<T, DbOpError> {
        for attempt in 0..2 {
            self.ensure_initialized(op_name)?;
            let Some(outcome) = run_once(attempt) else {
                continue;
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(SqlOpError::MissingToolDeclaration) => {
                    return Err(DbOpError::MissingToolDeclaration);
                },
                Err(SqlOpError::NeedsFullResync) => {
                    return Err(DbOpError::NeedsFullResync);
                },
                Err(SqlOpError::Encode(error)) => return Err(DbOpError::Encode(error)),
                Err(SqlOpError::Sqlite(error))
                    if attempt == 0 && is_recoverable_timeline_error(&error) =>
                {
                    self.rebuild_after_corruption(op_name, &error);
                },
                Err(SqlOpError::Sqlite(error)) => {
                    tracing::warn!(
                        target_db = %self.label(),
                        op = op_name,
                        %error,
                        "conversation timeline sqlite {access_kind} failed; falling back to JSONL"
                    );
                    return Err(DbOpError::Unavailable);
                },
            }
        }
        Err(DbOpError::Unavailable)
    }

    fn with_writer<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> Result<T, SqlOpError>,
    ) -> Result<T, DbOpError> {
        self.run_with_retry(op_name, "write", |_| {
            let state = self.lifecycle.read();
            if !state.initialized {
                return None;
            }
            let mut slot = self.writer.lock();
            let conn = slot.as_mut()?;
            Some(op(conn))
        })
    }

    fn with_reader<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> Result<T, SqlOpError>,
    ) -> Result<T, DbOpError> {
        let Some(db_path) = self.file_path() else {
            return self.with_writer(op_name, op);
        };
        self.run_with_retry(op_name, "read", |_| {
            let state = self.lifecycle.read();
            if !state.initialized {
                return None;
            }
            let mut conn = match self.readers.lock().pop() {
                Some(conn) => conn,
                None => match open_read_only_wal(db_path, BUSY_TIMEOUT_MS) {
                    Ok(conn) => conn,
                    Err(error) => return Some(Err(SqlOpError::Sqlite(error))),
                },
            };
            let result = op(&mut conn);
            if !matches!(result, Err(SqlOpError::Sqlite(_))) {
                let mut pool = self.readers.lock();
                if pool.len() < MAX_IDLE_READERS {
                    pool.push(conn);
                }
            }
            Some(result)
        })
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
            let deleted =
                delete_session_tx(&tx, session_id.as_str()).map_err(SqlOpError::Sqlite)?;
            tx.commit().map_err(SqlOpError::Sqlite)?;
            if deleted > 0 {
                incremental_vacuum(conn, INCREMENTAL_VACUUM_PAGES, "conversation_timeline");
            }
            Ok(())
        });
    }

    pub(super) fn apply_event_chunk(
        &self,
        session_id: &SessionId,
        session_created_ns: &str,
        expected_projected_seq: Option<u64>,
        events: &[StoredEvent],
    ) -> Result<Option<u64>, DbOpError> {
        self.with_writer("project timeline chunk", |conn| {
            let tx = conn.transaction().map_err(SqlOpError::Sqlite)?;
            let mut current_projected_seq: Option<u64> = match expected_projected_seq {
                None => {
                    delete_session_tx(&tx, session_id.as_str()).map_err(SqlOpError::Sqlite)?;
                    None
                },
                Some(expected_seq) => {
                    // 增量分片要求前置投影状态仍在同一次会话实例上连续存在；若写前发生损坏重建
                    // 或并发清库导致会话行丢失/落后，立即中止并要求调用方从头全量重同步。
                    let Some(existing) = read_session_state(&tx, session_id.as_str())? else {
                        return Err(SqlOpError::NeedsFullResync);
                    };
                    if existing.event_format_version != EVENT_FORMAT_VERSION
                        || existing.session_created_ns != session_created_ns
                        || existing.projected_seq < expected_seq
                    {
                        return Err(SqlOpError::NeedsFullResync);
                    }
                    Some(existing.projected_seq)
                },
            };

            let mut last_applied_seq = current_projected_seq;
            let mut pending_tools: HashMap<ToolCallId, (i64, ConversationBlockDto)> =
                HashMap::new();
            for stored in events {
                if current_projected_seq.is_some_and(|projected| stored.seq <= projected) {
                    continue;
                }
                project_stored_event(&tx, session_id.as_str(), stored, &mut pending_tools)?;
                current_projected_seq = Some(stored.seq);
                last_applied_seq = Some(stored.seq);
            }
            flush_pending_tools(&tx, session_id.as_str(), &mut pending_tools)?;

            if let Some(projected_seq) = last_applied_seq {
                let seq_i64 = i64::try_from(projected_seq).map_err(|_| {
                    SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
                })?;
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO timeline_sessions (
                             session_id, projected_seq, session_created_ns, event_format_version
                         ) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(session_id) DO UPDATE SET
                             projected_seq = excluded.projected_seq,
                             session_created_ns = excluded.session_created_ns,
                             event_format_version = excluded.event_format_version",
                    )
                    .map_err(SqlOpError::Sqlite)?;
                stmt.execute(params![
                    session_id.as_str(),
                    seq_i64,
                    session_created_ns,
                    i64::from(EVENT_FORMAT_VERSION),
                ])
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
    ) -> Result<QueryPageResult<TimelineEntry>, DbOpError> {
        self.query_page_with(
            "query timeline page",
            session_id,
            head,
            before,
            budget,
            collect_bounded_rows,
        )
    }

    pub(super) fn query_raw_page_if_current(
        &self,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
        before: Option<TimelinePosition>,
        budget: PageBudget,
    ) -> Result<QueryPageResult<TimelineEntry<TimelineBlockJson>>, DbOpError> {
        self.query_page_with(
            "query raw timeline page",
            session_id,
            head,
            before,
            budget,
            collect_bounded_raw_rows,
        )
    }

    fn query_page_with<T>(
        &self,
        op_name: &'static str,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
        before: Option<TimelinePosition>,
        budget: PageBudget,
        collect: RowCollector<T>,
    ) -> Result<QueryPageResult<T>, DbOpError> {
        fn run_query<T>(
            conn: &Connection,
            sql: &str,
            params: impl rusqlite::Params,
            budget: PageBudget,
            collect: RowCollector<T>,
            align_to_turn_start: bool,
        ) -> Result<QueryPageResult<T>, SqlOpError> {
            let mut stmt = conn.prepare_cached(sql).map_err(SqlOpError::Sqlite)?;
            let rows = stmt.query(params).map_err(SqlOpError::Sqlite)?;
            let (entries, dropped_items) = collect(rows, budget)?;
            Ok(QueryPageResult::Ready {
                entries,
                dropped_items,
                align_to_turn_start,
            })
        }

        self.with_reader(op_name, |conn| {
            let state = read_session_state(conn, session_id.as_str())?;
            if let Some(existing) = state.as_ref() {
                if existing.is_ahead_of(head) {
                    return Ok(QueryPageResult::AheadOfHead);
                }
                if !existing.matches_head(head) {
                    return Ok(QueryPageResult::NeedsResync);
                }
            } else {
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
                    let mut fork_stmt = conn
                        .prepare_cached(
                            "SELECT item_count FROM timeline_forks
                             WHERE session_id = ?1 AND event_seq = ?2",
                        )
                        .map_err(SqlOpError::Sqlite)?;
                    let item_count: Option<i64> = fork_stmt
                        .query_row(params![session_id.as_str(), seq_i64], |row| row.get(0))
                        .optional()
                        .map_err(SqlOpError::Sqlite)?;
                    let Some(item_count) = item_count else {
                        return Ok(QueryPageResult::InvalidCursor);
                    };
                    if idx_i64 > item_count {
                        return Ok(QueryPageResult::InvalidCursor);
                    }
                    run_query(
                        conn,
                        timeline_items_sql!(
                            "WHERE session_id = ?1 AND event_seq = ?2
                               AND item_index >= 0 AND item_index < ?3
                             ORDER BY item_index DESC"
                        ),
                        params![session_id.as_str(), seq_i64, idx_i64],
                        budget,
                        collect,
                        false,
                    )
                },
                Some(TimelinePosition::Event(before_seq)) => {
                    let Ok(seq_i64) = i64::try_from(before_seq) else {
                        return Ok(QueryPageResult::InvalidCursor);
                    };
                    run_query(
                        conn,
                        timeline_items_sql!(
                            "WHERE session_id = ?1 AND event_seq < ?2
                             ORDER BY event_seq DESC, item_index DESC"
                        ),
                        params![session_id.as_str(), seq_i64],
                        budget,
                        collect,
                        true,
                    )
                },
                None => run_query(
                    conn,
                    timeline_items_sql!(
                        "WHERE session_id = ?1
                         ORDER BY event_seq DESC, item_index DESC"
                    ),
                    params![session_id.as_str()],
                    budget,
                    collect,
                    true,
                ),
            }
        })
    }
}

fn read_session_state(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ProjectedSessionState>, SqlOpError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT projected_seq, session_created_ns, event_format_version
             FROM timeline_sessions
             WHERE session_id = ?1",
        )
        .map_err(SqlOpError::Sqlite)?;
    let row: Option<(i64, String, i64)> = stmt
        .query_row(params![session_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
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

fn delete_session_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> rusqlite::Result<usize> {
    let items = tx
        .prepare_cached("DELETE FROM timeline_items WHERE session_id = ?1")?
        .execute(params![session_id])?;
    let forks = tx
        .prepare_cached("DELETE FROM timeline_forks WHERE session_id = ?1")?
        .execute(params![session_id])?;
    let sessions = tx
        .prepare_cached("DELETE FROM timeline_sessions WHERE session_id = ?1")?
        .execute(params![session_id])?;
    Ok(items.saturating_add(forks).saturating_add(sessions))
}

fn project_stored_event(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    stored: &StoredEvent,
    pending_tools: &mut HashMap<ToolCallId, (i64, ConversationBlockDto)>,
) -> Result<(), SqlOpError> {
    let seq_i64 = i64::try_from(stored.seq)
        .map_err(|_| SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)))?;

    match &stored.event.payload {
        DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        } => {
            let block = tool_call_block(
                call_id.to_string(),
                tool_name,
                Some(project_tool_arguments(arguments)),
                ToolCallStatusDto::Pending,
            );
            // 暂存本批次内的未结算工具调用，若同批出现 ToolCallSettled 可免去
            // SELECT/反序列化/UPDATE 往返。
            pending_tools.insert(call_id.clone(), (seq_i64, block));
        },
        DurableEventPayload::ToolCallSettled {
            call_id,
            outcome,
            result,
        } => {
            if let Some((req_seq, mut block)) = pending_tools.remove(call_id) {
                apply_tool_call_settlement(&mut block, *outcome, result)?;
                upsert_timeline_item(tx, session_id, req_seq, EVENT_ITEM_INDEX, &block, None)?;
                return Ok(());
            }

            let mut select_stmt = tx
                .prepare_cached(
                    "SELECT block_json
                     FROM timeline_items
                     WHERE session_id = ?1 AND block_id = ?2",
                )
                .map_err(SqlOpError::Sqlite)?;
            let block_json: Option<String> = select_stmt
                .query_row(params![session_id, call_id.as_str()], |row| row.get(0))
                .optional()
                .map_err(SqlOpError::Sqlite)?;
            let Some(block_json) = block_json else {
                return Err(SqlOpError::MissingToolDeclaration);
            };
            let mut block: ConversationBlockDto =
                serde_json::from_str(&block_json).map_err(SqlOpError::Encode)?;
            apply_tool_call_settlement(&mut block, *outcome, result)?;
            let updated_json = serde_json::to_string(&block).map_err(SqlOpError::Encode)?;
            let bytes_i64 = i64::try_from(updated_json.len()).unwrap_or(i64::MAX);
            let mut update_stmt = tx
                .prepare_cached(
                    "UPDATE timeline_items
                     SET encoded_bytes = ?3, block_json = ?4
                     WHERE session_id = ?1 AND block_id = ?2",
                )
                .map_err(SqlOpError::Sqlite)?;
            update_stmt
                .execute(params![
                    session_id,
                    call_id.as_str(),
                    bytes_i64,
                    updated_json
                ])
                .map_err(SqlOpError::Sqlite)?;
        },
        DurableEventPayload::SessionForked { messages, .. } => {
            flush_pending_tools(tx, session_id, pending_tools)?;
            let fork_blocks = persisted_transcript_blocks(messages, stored.seq);
            let fork_attachments = fork_user_attachments_by_id(messages);
            let item_count = i64::try_from(fork_blocks.len()).unwrap_or(i64::MAX);
            let mut fork_stmt = tx
                .prepare_cached(
                    "INSERT INTO timeline_forks (session_id, event_seq, item_count)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(session_id, event_seq) DO UPDATE SET
                         item_count = excluded.item_count",
                )
                .map_err(SqlOpError::Sqlite)?;
            fork_stmt
                .execute(params![session_id, seq_i64, item_count])
                .map_err(SqlOpError::Sqlite)?;

            for (item_index, block) in fork_blocks.into_iter().enumerate() {
                let idx_i64 = i64::try_from(item_index).unwrap_or(i64::MAX);
                let raw = fork_attachments.get(block_id(&block)).map(Vec::as_slice);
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

fn apply_tool_call_settlement(
    block: &mut ConversationBlockDto,
    outcome: ToolCallOutcome,
    result: &ToolResult,
) -> Result<(), SqlOpError> {
    let ConversationBlockDto::ToolCall {
        status,
        text,
        metadata,
        ..
    } = block
    else {
        return Err(SqlOpError::MissingToolDeclaration);
    };
    *status = tool_call_status(outcome);
    *text = result.content.clone();
    *metadata = tool_terminal_metadata(&result.metadata, result.duration_ms);
    Ok(())
}

fn flush_pending_tools(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    pending_tools: &mut HashMap<ToolCallId, (i64, ConversationBlockDto)>,
) -> Result<(), SqlOpError> {
    if pending_tools.is_empty() {
        return Ok(());
    }
    let mut entries: Vec<(i64, ConversationBlockDto)> =
        pending_tools.drain().map(|(_, entry)| entry).collect();
    entries.sort_unstable_by_key(|(seq, _)| *seq);
    for (req_seq, block) in entries {
        upsert_timeline_item(tx, session_id, req_seq, EVENT_ITEM_INDEX, &block, None)?;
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
    let is_user = i64::from(matches!(block, ConversationBlockDto::User { .. }));
    let block_json = serde_json::to_string(block).map_err(SqlOpError::Encode)?;
    let encoded_bytes = block_json
        .len()
        .saturating_add(externalized_attachments_hydrated_bytes(raw_attachments));
    let bytes_i64 = i64::try_from(encoded_bytes).unwrap_or(i64::MAX);
    let raw_json = raw_attachments
        .map(serde_json::to_string)
        .transpose()
        .map_err(SqlOpError::Encode)?;

    // `INSERT OR REPLACE` atomically removes any conflicting `(session_id, block_id)` row at an
    // earlier sequence (e.g. repeated `compact-current`) and writes the newest position in 1 op.
    let mut insert_stmt = tx
        .prepare_cached(
            "INSERT OR REPLACE INTO timeline_items (
                 session_id, event_seq, item_index, block_id, is_user,
                 encoded_bytes, block_json, raw_attachments_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(SqlOpError::Sqlite)?;
    insert_stmt
        .execute(params![
            session_id, event_seq, item_index, id, is_user, bytes_i64, block_json, raw_json,
        ])
        .map_err(SqlOpError::Sqlite)?;
    Ok(())
}

fn decode_row_position(row: &rusqlite::Row<'_>) -> Result<TimelinePosition, SqlOpError> {
    let seq_raw: i64 = row.get(0).map_err(SqlOpError::Sqlite)?;
    let item_index_raw: i64 = row.get(1).map_err(SqlOpError::Sqlite)?;
    let event_seq = u64::try_from(seq_raw)
        .map_err(|_| SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, seq_raw)))?;
    if item_index_raw < 0 {
        Ok(TimelinePosition::Event(event_seq))
    } else {
        let item_index = usize::try_from(item_index_raw).map_err(|_| {
            SqlOpError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(1, item_index_raw))
        })?;
        Ok(TimelinePosition::ForkItem {
            event_seq,
            item_index,
        })
    }
}

fn from_sql_conversion_failure(
    col: usize,
    data_type: rusqlite::types::Type,
    error: rusqlite::types::FromSqlError,
) -> SqlOpError {
    SqlOpError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
        col,
        data_type,
        Box::new(error),
    ))
}

fn row_str<'a>(row: &'a rusqlite::Row<'_>, col: usize) -> Result<&'a str, SqlOpError> {
    let value = row.get_ref(col).map_err(SqlOpError::Sqlite)?;
    let data_type = value.data_type();
    value
        .as_str()
        .map_err(|error| from_sql_conversion_failure(col, data_type, error))
}

fn row_opt_str<'a>(row: &'a rusqlite::Row<'_>, col: usize) -> Result<Option<&'a str>, SqlOpError> {
    let value = row.get_ref(col).map_err(SqlOpError::Sqlite)?;
    let data_type = value.data_type();
    value
        .as_str_or_null()
        .map_err(|error| from_sql_conversion_failure(col, data_type, error))
}

fn collect_bounded_rows_with<T>(
    mut rows: rusqlite::Rows<'_>,
    budget: PageBudget,
    mut decode: impl FnMut(&rusqlite::Row<'_>, TimelinePosition, usize) -> Result<T, SqlOpError>,
) -> Result<(Vec<T>, bool), SqlOpError> {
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
        let position = decode_row_position(row)?;
        entries.push(decode(row, position, encoded_bytes)?);
        bytes = bytes.saturating_add(encoded_bytes);
    }

    entries.reverse();
    Ok((entries, dropped_items))
}

fn collect_bounded_rows(
    rows: rusqlite::Rows<'_>,
    budget: PageBudget,
) -> Result<(Vec<TimelineEntry>, bool), SqlOpError> {
    collect_bounded_rows_with(rows, budget, |row, position, encoded_bytes| {
        let block: ConversationBlockDto =
            serde_json::from_str(row_str(row, 3)?).map_err(SqlOpError::Encode)?;
        let raw_attachments = row_opt_str(row, 4)?
            .map(serde_json::from_str::<Vec<MessageAttachment>>)
            .transpose()
            .map_err(SqlOpError::Encode)?;
        let is_user = row.get::<_, i64>(5).map_err(SqlOpError::Sqlite)? != 0;
        Ok(TimelineEntry {
            position,
            block,
            is_user,
            encoded_bytes,
            raw_attachments,
        })
    })
}

fn collect_bounded_raw_rows(
    rows: rusqlite::Rows<'_>,
    budget: PageBudget,
) -> Result<(Vec<TimelineEntry<TimelineBlockJson>>, bool), SqlOpError> {
    collect_bounded_rows_with(rows, budget, |row, position, encoded_bytes| {
        let is_user = row.get::<_, i64>(5).map_err(SqlOpError::Sqlite)? != 0;
        let (block, raw_attachments) = match row_opt_str(row, 4)? {
            None => {
                let block_json: String = row.get(3).map_err(SqlOpError::Sqlite)?;
                let raw = RawValue::from_string(block_json).map_err(SqlOpError::Encode)?;
                (TimelineBlockJson::Raw(raw), None)
            },
            Some(attachments_str) => {
                let block: ConversationBlockDto =
                    serde_json::from_str(row_str(row, 3)?).map_err(SqlOpError::Encode)?;
                let raw_attachments: Vec<MessageAttachment> =
                    serde_json::from_str(attachments_str).map_err(SqlOpError::Encode)?;
                (TimelineBlockJson::Parsed(block), Some(raw_attachments))
            },
        };
        Ok(TimelineEntry {
            position,
            block,
            is_user,
            encoded_bytes,
            raw_attachments,
        })
    })
}

fn open_or_recreate(target: &DbTarget) -> rusqlite::Result<Connection> {
    match target {
        #[cfg(any(test, feature = "testing"))]
        DbTarget::InMemory => {
            let conn = Connection::open_in_memory()?;
            conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))?;
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA temp_store = MEMORY;")?;
            conn.execute_batch(SCHEMA_SQL)?;
            conn.execute_batch(&format!("PRAGMA user_version = {TIMELINE_SCHEMA_VERSION};"))?;
            Ok(conn)
        },
        DbTarget::File(db_path) => open_or_recreate_wal(
            db_path,
            WalInitOptions {
                schema_version: TIMELINE_SCHEMA_VERSION,
                schema_sql: SCHEMA_SQL,
                busy_timeout_ms: BUSY_TIMEOUT_MS,
                configure_pragmas: "PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; \
                                    PRAGMA cache_size = -16000;",
                ensure_wal_on_existing: true,
                label: "conversation_timeline",
            },
            |conn| {
                let _: Option<i64> = conn
                    .query_row("SELECT 1 FROM timeline_sessions LIMIT 1", [], |row| {
                        row.get(0)
                    })
                    .optional()?;
                let _: Option<i64> = conn
                    .query_row("SELECT is_user FROM timeline_items LIMIT 1", [], |row| {
                        row.get(0)
                    })
                    .optional()?;
                Ok(())
            },
        )
        .map(|(conn, _)| conn),
    }
}

fn is_recoverable_timeline_error(error: &rusqlite::Error) -> bool {
    is_recoverable_sqlite_error(error)
        || matches!(
            error,
            rusqlite::Error::SqliteFailure(ffi_err, _) if ffi_err.code == ErrorCode::CannotOpen
        )
}
