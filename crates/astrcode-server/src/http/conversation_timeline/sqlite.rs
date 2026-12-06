//! 可删除、可重建的 SQLite WAL 物化 Conversation Timeline 读模型。
//!
//! - **唯一真相源**：durable JSONL（经 [`SessionStore`] 的 `confirmed_watermark` 门控访问）。
//! - **投影模型**：单一 projector 按 `(session_id, event_seq, item_index)` 幂等推进每个会话的
//!   `projected_seq` 水印；`ToolCallSettled` 原地更新工具卡片与字节估算，`SessionForked`
//!   只展开一次，重复 `block_id`（如多次 compaction）保留最新位置。
//! - **故障降级**：schema 升级、数据库文件损坏或被外部删除时自动重建；若 SQLite 不可用则无感 回退到
//!   [`EventLogConversationTimeline`]，不阻断对话渲染。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use astrcode_core::{
    event::{DurableEventPayload, EVENT_FORMAT_VERSION, StoredEvent},
    message_attachment::MessageAttachment,
    types::SessionId,
};
use astrcode_protocol::http::ConversationBlockDto;
use astrcode_storage::{SessionStore, StorageError};
use parking_lot::Mutex;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};

use super::{
    ConversationTimelineError, ConversationTimelinePage, ConversationTimelineReader, EVENT_CHUNK,
    EventLogConversationTimeline, PageBudget, TimelineCursor, TimelineEntry, TimelinePosition,
    block_id, durable_block_from_payload, externalized_attachments_hydrated_bytes,
    fork_user_attachments_by_id, hydrate_timeline_entries, persisted_transcript_blocks,
    tool_call_status, tool_terminal_metadata,
};

// testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
#[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
const FILE_NAME: &str = ".astrcode-conversation-timeline.sqlite3";
const TIMELINE_SCHEMA_VERSION: i32 = 2;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const EVENT_ITEM_INDEX: i64 = -1;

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

struct SqliteTimelineDb {
    target: DbTarget,
    conn: Mutex<Option<Connection>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfirmedSessionHead {
    confirmed_seq: u64,
    session_created_ns: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectedSessionState {
    projected_seq: u64,
    session_created_ns: String,
    event_format_version: u32,
}

impl ProjectedSessionState {
    fn matches_head(&self, head: &ConfirmedSessionHead) -> bool {
        self.event_format_version == EVENT_FORMAT_VERSION
            && self.session_created_ns == head.session_created_ns
            && self.projected_seq == head.confirmed_seq
    }

    fn can_increment_to(&self, head: &ConfirmedSessionHead) -> bool {
        self.event_format_version == EVENT_FORMAT_VERSION
            && self.session_created_ns == head.session_created_ns
            && self.projected_seq < head.confirmed_seq
    }
}

enum ApplyChunkError {
    MissingToolDeclaration,
    Encode(serde_json::Error),
    Sqlite(rusqlite::Error),
}

enum QueryPageResult {
    Ready {
        entries: Vec<TimelineEntry>,
        dropped_items: bool,
        align_to_turn_start: bool,
    },
    NeedsResync,
    InvalidCursor,
}

enum DbOpError {
    MissingToolDeclaration,
    Encode(serde_json::Error),
    Unavailable,
}

impl SqliteTimelineDb {
    // testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
    #[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
    fn open_file(db_path: PathBuf) -> Self {
        Self {
            target: DbTarget::File(db_path),
            conn: Mutex::new(None),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    fn in_memory() -> Self {
        Self {
            target: DbTarget::InMemory,
            conn: Mutex::new(None),
        }
    }

    fn label(&self) -> String {
        match &self.target {
            DbTarget::File(path) => path.display().to_string(),
            #[cfg(any(test, feature = "testing"))]
            DbTarget::InMemory => ":memory:".into(),
        }
    }

    #[cfg(test)]
    fn close_connection(&self) {
        *self.conn.lock() = None;
    }

    fn file_path(&self) -> Option<&Path> {
        match &self.target {
            DbTarget::File(path) => Some(path.as_path()),
            #[cfg(any(test, feature = "testing"))]
            DbTarget::InMemory => None,
        }
    }

    fn reset_database(&self) {
        let mut slot = self.conn.lock();
        *slot = None;
        if let Some(path) = self.file_path() {
            remove_db_files(path);
        }
    }

    fn with_conn<T>(
        &self,
        op_name: &'static str,
        mut op: impl FnMut(&mut Connection) -> Result<T, ApplyChunkError>,
    ) -> Result<T, DbOpError> {
        let mut slot = self.conn.lock();
        for attempt in 0..2 {
            if slot.is_none() {
                match open_or_recreate(&self.target) {
                    Ok(conn) => *slot = Some(conn),
                    Err(error) => {
                        tracing::warn!(
                            target_db = %self.label(),
                            op = op_name,
                            %error,
                            "conversation timeline sqlite unavailable; falling back to JSONL"
                        );
                        return Err(DbOpError::Unavailable);
                    },
                }
            }
            let Some(conn) = slot.as_mut() else {
                return Err(DbOpError::Unavailable);
            };
            match op(conn) {
                Ok(value) => return Ok(value),
                Err(ApplyChunkError::MissingToolDeclaration) => {
                    return Err(DbOpError::MissingToolDeclaration);
                },
                Err(ApplyChunkError::Encode(error)) => return Err(DbOpError::Encode(error)),
                Err(ApplyChunkError::Sqlite(error))
                    if attempt == 0 && is_recoverable_corruption(&error) =>
                {
                    tracing::warn!(
                        target_db = %self.label(),
                        op = op_name,
                        %error,
                        "rebuilding corrupted conversation timeline sqlite database"
                    );
                    *slot = None;
                    if let Some(path) = self.file_path() {
                        remove_db_files(path);
                    }
                },
                Err(ApplyChunkError::Sqlite(error)) => {
                    tracing::warn!(
                        target_db = %self.label(),
                        op = op_name,
                        %error,
                        "conversation timeline sqlite operation failed; falling back to JSONL"
                    );
                    return Err(DbOpError::Unavailable);
                },
            }
        }
        Err(DbOpError::Unavailable)
    }

    fn session_state(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<ProjectedSessionState>, DbOpError> {
        self.with_conn("read timeline session state", |conn| {
            read_session_state(conn, session_id.as_str())
        })
    }

    fn delete_session(&self, session_id: &SessionId) {
        let _ = self.with_conn("delete timeline session", |conn| {
            let tx = conn.transaction().map_err(ApplyChunkError::Sqlite)?;
            delete_session_tx(&tx, session_id.as_str()).map_err(ApplyChunkError::Sqlite)?;
            tx.commit().map_err(ApplyChunkError::Sqlite)?;
            Ok(())
        });
    }

    fn apply_event_chunk(
        &self,
        session_id: &SessionId,
        session_created_ns: &str,
        reset_session: bool,
        events: &[StoredEvent],
    ) -> Result<Option<u64>, DbOpError> {
        self.with_conn("project timeline chunk", |conn| {
            let tx = conn.transaction().map_err(ApplyChunkError::Sqlite)?;
            let mut current_projected_seq: Option<u64> = if reset_session {
                delete_session_tx(&tx, session_id.as_str()).map_err(ApplyChunkError::Sqlite)?;
                None
            } else {
                tx.query_row(
                    "SELECT projected_seq FROM timeline_sessions WHERE session_id = ?1",
                    params![session_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(ApplyChunkError::Sqlite)?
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
                    ApplyChunkError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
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
                .map_err(ApplyChunkError::Sqlite)?;
            }

            tx.commit().map_err(ApplyChunkError::Sqlite)?;
            Ok(last_applied_seq)
        })
    }

    fn query_page_if_current(
        &self,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
        before: Option<TimelinePosition>,
        budget: PageBudget,
    ) -> Result<QueryPageResult, DbOpError> {
        self.with_conn("query timeline page", |conn| {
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
                        .map_err(ApplyChunkError::Sqlite)?;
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
                        .map_err(ApplyChunkError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str(), seq_i64, idx_i64])
                        .map_err(ApplyChunkError::Sqlite)?;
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
                        .map_err(ApplyChunkError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str(), seq_i64])
                        .map_err(ApplyChunkError::Sqlite)?;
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
                        .map_err(ApplyChunkError::Sqlite)?;
                    let rows = stmt
                        .query(params![session_id.as_str()])
                        .map_err(ApplyChunkError::Sqlite)?;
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

/// 基于 SQLite WAL 的物化 [`ConversationTimelineReader`] 实现。
pub(in crate::http) struct SqliteConversationTimeline {
    events: Arc<dyn SessionStore>,
    fallback: EventLogConversationTimeline,
    db: Arc<SqliteTimelineDb>,
    /// 按 session 串行化增量追平与重建；使用 `Weak` 引用使空闲 lane 自动回收，避免长期运行膨胀。
    sync_lanes: Mutex<HashMap<SessionId, Weak<tokio::sync::Mutex<()>>>>,
}

impl SqliteConversationTimeline {
    /// 使用持久化 WAL 文件（`<projects_base>/.astrcode-conversation-timeline.sqlite3`）构造读模型。
    // testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
    #[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
    pub(in crate::http) fn open_in_projects_dir(
        projects_base: &Path,
        events: Arc<dyn SessionStore>,
    ) -> Self {
        Self::open_file(projects_base.join(FILE_NAME), events)
    }

    // testing 特性下 HTTP 路由使用内存 SQLite；文件模式由生产构建与单元测试使用。
    #[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
    pub(in crate::http) fn open_file(db_path: PathBuf, events: Arc<dyn SessionStore>) -> Self {
        let fallback = EventLogConversationTimeline::new(Arc::clone(&events));
        Self {
            events,
            fallback,
            db: Arc::new(SqliteTimelineDb::open_file(db_path)),
            sync_lanes: Mutex::new(HashMap::new()),
        }
    }

    /// 内存 SQLite 模式：供集成测试复用完整物化路径而不污染真实用户目录。
    #[cfg(any(test, feature = "testing"))]
    pub(in crate::http) fn in_memory(events: Arc<dyn SessionStore>) -> Self {
        let fallback = EventLogConversationTimeline::new(Arc::clone(&events));
        Self {
            events,
            fallback,
            db: Arc::new(SqliteTimelineDb::in_memory()),
            sync_lanes: Mutex::new(HashMap::new()),
        }
    }

    /// 全量清空/重建派生 SQLite 读模型（JSONL 真相源不受影响）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::http) async fn rebuild_all(&self) {
        let db = Arc::clone(&self.db);
        let _ = tokio::task::spawn_blocking(move || {
            db.reset_database();
        })
        .await;
    }

    fn sync_lane(&self, session_id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut lanes = self.sync_lanes.lock();
        if let Some(existing) = lanes.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        lanes.retain(|_, weak| weak.strong_count() > 0);
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        lanes.insert(session_id.clone(), Arc::downgrade(&lane));
        lane
    }

    async fn load_confirmed_head(
        &self,
        session_id: &SessionId,
    ) -> Result<ConfirmedSessionHead, StorageError> {
        // 严格只消费 <= confirmed_watermark：存在未决 durability 错误时立即拒绝投影。
        self.events
            .ensure_no_uncertain_durability(session_id)
            .await?;
        let model = match self.events.session_read_model(session_id).await {
            Ok(model) => model,
            Err(StorageError::NotFound(missing)) => {
                self.invalidate_session(session_id).await;
                return Err(StorageError::NotFound(missing));
            },
            Err(error) => return Err(error),
        };
        Ok(ConfirmedSessionHead {
            confirmed_seq: model.stats.last_seq,
            session_created_ns: model.stats.created_at.as_nanosecond().to_string(),
        })
    }

    async fn try_query_current_page(
        &self,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
        before_pos: Option<TimelinePosition>,
        budget: PageBudget,
    ) -> Result<PageHit, ConversationTimelineError> {
        let db = Arc::clone(&self.db);
        let sid = session_id.clone();
        let head = head.clone();
        let query_result = tokio::task::spawn_blocking(move || {
            db.query_page_if_current(&sid, &head, before_pos, budget)
        })
        .await;

        match query_result {
            Ok(Ok(QueryPageResult::Ready {
                entries,
                dropped_items,
                align_to_turn_start,
            })) => Ok(PageHit::Ready(
                finalize_timeline_page(
                    session_id,
                    self.events.as_ref(),
                    entries,
                    dropped_items,
                    align_to_turn_start,
                )
                .await,
            )),
            Ok(Ok(QueryPageResult::NeedsResync)) => Ok(PageHit::NeedsSync),
            Ok(Ok(QueryPageResult::InvalidCursor)) => Err(ConversationTimelineError::InvalidCursor),
            Ok(Err(error)) => match error.into_timeline_error() {
                Some(timeline_error) => Err(timeline_error),
                None => Ok(PageHit::Unavailable),
            },
            Err(_) => Ok(PageHit::Unavailable),
        }
    }

    /// 将指定会话的 SQLite 物化视图追平至存储层已确认水印（`<= confirmed_watermark`）。
    ///
    /// 返回 `Ok(true)` 表示已追平，`Ok(false)` 表示 SQLite 不可用需回退至 JSONL。
    async fn sync_session(
        &self,
        session_id: &SessionId,
        head: &ConfirmedSessionHead,
    ) -> Result<bool, ConversationTimelineError> {
        let lane = self.sync_lane(session_id);
        let _permit = lane.lock().await;

        let db = Arc::clone(&self.db);
        let sid_for_state = session_id.clone();
        let existing =
            match tokio::task::spawn_blocking(move || db.session_state(&sid_for_state)).await {
                Ok(Ok(state)) => state,
                Ok(Err(error)) => {
                    return match error.into_timeline_error() {
                        Some(timeline_error) => Err(timeline_error),
                        None => Ok(false),
                    };
                },
                Err(_) => return Ok(false),
            };

        let mut next_cursor: Option<u64> = match existing {
            Some(state) if state.matches_head(head) => return Ok(true),
            Some(state) if state.can_increment_to(head) => Some(state.projected_seq),
            _ => None,
        };

        let mut reset_on_first_chunk = next_cursor.is_none();
        loop {
            let mut chunk = match next_cursor {
                None => {
                    self.events
                        .replay_from_start_limited(session_id, EVENT_CHUNK)
                        .await?
                },
                Some(after_seq) => {
                    self.events
                        .replay_from_limited(session_id, &after_seq.to_string(), EVENT_CHUNK)
                        .await?
                },
            };
            chunk.retain(|event| event.seq <= head.confirmed_seq);
            if chunk.is_empty() {
                break;
            }
            let chunk_last_seq = chunk.last().map(|event| event.seq);
            let reset_this_chunk = std::mem::take(&mut reset_on_first_chunk);
            let db = Arc::clone(&self.db);
            let sid = session_id.clone();
            let created_ns = head.session_created_ns.clone();
            let applied = match tokio::task::spawn_blocking(move || {
                db.apply_event_chunk(&sid, &created_ns, reset_this_chunk, &chunk)
            })
            .await
            {
                Ok(Ok(seq)) => seq,
                Ok(Err(error)) => {
                    return match error.into_timeline_error() {
                        Some(timeline_error) => Err(timeline_error),
                        None => Ok(false),
                    };
                },
                Err(_) => return Ok(false),
            };

            let Some(last_seq) = applied.or(chunk_last_seq) else {
                break;
            };
            next_cursor = Some(last_seq);
            if last_seq >= head.confirmed_seq {
                break;
            }
        }

        Ok(true)
    }
}

impl DbOpError {
    /// 将可传播的领域/序列化错误映射为 `ConversationTimelineError`；
    /// `Unavailable` 返回 `None`，交由调用方触发 JSONL 无感回退。
    fn into_timeline_error(self) -> Option<ConversationTimelineError> {
        match self {
            Self::MissingToolDeclaration => Some(ConversationTimelineError::MissingToolDeclaration),
            Self::Encode(error) => Some(ConversationTimelineError::Encode(error)),
            Self::Unavailable => None,
        }
    }
}

enum PageHit {
    Ready(ConversationTimelinePage),
    NeedsSync,
    Unavailable,
}

#[async_trait::async_trait]
impl ConversationTimelineReader for SqliteConversationTimeline {
    async fn page_before(
        &self,
        session_id: &SessionId,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelinePage, ConversationTimelineError> {
        let before_pos = before.map(|cursor| cursor.position);
        let head = self.load_confirmed_head(session_id).await?;

        // 稳态快速路径：单次 spawn_blocking 内同时校验水印并读页，无需获取 sync_lane。
        match self
            .try_query_current_page(session_id, &head, before_pos, budget)
            .await?
        {
            PageHit::Ready(page) => return Ok(page),
            PageHit::Unavailable => {
                return self.fallback.page_before(session_id, before, budget).await;
            },
            PageHit::NeedsSync => {},
        }

        // 冷会话或有新确认事件：按 session 串行追平后再读页。
        if !self.sync_session(session_id, &head).await? {
            return self.fallback.page_before(session_id, before, budget).await;
        }

        match self
            .try_query_current_page(session_id, &head, before_pos, budget)
            .await?
        {
            PageHit::Ready(page) => Ok(page),
            PageHit::NeedsSync | PageHit::Unavailable => {
                self.fallback.page_before(session_id, before, budget).await
            },
        }
    }

    async fn invalidate_session(&self, session_id: &SessionId) {
        self.sync_lanes.lock().remove(session_id);
        let db = Arc::clone(&self.db);
        let sid = session_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            db.delete_session(&sid);
        })
        .await;
    }
}

async fn finalize_timeline_page(
    session_id: &SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    mut entries: Vec<TimelineEntry>,
    dropped_items: bool,
    align_to_turn_start: bool,
) -> ConversationTimelinePage {
    let turn_start = if align_to_turn_start {
        entries
            .iter()
            .position(|entry| matches!(entry.block, ConversationBlockDto::User { .. }))
            .filter(|index| *index > 0)
    } else {
        None
    };
    if let Some(turn_start) = turn_start {
        entries.drain(..turn_start);
    }
    let has_older = dropped_items || turn_start.is_some();
    let older_cursor = has_older
        .then(|| {
            entries
                .first()
                .map(|entry| TimelineCursor::from_position(entry.position))
        })
        .flatten();
    hydrate_timeline_entries(session_id, store, &mut entries).await;
    ConversationTimelinePage {
        items: entries.into_iter().map(|entry| entry.block).collect(),
        older_cursor,
        has_older,
    }
}

fn read_session_state(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ProjectedSessionState>, ApplyChunkError> {
    let row: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT projected_seq, session_created_ns, event_format_version
             FROM timeline_sessions
             WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(ApplyChunkError::Sqlite)?;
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
) -> Result<(), ApplyChunkError> {
    let seq_i64 = i64::try_from(stored.seq).map_err(|_| {
        ApplyChunkError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
    })?;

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
                .map_err(ApplyChunkError::Sqlite)?;
            let Some(block_json) = block_json else {
                return Err(ApplyChunkError::MissingToolDeclaration);
            };
            let mut block: ConversationBlockDto =
                serde_json::from_str(&block_json).map_err(ApplyChunkError::Encode)?;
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
                return Err(ApplyChunkError::MissingToolDeclaration);
            }
            let updated_json = serde_json::to_string(&block).map_err(ApplyChunkError::Encode)?;
            let bytes_i64 = i64::try_from(updated_json.len()).unwrap_or(i64::MAX);
            tx.execute(
                "UPDATE timeline_items
                 SET encoded_bytes = ?3, block_json = ?4
                 WHERE session_id = ?1 AND block_id = ?2",
                params![session_id, call_id.as_str(), bytes_i64, updated_json],
            )
            .map_err(ApplyChunkError::Sqlite)?;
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
            .map_err(ApplyChunkError::Sqlite)?;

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
) -> Result<(), ApplyChunkError> {
    let id = block_id(block);
    let block_json = serde_json::to_string(block).map_err(ApplyChunkError::Encode)?;
    let encoded_bytes = block_json
        .len()
        .saturating_add(externalized_attachments_hydrated_bytes(raw_attachments));
    let bytes_i64 = i64::try_from(encoded_bytes).unwrap_or(i64::MAX);
    let raw_json = raw_attachments
        .map(serde_json::to_string)
        .transpose()
        .map_err(ApplyChunkError::Encode)?;

    // 若同 block_id 已在更早位置存在（例如多次 compaction 产生的 compact-current），
    // 删除旧位置并在当前位置写入，保持与 EventLogConversationTimeline 倒序去重完全一致。
    tx.execute(
        "DELETE FROM timeline_items WHERE session_id = ?1 AND block_id = ?2",
        params![session_id, id],
    )
    .map_err(ApplyChunkError::Sqlite)?;
    tx.execute(
        "INSERT INTO timeline_items (
             session_id, event_seq, item_index, block_id,
             encoded_bytes, block_json, raw_attachments_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session_id, event_seq, item_index, id, bytes_i64, block_json, raw_json,
        ],
    )
    .map_err(ApplyChunkError::Sqlite)?;
    Ok(())
}

fn collect_bounded_rows(
    mut rows: rusqlite::Rows<'_>,
    budget: PageBudget,
) -> Result<(Vec<TimelineEntry>, bool), ApplyChunkError> {
    let max_items = budget.max_items.max(1);
    let mut entries = Vec::with_capacity(max_items.min(128));
    let mut bytes = 0usize;
    let mut dropped_items = false;

    while let Some(row) = rows.next().map_err(ApplyChunkError::Sqlite)? {
        let encoded_bytes_raw: i64 = row.get(2).map_err(ApplyChunkError::Sqlite)?;
        let encoded_bytes = usize::try_from(encoded_bytes_raw).unwrap_or(usize::MAX);
        if entries.len() >= max_items
            || (!entries.is_empty() && bytes.saturating_add(encoded_bytes) > budget.max_bytes)
        {
            dropped_items = true;
            break;
        }
        let seq_raw: i64 = row.get(0).map_err(ApplyChunkError::Sqlite)?;
        let item_index_raw: i64 = row.get(1).map_err(ApplyChunkError::Sqlite)?;
        let block_json: String = row.get(3).map_err(ApplyChunkError::Sqlite)?;
        let raw_attachments_json: Option<String> = row.get(4).map_err(ApplyChunkError::Sqlite)?;

        let event_seq = u64::try_from(seq_raw).map_err(|_| {
            ApplyChunkError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(0, seq_raw))
        })?;
        let position = if item_index_raw < 0 {
            TimelinePosition::Event(event_seq)
        } else {
            let item_index = usize::try_from(item_index_raw).map_err(|_| {
                ApplyChunkError::Sqlite(rusqlite::Error::IntegralValueOutOfRange(1, item_index_raw))
            })?;
            TimelinePosition::ForkItem {
                event_seq,
                item_index,
            }
        };
        let block: ConversationBlockDto =
            serde_json::from_str(&block_json).map_err(ApplyChunkError::Encode)?;
        let raw_attachments = raw_attachments_json
            .as_deref()
            .map(serde_json::from_str::<Vec<MessageAttachment>>)
            .transpose()
            .map_err(ApplyChunkError::Encode)?;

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
            configure_connection(&conn, false)?;
            conn.execute_batch(SCHEMA_SQL)?;
            conn.execute_batch(&format!("PRAGMA user_version = {TIMELINE_SCHEMA_VERSION};"))?;
            Ok(conn)
        },
        DbTarget::File(db_path) => match open_and_initialize_file(db_path) {
            Ok(conn) => Ok(conn),
            Err(error) if is_recoverable_corruption(&error) => {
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
    configure_connection(&conn, true)?;
    let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current_version == TIMELINE_SCHEMA_VERSION {
        return Ok(conn);
    }
    let conn = if current_version != 0 {
        drop(conn);
        remove_db_files(db_path);
        let fresh = Connection::open(db_path)?;
        configure_connection(&fresh, true)?;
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

fn configure_connection(conn: &Connection, file_backed: bool) -> rusqlite::Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS))?;
    if file_backed {
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;")?;
    } else {
        conn.execute_batch("PRAGMA temp_store = MEMORY;")?;
    }
    Ok(())
}

fn is_recoverable_corruption(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(ffi_err, message) => {
            matches!(
                ffi_err.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::SchemaChanged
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

fn remove_db_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use astrcode_core::{
        blob::SessionBlobRef,
        compaction::CompactStrategy,
        event::{
            AssistantAttemptOutcome, CompactionDetails, DurableEvent, DurableEventPayload,
            StoredEvent, ToolCallOutcome, TranscriptRewriteReason,
        },
        llm::{LlmContent, LlmMessage, LlmRole, TranscriptMessage},
        message_attachment::MessageAttachment,
        tool::{ToolResult, ToolResultArtifactSlice},
        types::{Cursor, SessionId, ToolCallId, new_message_id},
    };
    use astrcode_session_projection::{SessionReadModel, SessionSummary};
    use astrcode_storage::{
        EventConsumerCheckpointOutcome, EventConsumerCheckpointReset, EventConsumerState,
        EventReader, SessionBlobStore, SessionEventJournal, SessionPathResolver, SessionReader,
        SessionStore, StorageError, ToolResultArtifactStore, in_memory::InMemoryEventStore,
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    use super::*;
    use crate::http::conversation_timeline::{DEFAULT_PAGE_ITEMS, MAX_PAGE_BYTES};

    struct CountingStore {
        inner: InMemoryEventStore,
        replay_calls: AtomicUsize,
        uncertain_durability: AtomicBool,
    }

    impl CountingStore {
        fn new() -> Self {
            Self {
                inner: InMemoryEventStore::new(),
                replay_calls: AtomicUsize::new(0),
                uncertain_durability: AtomicBool::new(false),
            }
        }

        fn replay_calls(&self) -> usize {
            self.replay_calls.load(Ordering::SeqCst)
        }

        fn reset_replay_calls(&self) {
            self.replay_calls.store(0, Ordering::SeqCst);
        }

        fn check_durability(&self, session_id: &SessionId) -> Result<(), StorageError> {
            if self.uncertain_durability.load(Ordering::SeqCst) {
                return Err(StorageError::DurabilityUncertain {
                    session_id: session_id.clone(),
                    through_seq: 99,
                    reason: "injected uncertain fsync".into(),
                });
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl EventReader for CountingStore {
        async fn replay_events(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.replay_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.replay_events(session_id).await
        }

        async fn latest_cursor(
            &self,
            session_id: &SessionId,
        ) -> Result<Option<Cursor>, StorageError> {
            self.inner.latest_cursor(session_id).await
        }

        async fn replay_from(
            &self,
            session_id: &SessionId,
            cursor: &Cursor,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.replay_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.replay_from(session_id, cursor).await
        }

        async fn replay_from_limited(
            &self,
            session_id: &SessionId,
            cursor: &Cursor,
            max_events: usize,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.replay_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .replay_from_limited(session_id, cursor, max_events)
                .await
        }

        async fn replay_from_start_limited(
            &self,
            session_id: &SessionId,
            max_events: usize,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.replay_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .replay_from_start_limited(session_id, max_events)
                .await
        }

        async fn replay_before_limited(
            &self,
            session_id: &SessionId,
            before: Option<&Cursor>,
            max_events: usize,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.replay_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .replay_before_limited(session_id, before, max_events)
                .await
        }

        async fn tool_settlements_after(
            &self,
            session_id: &SessionId,
            after_seq: u64,
            call_ids: HashSet<ToolCallId>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.check_durability(session_id)?;
            self.inner
                .tool_settlements_after(session_id, after_seq, call_ids)
                .await
        }

        async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
            self.inner.list_sessions().await
        }
    }

    #[async_trait::async_trait]
    impl SessionReader for CountingStore {
        async fn session_read_model(
            &self,
            session_id: &SessionId,
        ) -> Result<Arc<SessionReadModel>, StorageError> {
            self.inner.session_read_model(session_id).await
        }

        async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
            self.inner.list_session_summaries().await
        }
    }

    #[async_trait::async_trait]
    impl SessionPathResolver for CountingStore {
        async fn session_store_dir(
            &self,
            session_id: &SessionId,
        ) -> Result<Option<PathBuf>, StorageError> {
            self.inner.session_store_dir(session_id).await
        }

        async fn planned_session_store_dir(
            &self,
            session_id: &SessionId,
            working_dir: &str,
            parent_session_id: Option<&SessionId>,
            source_extension: Option<&str>,
        ) -> Result<Option<PathBuf>, StorageError> {
            self.inner
                .planned_session_store_dir(
                    session_id,
                    working_dir,
                    parent_session_id,
                    source_extension,
                )
                .await
        }
    }

    #[async_trait::async_trait]
    impl ToolResultArtifactStore for CountingStore {
        async fn read_tool_result_artifact(
            &self,
            session_id: &SessionId,
            artifact_id: &str,
            byte_offset: usize,
            max_bytes: usize,
        ) -> Result<ToolResultArtifactSlice, StorageError> {
            self.inner
                .read_tool_result_artifact(session_id, artifact_id, byte_offset, max_bytes)
                .await
        }
    }

    #[async_trait::async_trait]
    impl SessionBlobStore for CountingStore {
        async fn write_session_blob(
            &self,
            session_id: &SessionId,
            bytes: Vec<u8>,
        ) -> Result<SessionBlobRef, StorageError> {
            self.inner.write_session_blob(session_id, bytes).await
        }

        async fn read_session_blob(
            &self,
            session_id: &SessionId,
            blob_id: &str,
        ) -> Result<Vec<u8>, StorageError> {
            self.inner.read_session_blob(session_id, blob_id).await
        }
    }

    #[async_trait::async_trait]
    impl SessionEventJournal for CountingStore {
        async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
            self.inner.create_session(event).await
        }

        async fn append_events(
            &self,
            events: Vec<DurableEvent>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.inner.append_events(events).await
        }

        async fn ensure_no_uncertain_durability(
            &self,
            session_id: &SessionId,
        ) -> Result<(), StorageError> {
            self.check_durability(session_id)
        }
    }

    #[async_trait::async_trait]
    impl SessionStore for CountingStore {
        async fn event_consumer_state(
            &self,
            session_id: &SessionId,
            consumer_id: &str,
        ) -> Result<EventConsumerState, StorageError> {
            self.inner
                .event_consumer_state(session_id, consumer_id)
                .await
        }

        async fn checkpoint_event_consumer(
            &self,
            session_id: &SessionId,
            consumer_id: &str,
            expected_revision: u64,
            seq: u64,
        ) -> Result<EventConsumerCheckpointOutcome, StorageError> {
            self.inner
                .checkpoint_event_consumer(session_id, consumer_id, expected_revision, seq)
                .await
        }

        async fn set_event_consumer_paused(
            &self,
            session_id: &SessionId,
            consumer_id: &str,
            paused: bool,
        ) -> Result<EventConsumerState, StorageError> {
            self.inner
                .set_event_consumer_paused(session_id, consumer_id, paused)
                .await
        }

        async fn reset_event_consumer_checkpoint(
            &self,
            session_id: &SessionId,
            consumer_id: &str,
            reset: EventConsumerCheckpointReset,
        ) -> Result<EventConsumerState, StorageError> {
            self.inner
                .reset_event_consumer_checkpoint(session_id, consumer_id, reset)
                .await
        }

        async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
            self.inner.delete_session(session_id).await
        }
    }

    async fn build_rich_session(
        store: &Arc<CountingStore>,
        session_id: &SessionId,
    ) -> (u64, Vec<u8>, Vec<u8>) {
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test-model",
            ))
            .await
            .unwrap();

        let fork_img_bytes = b"\x89PNG\r\n\x1a\nfork-image-bytes".to_vec();
        let fork_blob = store
            .write_session_blob(session_id, fork_img_bytes.clone())
            .await
            .unwrap();
        let user_img_bytes = b"\x89PNG\r\n\x1a\nlive-user-image-bytes".to_vec();
        let user_blob = store
            .write_session_blob(session_id, user_img_bytes.clone())
            .await
            .unwrap();

        let fork_user = LlmMessage::user_with_attachments(
            "forked prompt",
            &[MessageAttachment::from_blob(
                "fork.png",
                "image/png",
                fork_blob,
            )],
        );
        let fork_assistant_call = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                call_id: "fork-call".into(),
                provider_call_id: Some("p-fork".into()),
                name: "read".into(),
                arguments: serde_json::json!({"path": "fork.rs"}),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        };
        let forked = store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionForked {
                    input_token_anchor: None,
                    source_session_id: "origin".into(),
                    source_cursor: "5".into(),
                    first_user_message: Some("forked prompt".into()),
                    messages: vec![
                        TranscriptMessage::plain(fork_user),
                        TranscriptMessage::plain(fork_assistant_call),
                    ],
                },
            ))
            .await
            .unwrap();

        let mut events = vec![
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallSettled {
                    call_id: "fork-call".into(),
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success("fork tool output"),
                },
            ),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "turn 1 with image".into(),
                    attachments: vec![MessageAttachment::from_blob(
                        "screen.png",
                        "image/png",
                        user_blob,
                    )],
                    accepted_seq: None,
                },
            ),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallRequested {
                    call_id: "live-call-1".into(),
                    provider_call_id: "p1".into(),
                    tool_name: "grep".into(),
                    arguments: r#"{"pattern":"hello"}"#.into(),
                },
            ),
        ];
        // Insert > EVENT_CHUNK non-visible events between declaration and settlement.
        events.extend((0..EVENT_CHUNK + 5).map(|_| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ModelIdChanged {
                    model_id: "test-model".into(),
                },
            )
        }));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: "live-call-1".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success("matched line 42"),
            },
        ));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::AssistantMessage {
                message_id: new_message_id(),
                text: "turn 1 answer".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: AssistantAttemptOutcome::Completed,
            },
        ));
        store.append_events(events).await.unwrap();

        let append_compaction =
            |store: Arc<CountingStore>, session_id: SessionId, summary: &'static str| async move {
                let model = store.session_read_model(&session_id).await.unwrap();
                let messages: Vec<LlmMessage> = model
                    .model_context
                    .messages
                    .iter()
                    .map(|entry| (*entry.message).clone())
                    .collect();
                let fingerprint = astrcode_core::event::transcript_prefix_fingerprint(
                    &model.system_prompt.text,
                    &messages,
                )
                .unwrap();
                store
                    .append_event(DurableEvent::session(
                        session_id,
                        DurableEventPayload::TranscriptRewritten {
                            source_seq: model.stats.last_seq,
                            source_fingerprint: fingerprint,
                            messages: vec![TranscriptMessage::plain(LlmMessage::user(summary))],
                            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                                trigger: "manual".into(),
                                pre_tokens: 200,
                                post_tokens: 40,
                                summary: summary.into(),
                                transcript_path: None,
                                strategy: CompactStrategy::Manual {
                                    keep_recent_turns: None,
                                },
                            }),
                        },
                    ))
                    .await
                    .unwrap();
            };

        append_compaction(Arc::clone(store), session_id.clone(), "compaction summary").await;
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "turn 2 question".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::RecapGenerated {
                    text: "session recap".into(),
                    source: "test".into(),
                },
            ))
            .await
            .unwrap();
        (forked.seq, fork_img_bytes, user_img_bytes)
    }

    async fn collect_all_pages(
        reader: &dyn ConversationTimelineReader,
        session_id: &SessionId,
        budget: PageBudget,
    ) -> Vec<(Vec<ConversationBlockDto>, Option<TimelineCursor>, bool)> {
        let mut pages = Vec::new();
        let mut before = None;
        for _ in 0..64 {
            let page = reader
                .page_before(session_id, before.as_ref(), budget)
                .await
                .unwrap();
            let next = page.older_cursor.clone();
            let has_older = page.has_older;
            pages.push((page.items, page.older_cursor, has_older));
            if !has_older {
                break;
            }
            before = next;
        }
        pages
    }

    #[tokio::test]
    async fn sqlite_timeline_matches_jsonl_reader_across_turns_tools_compaction_fork_and_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId::new("shadow-parity");
        let store = Arc::new(CountingStore::new());
        let (fork_seq, fork_img_bytes, user_img_bytes) =
            build_rich_session(&store, &session_id).await;

        let jsonl = EventLogConversationTimeline::new(store.clone());
        let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());

        // Shadow-read parity across multiple item and byte budgets.
        for budget in [
            PageBudget {
                max_items: 1,
                max_bytes: MAX_PAGE_BYTES,
            },
            PageBudget {
                max_items: 2,
                max_bytes: MAX_PAGE_BYTES,
            },
            PageBudget {
                max_items: 3,
                max_bytes: MAX_PAGE_BYTES,
            },
            PageBudget {
                max_items: 10,
                max_bytes: 500,
            },
            PageBudget {
                max_items: DEFAULT_PAGE_ITEMS,
                max_bytes: MAX_PAGE_BYTES,
            },
        ] {
            let jsonl_pages = collect_all_pages(&jsonl, &session_id, budget).await;
            let sqlite_pages = collect_all_pages(&sqlite, &session_id, budget).await;
            assert_eq!(
                sqlite_pages.len(),
                jsonl_pages.len(),
                "page count mismatch for budget {budget:?}"
            );
            for (idx, ((s_items, s_cur, s_more), (j_items, j_cur, j_more))) in
                sqlite_pages.iter().zip(jsonl_pages.iter()).enumerate()
            {
                assert_eq!(
                    serde_json::to_value(s_items).unwrap(),
                    serde_json::to_value(j_items).unwrap(),
                    "items mismatch on page {idx} for budget {budget:?}"
                );
                assert_eq!(
                    s_cur, j_cur,
                    "older_cursor mismatch on page {idx} for budget {budget:?}"
                );
                assert_eq!(
                    s_more, j_more,
                    "has_older mismatch on page {idx} for budget {budget:?}"
                );
            }
        }

        // Verify hydrated image attachments on returned items while SQLite stores compact refs
        // only.
        let full_page = sqlite
            .page_before(
                &session_id,
                None,
                PageBudget {
                    max_items: DEFAULT_PAGE_ITEMS,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();
        let hydrated_images: Vec<Vec<u8>> = full_page
            .items
            .iter()
            .filter_map(|block| match block {
                ConversationBlockDto::User { attachments, .. } if !attachments.is_empty() => {
                    Some(BASE64_STANDARD.decode(&attachments[0].content).unwrap())
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            hydrated_images,
            vec![fork_img_bytes.clone(), user_img_bytes.clone()]
        );

        // Verify raw base64 is NOT stored inside SQLite `block_json`.
        let conn = Connection::open(dir.path().join(FILE_NAME)).unwrap();
        let stored_blob_jsons: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT block_json FROM timeline_items WHERE session_id = ?1")
                .unwrap();
            stmt.query_map(params![session_id.as_str()], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let encoded_user_img = BASE64_STANDARD.encode(&user_img_bytes);
        assert!(
            stored_blob_jsons
                .iter()
                .all(|json| !json.contains(&encoded_user_img)),
            "SQLite timeline must store compact blob references, never raw base64"
        );

        // Verify second compaction replaces older `compact-current` globally across all page sizes.
        let model = store.session_read_model(&session_id).await.unwrap();
        let messages: Vec<LlmMessage> = model
            .model_context
            .messages
            .iter()
            .map(|entry| (*entry.message).clone())
            .collect();
        let fingerprint = astrcode_core::event::transcript_prefix_fingerprint(
            &model.system_prompt.text,
            &messages,
        )
        .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::TranscriptRewritten {
                    source_seq: model.stats.last_seq,
                    source_fingerprint: fingerprint,
                    messages: vec![TranscriptMessage::plain(LlmMessage::user(
                        "newest compaction summary",
                    ))],
                    reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                        trigger: "manual".into(),
                        pre_tokens: 220,
                        post_tokens: 30,
                        summary: "newest compaction summary".into(),
                        transcript_path: None,
                        strategy: CompactStrategy::Manual {
                            keep_recent_turns: None,
                        },
                    }),
                },
            ))
            .await
            .unwrap();
        let full_after_second_compact = sqlite
            .page_before(
                &session_id,
                None,
                PageBudget {
                    max_items: DEFAULT_PAGE_ITEMS,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();
        let jsonl_after_second_compact = jsonl
            .page_before(
                &session_id,
                None,
                PageBudget {
                    max_items: DEFAULT_PAGE_ITEMS,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full_after_second_compact.items).unwrap(),
            serde_json::to_value(&jsonl_after_second_compact.items).unwrap()
        );
        let paged_one_by_one: Vec<ConversationBlockDto> = collect_all_pages(
            &sqlite,
            &session_id,
            PageBudget {
                max_items: 1,
                max_bytes: MAX_PAGE_BYTES,
            },
        )
        .await
        .into_iter()
        .rev()
        .flat_map(|(items, _, _)| items)
        .collect();
        assert_eq!(
            serde_json::to_value(&paged_one_by_one).unwrap(),
            serde_json::to_value(&full_after_second_compact.items).unwrap(),
            "SQLite pagination must stay deduplicated and page-size invariant across compactions"
        );

        // Verify ForkItem cursor bounds match EventLogConversationTimeline.
        for bad_cursor in [
            TimelineCursor::from_position(TimelinePosition::ForkItem {
                event_seq: fork_seq,
                item_index: 99,
            }),
            TimelineCursor::from_position(TimelinePosition::ForkItem {
                event_seq: fork_seq + 1,
                item_index: 0,
            }),
        ] {
            assert!(matches!(
                sqlite
                    .page_before(
                        &session_id,
                        Some(&bad_cursor),
                        PageBudget {
                            max_items: 10,
                            max_bytes: MAX_PAGE_BYTES,
                        },
                    )
                    .await,
                Err(ConversationTimelineError::InvalidCursor)
            ));
        }
    }

    #[tokio::test]
    async fn sqlite_timeline_avoids_jsonl_rescan_on_steady_state_pagination_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId::new("zero-rescan");
        let store = Arc::new(CountingStore::new());
        let (fork_seq, _, _) = build_rich_session(&store, &session_id).await;

        let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
        let budget = PageBudget {
            max_items: 2,
            max_bytes: MAX_PAGE_BYTES,
        };

        // Initial query backfills from JSONL.
        let first_pages = collect_all_pages(&sqlite, &session_id, budget).await;
        assert!(store.replay_calls() > 0);
        store.reset_replay_calls();

        // Steady-state deep pagination and ForkItem queries must NOT rescan JSONL at all.
        let second_pages = collect_all_pages(&sqlite, &session_id, budget).await;
        assert_eq!(second_pages.len(), first_pages.len());
        let fork_cursor = TimelineCursor::from_position(TimelinePosition::ForkItem {
            event_seq: fork_seq,
            item_index: 2,
        });
        let fork_page = sqlite
            .page_before(&session_id, Some(&fork_cursor), budget)
            .await
            .unwrap();
        assert_eq!(fork_page.items.len(), 2);
        assert_eq!(
            store.replay_calls(),
            0,
            "steady-state SQLite pagination must not read JSONL"
        );
        assert!(
            sqlite
                .sync_lanes
                .lock()
                .get(&session_id)
                .and_then(Weak::upgrade)
                .is_none(),
            "idle sync lane must drop its strong reference after sync completes"
        );
        drop(sqlite);

        // Reopening SQLite on the same DB file also serves pages with zero JSONL reads and
        // stays entirely on the steady-state fast path without allocating a sync lane.
        let reopened = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
        let reopened_pages = collect_all_pages(&reopened, &session_id, budget).await;
        assert_eq!(reopened_pages.len(), first_pages.len());
        assert_eq!(
            store.replay_calls(),
            0,
            "reopened SQLite timeline must reuse persisted watermark without JSONL rescan"
        );
        assert!(
            reopened.sync_lanes.lock().is_empty(),
            "steady-state fast path must not allocate a per-session sync lane"
        );

        // Appending 1 new event performs only 1 incremental chunk read, not a full backfill.
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::RecapGenerated {
                    text: "incremental tail".into(),
                    source: "test".into(),
                },
            ))
            .await
            .unwrap();
        let updated = reopened
            .page_before(&session_id, None, budget)
            .await
            .unwrap();
        assert!(matches!(
            updated.items.last(),
            Some(ConversationBlockDto::Recap { text, .. }) if text == "incremental tail"
        ));
        assert_eq!(store.replay_calls(), 1);
    }

    #[tokio::test]
    async fn sqlite_timeline_self_heals_after_corruption_schema_bump_db_deletion_and_recreation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(FILE_NAME);
        let session_id = SessionId::new("self-heal-timeline");
        let store = Arc::new(CountingStore::new());
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test-model",
            ))
            .await
            .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "original prompt".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();

        let budget = PageBudget {
            max_items: DEFAULT_PAGE_ITEMS,
            max_bytes: MAX_PAGE_BYTES,
        };
        let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
        let initial = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(initial.items.len(), 1);
        let initial_json = serde_json::to_value(&initial.items).unwrap();

        // Case A: Corrupt DB file on disk -> self-heals on next query.
        sqlite.db.close_connection();
        std::fs::write(&db_path, b"corrupted sqlite bytes").unwrap();
        let after_corrupt = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(
            serde_json::to_value(&after_corrupt.items).unwrap(),
            initial_json
        );

        // Case B: Schema user_version mismatch -> recreates DB and rebuilds.
        sqlite.db.close_connection();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 999;").unwrap();
        }
        let after_bump = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(
            serde_json::to_value(&after_bump.items).unwrap(),
            initial_json
        );

        // Case C: External DB deletion -> rebuilds from JSONL.
        sqlite.db.close_connection();
        remove_db_files(&db_path);
        let after_delete = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(
            serde_json::to_value(&after_delete.items).unwrap(),
            initial_json
        );

        // Case D: Full explicit rebuild_all().
        sqlite.rebuild_all().await;
        let after_rebuild = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(
            serde_json::to_value(&after_rebuild.items).unwrap(),
            initial_json
        );

        // Case E: Session deleted and recreated with the SAME SessionId -> rebuilds without stale
        // rows.
        store.delete_session(&session_id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test-model",
            ))
            .await
            .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "recreated prompt".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();
        let recreated = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert!(matches!(
            recreated.items.as_slice(),
            [ConversationBlockDto::User { text, .. }] if text == "recreated prompt"
        ));
    }

    #[tokio::test]
    async fn sqlite_timeline_respects_confirmed_watermark_and_blocks_uncertain_durability() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(FILE_NAME);
        let session_id = SessionId::new("watermark-strict");
        let store = Arc::new(CountingStore::new());
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test-model",
            ))
            .await
            .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "confirmed message".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();

        let budget = PageBudget {
            max_items: DEFAULT_PAGE_ITEMS,
            max_bytes: MAX_PAGE_BYTES,
        };
        let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
        let confirmed = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(confirmed.items.len(), 1);

        // Append an event behind an uncertain durability barrier.
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "unconfirmed message".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();
        store.uncertain_durability.store(true, Ordering::SeqCst);

        assert!(matches!(
            sqlite.page_before(&session_id, None, budget).await,
            Err(ConversationTimelineError::Storage(
                StorageError::DurabilityUncertain { .. }
            ))
        ));

        // Verify SQLite watermark stayed at seq 1 (never consumed unconfirmed seq 2).
        let conn = Connection::open(&db_path).unwrap();
        let projected_seq: i64 = conn
            .query_row(
                "SELECT projected_seq FROM timeline_sessions WHERE session_id = ?1",
                params![session_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(projected_seq, 1);
        drop(conn);

        // Once durability is confirmed, SQLite catches up to seq 2 cleanly.
        store.uncertain_durability.store(false, Ordering::SeqCst);
        let caught_up = sqlite.page_before(&session_id, None, budget).await.unwrap();
        assert_eq!(caught_up.items.len(), 2);
        assert!(matches!(
            caught_up.items.last(),
            Some(ConversationBlockDto::User { text, .. }) if text == "unconfirmed message"
        ));
    }
}
