//! 基于文件系统的会话仓库。
//!
//! 管理按项目组织的会话事件日志，目录结构为：
//! `~/.astrcode/projects/<project>/sessions/<session>/`
//!
//! 模块划分:
//! - `projection`:事件日志同步维护的读模型缓存与原子提交点
//! - `owner_lease`:跨进程会话目录所有权租约
//! - `durability`:fsync 结果不确定时的 sticky 状态机
//! - `consumer_state`:durable event consumer 状态的读写
//! - `dir_scan`:项目/会话目录扫描与路径布局
//! - `log_stamp`:跨平台日志文件印记
//! - `session_index`:可重建的 SQLite WAL 摘要/路径/FTS5 索引层
//! - `reader` / `journal` / `store` / `artifacts`:各 trait 端口实现

mod artifacts;
mod consumer_state;
mod dir_scan;
mod durability;
mod journal;
pub(crate) mod log_stamp;
mod owner_lease;
mod projection;
mod reader;
mod session_id;
pub(crate) mod session_index;
mod store;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use astrcode_core::{config::defaults::astrcode_dir, event::DurableEvent, types::SessionId};
use astrcode_session_projection::{ProjectionError, SessionReadModel, SessionSummary};
use parking_lot::{Mutex, RwLock};
use tokio::sync::Semaphore;

use self::{
    log_stamp::LogStamp,
    owner_lease::SessionOwnerLease,
    projection::SessionVisibility,
    session_id::validate_session_id,
    session_index::{IndexedSessionUpsert, SessionIndex, extract_search_text_from_model},
};
use crate::{
    StorageError,
    event_log::{EventLog, PublishedWatermark, WriteHandle},
};

fn validate_storage_session_id(id: &SessionId) -> Result<(), StorageError> {
    validate_session_id(id.as_str()).map_err(|error| StorageError::InvalidId(error.to_string()))
}

fn invalid_event(error: ProjectionError) -> StorageError {
    StorageError::InvalidEvent(error.to_string())
}

fn corrupt_projection(error: ProjectionError) -> StorageError {
    StorageError::CorruptLog(error.to_string())
}

fn append_session_id(events: &[DurableEvent]) -> Result<SessionId, StorageError> {
    events
        .first()
        .map(|event| event.session_id.clone())
        .ok_or_else(|| StorageError::InvalidEvent("event batch cannot be empty".into()))
}

/// 基于文件系统的会话仓库。
///
/// 管理按项目组织的会话事件日志，目录结构为：
/// `~/.astrcode/projects/<project>/sessions/<session>/`
///
/// JSONL 为唯一事实源（SSOT），SQLite WAL 索引（`.astrcode-session-index.sqlite3`）
/// 作为可重建派生层加速摘要枚举、路径定位与全文搜索。
pub struct FileSystemSessionRepository {
    owner: Arc<()>,
    /// 已打开的会话元数据缓存，按会话 ID 索引
    sessions: RwLock<HashMap<SessionId, Arc<SessionMeta>>>,
    /// 冷会话摘要内存缓存:按会话 ID 缓存目录、日志印记与摘要,避免列表重复查询。
    cold_summaries: RwLock<HashMap<SessionId, (PathBuf, LogStamp, SessionSummary)>>,
    /// 冷打开与删除/回收按会话串行，避免重复磁盘恢复或删除窗口期重开目录。
    /// 条目按本会话数有界,不主动回收。
    open_lanes: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    /// 可重建的 SQLite WAL 会话索引层。
    index: Arc<SessionIndex>,
    /// 所有项目目录的父目录：`~/.astrcode/projects/`
    projects_base: PathBuf,
}

/// 会话的内部元数据，持有事件日志。
struct SessionMeta {
    /// 本进程对该 session 目录的所有权租约。
    ///
    /// 当前文件系统仓库刻意采用单 repository owner 模型：同一 repository 可复用
    /// 已持有的 owner lease，其他 repository 或进程会收到明确错误。
    /// 使用 `Option` 包装，确保删除/回收目录前可显式释放锁句柄，即使仍有 `Arc<SessionMeta>` 存活。
    owner_lease: Mutex<Option<SessionOwnerLease>>,
    /// `owner_lease` 初始化时缓存的规范会话目录，供只读路径无锁访问。
    canonical_dir: PathBuf,
    /// 事件日志实例（SWMR：读端按发布水印无锁并发，写端由独占 `WriteHandle` 串行）。
    log: EventLog,
    /// 当前会话所在目录。
    dir: PathBuf,
    /// 对外可见状态：读模型快照、已发布日志水印与 sticky durability 状态在同一原子提交点推进。
    visibility: Arc<SessionVisibility>,
    /// 最近已同步至 SQLite 索引的 `(seq, settled)` 状态，避免重复写入同一版本。
    last_indexed_state: Arc<Mutex<Option<(u64, bool)>>>,
    /// 串行化 durable consumer 状态，避免慢订阅者阻塞事件日志提交。
    consumer_state_lane: Semaphore,
}

impl SessionMeta {
    fn new(
        dir: PathBuf,
        owner_lease: SessionOwnerLease,
        log: EventLog,
        projection: SessionReadModel,
        indexed_on_open: bool,
    ) -> Self {
        let canonical_dir = owner_lease.canonical_dir().to_path_buf();
        let settled = !projection.needs_startup_repair();
        let last_indexed_state = indexed_on_open.then_some((projection.stats.last_seq, settled));
        let published = log.published();
        Self {
            owner_lease: Mutex::new(Some(owner_lease)),
            canonical_dir,
            log,
            dir,
            visibility: Arc::new(SessionVisibility::new(projection, published)),
            last_indexed_state: Arc::new(Mutex::new(last_indexed_state)),
            consumer_state_lane: Semaphore::new(1),
        }
    }

    pub(super) fn canonical_dir(&self) -> &Path {
        &self.canonical_dir
    }

    pub(super) fn confirmed_watermark(
        &self,
        session_id: &SessionId,
    ) -> Result<PublishedWatermark, StorageError> {
        self.visibility.confirmed_watermark(session_id)
    }

    pub(super) fn ensure_no_uncertain_durability(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        self.visibility.ensure_no_uncertain_durability(session_id)
    }

    /// 获取会话独占写句柄并在句柄保护下校验无未决 durability 错误。
    pub(super) async fn acquire_confirmed_write_handle(
        &self,
        session_id: &SessionId,
    ) -> Result<WriteHandle, StorageError> {
        let handle = self.log.acquire_write_handle().await?;
        self.visibility.ensure_no_uncertain_durability(session_id)?;
        Ok(handle)
    }

    /// 在已刷盘状态下同步更新 SQLite 会话索引（在持有 `WriteHandle` 的阻塞任务内直接调用）。
    pub(super) fn record_index_if_clean_blocking(
        index: &SessionIndex,
        dir: &Path,
        last_indexed_state: &Mutex<Option<(u64, bool)>>,
        model: &SessionReadModel,
        log_next_seq: u64,
        known_stamp: Option<LogStamp>,
    ) {
        let last_seq = model.stats.last_seq;
        if last_seq.checked_add(1) != Some(log_next_seq) {
            return;
        }
        let settled = !model.needs_startup_repair();
        if *last_indexed_state.lock() == Some((last_seq, settled)) {
            return;
        }
        let Some(stamp) = known_stamp.or_else(|| {
            let log_path =
                FileSystemSessionRepository::event_log_path(dir, &model.identity.session_id);
            LogStamp::read(&log_path)
        }) else {
            return;
        };
        let entry = IndexedSessionUpsert {
            session_dir: dir.to_path_buf(),
            settled,
            stamp,
            summary: model.to_summary(),
            search_text: extract_search_text_from_model(model),
        };
        if index.upsert_session(&entry) {
            *last_indexed_state.lock() = Some((last_seq, settled));
        }
    }

    pub(super) async fn record_index_if_clean(
        &self,
        index: &Arc<SessionIndex>,
        known_stamp: Option<LogStamp>,
    ) {
        let model = self.visibility.snapshot();
        let log_next_seq = self.log.published().next_seq;
        let index = Arc::clone(index);
        let dir = self.dir.clone();
        let last_indexed_state = Arc::clone(&self.last_indexed_state);
        let _ = crate::durable_write::spawn_blocking_storage("session index write", move || {
            Self::record_index_if_clean_blocking(
                &index,
                &dir,
                &last_indexed_state,
                &model,
                log_next_seq,
                known_stamp,
            );
            Ok(())
        })
        .await;
    }

    /// 排空并释放会话目录下的所有 OS 文件句柄（写句柄、活跃读句柄、owner lease 锁文件）。
    pub(super) async fn close_for_removal(&self) {
        self.log.close().await;
        let lease = self.owner_lease.lock().take();
        if let Some(lease) = lease {
            let _ = crate::durable_write::spawn_blocking_storage(
                "session owner lease close",
                move || {
                    drop(lease);
                    Ok(())
                },
            )
            .await;
        }
    }
}

impl Default for FileSystemSessionRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSystemSessionRepository {
    /// 创建新的文件系统会话仓库。
    ///
    /// 会话按 `working_dir` 动态分发到对应的项目目录，不再绑定启动时的 cwd。
    pub fn new() -> Self {
        Self::with_projects_base(astrcode_dir().join("projects"))
    }

    pub(crate) fn with_projects_base(projects_base: PathBuf) -> Self {
        if let Err(e) = std::fs::create_dir_all(&projects_base) {
            tracing::warn!(
                "Failed to create projects dir {}: {e}",
                projects_base.display()
            );
        }
        let index = Arc::new(SessionIndex::new(&projects_base));
        Self {
            owner: Arc::new(()),
            sessions: RwLock::new(HashMap::new()),
            cold_summaries: RwLock::new(HashMap::new()),
            open_lanes: Mutex::new(HashMap::new()),
            index,
            projects_base,
        }
    }

    #[cfg(feature = "testing")]
    pub(crate) async fn fail_next_durable_sync(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        self.get_or_open_meta(session_id)
            .await?
            .log
            .fail_next_sync()
            .await
    }

    /// 获取指定会话的事件日志文件路径。
    fn event_log_path(session_dir: &Path, id: &SessionId) -> PathBuf {
        session_dir.join(format!("session-{id}.jsonl"))
    }

    pub(super) fn session_lifecycle_lane(
        &self,
        session_id: &SessionId,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.open_lanes
            .lock()
            .entry(session_id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 获取或打开会话元数据。
    ///
    /// 如果会话已在内存中则直接返回缓存；否则从磁盘打开事件日志，
    /// 恢复其内存中的 seq 计数器，并加入缓存。
    async fn get_or_open_meta(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionMeta>, StorageError> {
        validate_storage_session_id(session_id)?;

        if let Some(meta) = self.sessions.read().get(session_id).cloned() {
            return Ok(meta);
        }

        let lane = self.session_lifecycle_lane(session_id);
        let _permit = lane.lock().await;

        // 拿到 lane 后再查一次:前一个 opener 可能已经完成了插入。
        if let Some(meta) = self.sessions.read().get(session_id).cloned() {
            return Ok(meta);
        }

        // 磁盘打开与 projection 恢复可能较慢；不得持 `sessions` 写锁跨越 await，
        // 否则会阻塞同实例上的 append，并在 Windows 上与未释放的
        // EventLog 句柄争用同一 JSONL 文件。
        let dir = self.existing_session_dir(session_id).await?;
        let owner_lease = SessionOwnerLease::acquire(&dir, &self.owner).await?;
        let log_path = Self::event_log_path(&dir, session_id);
        let index = Arc::clone(&self.index);
        let dir_for_index = dir.clone();
        let (log, projection, indexed_on_open) = EventLog::open_with_projection_and_hook(
            log_path,
            session_id.clone(),
            move |model, stamp| {
                let settled = !model.needs_startup_repair();
                index.upsert_if_stale_with(
                    &model.identity.session_id,
                    &dir_for_index,
                    settled,
                    &stamp,
                    || IndexedSessionUpsert {
                        session_dir: dir_for_index.clone(),
                        settled,
                        stamp: stamp.clone(),
                        summary: model.to_summary(),
                        search_text: extract_search_text_from_model(model),
                    },
                )
            },
        )
        .await?;
        let opened = Arc::new(SessionMeta::new(
            dir,
            owner_lease,
            log,
            projection,
            indexed_on_open,
        ));

        let result = {
            let mut sessions = self.sessions.write();
            if let Some(meta) = sessions.get(session_id) {
                Arc::clone(meta)
            } else {
                sessions.insert(session_id.clone(), Arc::clone(&opened));
                opened
            }
        };
        self.cold_summaries.write().remove(session_id);
        Ok(result)
    }
}
