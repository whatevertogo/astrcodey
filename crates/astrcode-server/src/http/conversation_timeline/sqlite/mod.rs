//! 可删除、可重建的 SQLite WAL 物化 Conversation Timeline 读模型。
//!
//! - **唯一真相源**：durable JSONL（经 [`SessionStore`] 的 `confirmed_watermark` 门控访问）。
//! - **并发模型**：文件模式下采用 WAL 单写者 + 有界只读连接池，稳态并发分页互不阻塞且与写入并发。
//! - **投影模型**：按 `(session_id, event_seq, item_index)` 幂等推进每个会话的 `projected_seq`
//!   水印；`ToolCallSettled` 原地更新工具卡片与字节估算，`SessionForked` 只展开一次，重复
//!   `block_id`（如多次 compaction）保留最新位置。
//! - **故障降级**：schema 升级、数据库文件损坏或被外部删除时自动重建；若 SQLite 不可用则无感回退到
//!   [`EventLogConversationTimeline`]，不阻断对话渲染。

mod db;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use astrcode_core::types::SessionId;
use astrcode_protocol::http::ConversationBlockDto;
use astrcode_storage::{SessionStore, StorageError};
use parking_lot::Mutex;

#[cfg_attr(all(feature = "testing", not(test)), allow(dead_code))]
use self::db::FILE_NAME;
use self::db::{
    ConfirmedSessionHead, DbOpError, QueryPageResult, RawTimelineEntry, SqliteTimelineDb,
};
use super::{
    ConversationTimelineError, ConversationTimelinePage, ConversationTimelineRawPage,
    ConversationTimelineReader, EVENT_CHUNK, EventLogConversationTimeline, PageBudget,
    TimelineBlockJson, TimelineCursor, TimelineEntry, TimelinePosition,
    hydrate_attachments_to_dtos, hydrate_timeline_entries,
};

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
    #[cfg(test)]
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

    async fn try_query_current<T, P, Q, F, Fut>(
        &self,
        session_id: &SessionId,
        head: ConfirmedSessionHead,
        query: Q,
        finalize: F,
    ) -> Result<PageHit<P>, ConversationTimelineError>
    where
        T: Send + 'static,
        Q: FnOnce(
                &SqliteTimelineDb,
                &SessionId,
                &ConfirmedSessionHead,
            ) -> Result<QueryPageResult<T>, DbOpError>
            + Send
            + 'static,
        F: FnOnce(Vec<T>, bool, bool) -> Fut,
        Fut: std::future::Future<Output = P>,
    {
        let db = Arc::clone(&self.db);
        let sid = session_id.clone();
        let query_result = tokio::task::spawn_blocking(move || query(&db, &sid, &head)).await;

        match query_result {
            Ok(Ok(QueryPageResult::Ready {
                entries,
                dropped_items,
                align_to_turn_start,
            })) => Ok(PageHit::Ready(
                finalize(entries, dropped_items, align_to_turn_start).await,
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

    async fn load_or_sync<P, Q, QFut, Fb, FbFut>(
        &self,
        session_id: &SessionId,
        mut try_query: Q,
        fallback: Fb,
    ) -> Result<P, ConversationTimelineError>
    where
        Q: FnMut(ConfirmedSessionHead) -> QFut,
        QFut: std::future::Future<Output = Result<PageHit<P>, ConversationTimelineError>>,
        Fb: FnOnce() -> FbFut,
        FbFut: std::future::Future<Output = Result<P, ConversationTimelineError>>,
    {
        let head = self.load_confirmed_head(session_id).await?;

        // 稳态快速路径：单次 spawn_blocking 内经只读 WAL 连接校验水印并读页，不获取 sync_lane。
        match try_query(head.clone()).await? {
            PageHit::Ready(page) => return Ok(page),
            PageHit::Unavailable => return fallback().await,
            PageHit::NeedsSync => {},
        }

        // 冷会话或有新确认事件：按 session 串行追平后再读页。
        if !self.sync_session(session_id, &head).await? {
            return fallback().await;
        }

        match try_query(head).await? {
            PageHit::Ready(page) => Ok(page),
            PageHit::NeedsSync | PageHit::Unavailable => fallback().await,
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

        let mut resync_restarts = 0u8;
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
            let expected_base = next_cursor;
            let db = Arc::clone(&self.db);
            let sid = session_id.clone();
            let created_ns = head.session_created_ns.clone();
            let applied = match tokio::task::spawn_blocking(move || {
                db.apply_event_chunk(&sid, &created_ns, expected_base, &chunk)
            })
            .await
            {
                Ok(Ok(seq)) => seq,
                Ok(Err(DbOpError::NeedsFullResync)) if resync_restarts == 0 => {
                    resync_restarts += 1;
                    next_cursor = None;
                    continue;
                },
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
            Self::NeedsFullResync | Self::Unavailable => None,
        }
    }
}

enum PageHit<T> {
    Ready(T),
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
        self.load_or_sync(
            session_id,
            |head| {
                self.try_query_current(
                    session_id,
                    head,
                    move |db, sid, head| db.query_page_if_current(sid, head, before_pos, budget),
                    |entries, dropped_items, align_to_turn_start| {
                        finalize_timeline_page(
                            session_id,
                            self.events.as_ref(),
                            entries,
                            dropped_items,
                            align_to_turn_start,
                        )
                    },
                )
            },
            || self.fallback.page_before(session_id, before, budget),
        )
        .await
    }

    async fn page_before_raw(
        &self,
        session_id: &SessionId,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelineRawPage, ConversationTimelineError> {
        let before_pos = before.map(|cursor| cursor.position);
        self.load_or_sync(
            session_id,
            |head| {
                self.try_query_current(
                    session_id,
                    head,
                    move |db, sid, head| {
                        db.query_raw_page_if_current(sid, head, before_pos, budget)
                    },
                    |entries, dropped_items, align_to_turn_start| {
                        finalize_raw_timeline_page(
                            session_id,
                            self.events.as_ref(),
                            entries,
                            dropped_items,
                            align_to_turn_start,
                        )
                    },
                )
            },
            || self.fallback.page_before_raw(session_id, before, budget),
        )
        .await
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

#[derive(serde::Deserialize)]
struct BlockKindOnly<'a> {
    kind: &'a str,
}

fn is_user_block_json(block: &TimelineBlockJson) -> bool {
    match block {
        TimelineBlockJson::Parsed(dto) => matches!(dto, ConversationBlockDto::User { .. }),
        TimelineBlockJson::Raw(raw) => {
            serde_json::from_str::<BlockKindOnly<'_>>(raw.get()).is_ok_and(|tag| tag.kind == "user")
        },
    }
}

fn align_turn_and_cursor<T>(
    entries: &mut Vec<T>,
    dropped_items: bool,
    align_to_turn_start: bool,
    is_user: impl Fn(&T) -> bool,
    position: impl Fn(&T) -> TimelinePosition,
) -> (Option<TimelineCursor>, bool) {
    let turn_start = if align_to_turn_start {
        entries.iter().position(is_user).filter(|index| *index > 0)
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
                .map(|entry| TimelineCursor::from_position(position(entry)))
        })
        .flatten();
    (older_cursor, has_older)
}

async fn finalize_raw_timeline_page(
    session_id: &SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    mut entries: Vec<RawTimelineEntry>,
    dropped_items: bool,
    align_to_turn_start: bool,
) -> ConversationTimelineRawPage {
    let (older_cursor, has_older) = align_turn_and_cursor(
        &mut entries,
        dropped_items,
        align_to_turn_start,
        |entry| is_user_block_json(&entry.block),
        |entry| entry.position,
    );
    for entry in &mut entries {
        if let Some(raw) = entry.raw_attachments.take()
            && let TimelineBlockJson::Parsed(ConversationBlockDto::User { attachments, .. }) =
                &mut entry.block
        {
            *attachments = hydrate_attachments_to_dtos(session_id, store, &raw).await;
        }
    }
    ConversationTimelineRawPage {
        items: entries.into_iter().map(|entry| entry.block).collect(),
        older_cursor,
        has_older,
    }
}

async fn finalize_timeline_page(
    session_id: &SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    mut entries: Vec<TimelineEntry>,
    dropped_items: bool,
    align_to_turn_start: bool,
) -> ConversationTimelinePage {
    let (older_cursor, has_older) = align_turn_and_cursor(
        &mut entries,
        dropped_items,
        align_to_turn_start,
        |entry| matches!(entry.block, ConversationBlockDto::User { .. }),
        |entry| entry.position,
    );
    hydrate_timeline_entries(session_id, store, &mut entries).await;
    ConversationTimelinePage {
        items: entries.into_iter().map(|entry| entry.block).collect(),
        older_cursor,
        has_older,
    }
}
