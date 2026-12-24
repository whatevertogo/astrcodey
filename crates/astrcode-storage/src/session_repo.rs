//! 基于文件系统的会话仓库。
//!
//! 管理按项目组织的会话事件日志，目录结构为：
//! `~/.astrcode/projects/<project>/sessions/<session>/`
//!
//! 模块划分:
//! - `projection`:事件日志同步维护的读模型缓存与原子提交点
//! - `owner_lease`:跨进程会话目录所有权租约
//! - `durability`:fsync 结果不确定时的 sticky 状态机
//! - `dir_scan`:项目/会话目录扫描与路径布局
//! - `log_stamp`:跨平台日志文件印记
//! - `session_index`:可重建的 SQLite WAL 摘要/路径/FTS5 索引层
//! - `reader` / `journal` / `store` / `artifacts`:各 trait 端口实现

mod artifacts;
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
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use astrcode_core::{
    config::defaults::astrcode_dir,
    event::{DurableEvent, DurableEventPayload, Phase, StoredEvent},
    time::format_rfc3339,
    types::SessionId,
};
use astrcode_session_projection::{ProjectionError, SessionReadModel, SessionSummary};
use log_stamp::LogStamp;
use owner_lease::SessionOwnerLease;
use parking_lot::{Mutex, RwLock};
use projection::SessionVisibility;
pub use reader::replay_session_events_read_only;
use session_id::validate_session_id;
use session_index::{
    IndexedSessionUpsert, SessionIndex, extract_search_text_from_model, is_search_text_saturated,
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

/// 热会话元数据缓存的默认容量上限；超出后按 LRU 驱逐空闲且已落盘的 `SessionMeta`。
const DEFAULT_MAX_HOT_SESSIONS: usize = 64;
/// 空闲热会话的默认驱逐 TTL；在打开/创建新会话时惰性触发，不启额外后台线程。
const DEFAULT_HOT_SESSION_IDLE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct CatalogScopeSync {
    synced_gen: Option<u64>,
    unsupported_log_count: u32,
    corrupt_log_count: u32,
}

impl CatalogScopeSync {
    fn diagnostics(&self) -> Option<(u64, u32, u32)> {
        self.synced_gen.map(|generation| {
            (
                generation,
                self.unsupported_log_count,
                self.corrupt_log_count,
            )
        })
    }

    fn record_synced(
        &mut self,
        generation: u64,
        unsupported_log_count: u32,
        corrupt_log_count: u32,
    ) {
        self.synced_gen = Some(generation);
        self.unsupported_log_count = unsupported_log_count;
        self.corrupt_log_count = corrupt_log_count;
    }

    fn invalidate_if_diagnostics_present(&mut self) {
        if self.unsupported_log_count > 0 || self.corrupt_log_count > 0 {
            self.synced_gen = None;
        }
    }
}

/// `query_session_catalog()` 的全量磁盘对账快照，按 root/all 视图分别缓存对应的 SQLite 索引代数与
/// 坏日志/旧格式诊断计数；稳态查询无需重复扫描目录或打开冷 `.jsonl` 读 `LogStamp`。
#[derive(Default)]
pub(super) struct CatalogSyncState {
    root: CatalogScopeSync,
    all: CatalogScopeSync,
}

impl CatalogSyncState {
    fn scope(&self, root_only: bool) -> &CatalogScopeSync {
        if root_only { &self.root } else { &self.all }
    }

    fn scope_mut(&mut self, root_only: bool) -> &mut CatalogScopeSync {
        if root_only {
            &mut self.root
        } else {
            &mut self.all
        }
    }

    pub(super) fn synced_diagnostics(&self, root_only: bool) -> Option<(u64, u32, u32)> {
        self.scope(root_only).diagnostics()
    }

    pub(super) fn record_synced(
        &mut self,
        root_only: bool,
        generation: u64,
        unsupported_log_count: u32,
        corrupt_log_count: u32,
    ) {
        self.scope_mut(root_only).record_synced(
            generation,
            unsupported_log_count,
            corrupt_log_count,
        );
    }

    pub(super) fn invalidate_if_diagnostics_present(&mut self) {
        self.root.invalidate_if_diagnostics_present();
        self.all.invalidate_if_diagnostics_present();
    }

    pub(super) fn invalidate_all(&mut self) {
        self.root.synced_gen = None;
        self.all.synced_gen = None;
    }
}

/// 单个冷会话的内存摘要缓存条目，以目录路径与 [`LogStamp`] 作为失效凭证。
pub(super) struct ColdSummaryEntry {
    pub(super) dir: PathBuf,
    pub(super) stamp: LogStamp,
    pub(super) summary: Arc<SessionSummary>,
}

/// [`FileSystemSessionRepository`] 的运行时诊断快照。
///
/// 反映当前内存缓存规模与累计查询/驱逐统计，供排障日志、监控采样与回归测试使用；
/// 各字段为无锁或短临界区瞬时采样，不保证跨字段强一致性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRepositoryDiagnostics {
    /// 当前驻留在热缓存中的已打开会话数（`sessions`）。
    pub hot_sessions: usize,
    /// 当前驻留在冷摘要缓存中的条目数（`cold_summaries`）。
    pub cold_summary_entries: usize,
    /// 当前活跃的会话生命周期串行通道数（`open_lanes`）。
    pub active_lifecycle_lanes: usize,
    /// `query_session_catalog()` 命中稳态 SQLite 快速路径的累计次数。
    pub catalog_fast_path_hits: u64,
    /// `query_session_catalog()` 回退执行全量磁盘对账的累计次数。
    pub catalog_reconcile_runs: u64,
    /// 热会话元数据缓存按容量或空闲 TTL 惰性驱逐的累计次数。
    pub hot_session_evictions: u64,
}

/// 仓库运行时诊断计数器集合（无锁原子计数），通过 [`FileSystemSessionRepository::diagnostics`]
/// 暴露快照。
#[derive(Default)]
pub(super) struct RepositoryDiagnostics {
    catalog_fast_path_hits: AtomicU64,
    catalog_reconcile_runs: AtomicU64,
    hot_session_evictions: AtomicU64,
}

impl RepositoryDiagnostics {
    pub(super) fn record_catalog_fast_path_hit(&self) {
        self.catalog_fast_path_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_catalog_reconcile_run(&self) {
        self.catalog_reconcile_runs.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_hot_session_eviction(&self) {
        self.hot_session_evictions.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(
        &self,
        hot_sessions: usize,
        cold_summary_entries: usize,
        active_lifecycle_lanes: usize,
    ) -> SessionRepositoryDiagnostics {
        SessionRepositoryDiagnostics {
            hot_sessions,
            cold_summary_entries,
            active_lifecycle_lanes,
            catalog_fast_path_hits: self.catalog_fast_path_hits.load(Ordering::Relaxed),
            catalog_reconcile_runs: self.catalog_reconcile_runs.load(Ordering::Relaxed),
            hot_session_evictions: self.hot_session_evictions.load(Ordering::Relaxed),
        }
    }
}

/// 热会话元数据缓存的驱逐策略与无锁单调访问时钟。
///
/// 驱逐在打开/创建新会话时惰性触发，不启动额外后台线程；
/// `access_clock` 提供无锁 LRU 顺序，`started_at` 作为相对毫秒时间戳基准用于判断空闲 TTL。
struct HotSessionEviction {
    /// 允许驻留的热会话上限（至少为 1）。
    max_sessions: usize,
    /// 空闲热会话超过该时长后在下一次惰性检查时被驱逐。
    idle_ttl: Duration,
    /// 单调递增访问序号，用于在读路径无锁更新热会话的新近程度。
    access_clock: AtomicU64,
    /// 仓库实例启动时刻，供 `SessionMeta::last_accessed_ms` 计算相对时间。
    started_at: Instant,
}

impl HotSessionEviction {
    fn new(max_sessions: usize, idle_ttl: Duration) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            idle_ttl,
            access_clock: AtomicU64::new(0),
            started_at: Instant::now(),
        }
    }

    fn max_sessions(&self) -> usize {
        self.max_sessions
    }

    fn idle_ttl_ms(&self) -> u64 {
        u64::try_from(self.idle_ttl.as_millis()).unwrap_or(u64::MAX)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn next_access_stamp(&self) -> (u64, u64) {
        let tick = self.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
        (tick, self.elapsed_ms())
    }
}

/// 基于文件系统的会话仓库。
///
/// 管理按项目组织的会话事件日志，目录结构为：
/// `~/.astrcode/projects/<project>/sessions/<session>/`
///
/// JSONL 为唯一事实源（SSOT），SQLite WAL 索引（`.astrcode-session-index.sqlite3`）
/// 作为可重建派生层加速摘要枚举、路径定位与全文搜索。
///
/// 锁获取顺序不变式：`open_lanes` 仅用于短暂获取或 `Drop` 回收 lane 槽位，绝不跨越 `.await`；
/// 异步 `SessionLifecycleLane` 可包裹同步锁（`sessions`、`cold_summaries`、`catalog_sync`），
/// 反向禁止，且这些同步锁彼此互不嵌套。
pub struct FileSystemSessionRepository {
    /// 所有项目目录的父目录（`~/.astrcode/projects/`），承载 JSONL 日志与 SQLite 索引文件。
    projects_base: PathBuf,
    /// 本仓库实例的进程内所有权令牌；`SessionOwnerLease` 通过 `Arc::ptr_eq` 允许同实例重入，
    /// 同时阻止其他仓库实例或进程并发写入同一会话目录。
    owner: Arc<()>,
    /// 已打开的热会话元数据缓存（按会话 ID 索引），持有 `EventLog`、租约与内存读模型快照；
    /// 超出容量或空闲超时后由 `hot_eviction` 惰性驱逐。
    sessions: RwLock<HashMap<SessionId, Arc<SessionMeta>>>,
    /// 热会话缓存的驱逐策略（容量上限、空闲 TTL）与无锁单调访问时钟。
    hot_eviction: HotSessionEviction,
    /// 按会话串行化生命周期操作（创建、冷打开、删除、回收、恢复、驱逐）的通道表；
    /// 使用 `Weak` 槽位并在最后一个 `SessionLifecycleLane` drop 时自回收，避免长寿命进程无界增长。
    open_lanes: Arc<Mutex<HashMap<SessionId, Weak<SessionLifecycleLane>>>>,
    /// 冷会话摘要二级内存缓存，按目录与 `LogStamp` 校验新鲜度；
    /// 用于冷列表对账时跳过重复解析未变更的 `.jsonl` 日志，并在 SQLite 暂不可用时兜底命中。
    cold_summaries: RwLock<HashMap<SessionId, ColdSummaryEntry>>,
    /// 可重建的 SQLite WAL 会话索引层，加速摘要分页、路径定位与 FTS5 全文搜索。
    index: Arc<SessionIndex>,
    /// `query_session_catalog()` 的全量磁盘对账状态（按 root/all 视图分别缓存已对齐的索引代数
    /// 与坏日志诊断计数），用于判定稳态查询能否走 SQLite 快速路径。
    catalog_sync: RwLock<CatalogSyncState>,
    /// 仓库运行时诊断计数器（快路径命中、全量对账与热会话驱逐次数），供 [`Self::diagnostics`]
    /// 采样。
    diagnostics: RepositoryDiagnostics,
}

pub(super) struct SessionLifecycleLane {
    session_id: SessionId,
    mutex: tokio::sync::Mutex<()>,
    lanes: Arc<Mutex<HashMap<SessionId, Weak<SessionLifecycleLane>>>>,
}

impl SessionLifecycleLane {
    pub(super) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutex.lock().await
    }

    pub(super) fn try_lock(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, tokio::sync::TryLockError> {
        self.mutex.try_lock()
    }
}

impl Drop for SessionLifecycleLane {
    fn drop(&mut self) {
        let mut lanes = self.lanes.lock();
        if lanes
            .get(&self.session_id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            lanes.remove(&self.session_id);
        }
    }
}

/// 记录已同步至 SQLite 索引的会话状态，供热写路径跳过 FTS5 重建与重复摘录扫描。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IndexedMetaState {
    last_seq: u64,
    settled: bool,
    search_text_full: bool,
    has_first_user_message: bool,
}

/// 会话的内部元数据，持有事件日志。
struct SessionMeta {
    /// 事件日志实例（SWMR：读端按发布水印无锁并发，写端由独占 `WriteHandle` 串行）。
    ///
    /// Invariant: declared before `owner_lease` so `EventLog` closes/flushes its file handles
    /// before `.astrcode-session-owner.lock` is released on drop.
    log: EventLog,
    /// 本进程对该 session 目录的所有权租约。
    ///
    /// 当前文件系统仓库刻意采用单 repository owner 模型：同一 repository 可复用
    /// 已持有的 owner lease，其他 repository 或进程会收到明确错误。
    /// 使用 `Option` 包装，确保删除/回收目录前可显式释放锁句柄，即使仍有 `Arc<SessionMeta>` 存活。
    owner_lease: Mutex<Option<SessionOwnerLease>>,
    /// `owner_lease` 初始化时缓存的规范会话目录，供只读路径无锁访问。
    canonical_dir: PathBuf,
    /// 当前会话所在目录。
    dir: PathBuf,
    /// 对外可见状态：读模型快照、已发布日志水印与 sticky durability 状态在同一原子提交点推进。
    visibility: Arc<SessionVisibility>,
    /// 最近已同步至 SQLite 索引的状态，避免重复写入同一版本或无谓触发 FTS5 重建。
    last_indexed_state: Arc<Mutex<Option<IndexedMetaState>>>,
    /// LRU 访问序号（单调递增）与相对仓库启动时间的最后访问毫秒数。
    last_accessed_tick: AtomicU64,
    last_accessed_ms: AtomicU64,
}

impl SessionMeta {
    fn new(
        dir: PathBuf,
        owner_lease: SessionOwnerLease,
        log: EventLog,
        projection: SessionReadModel,
        indexed_on_open: bool,
        access_tick: u64,
        elapsed_ms: u64,
    ) -> Self {
        let canonical_dir = owner_lease.canonical_dir().to_path_buf();
        let settled = !projection.needs_startup_repair();
        let has_first_user_message = projection.first_user_message().is_some();
        let last_indexed_state = indexed_on_open.then_some(IndexedMetaState {
            last_seq: projection.stats.last_seq,
            settled,
            search_text_full: false,
            has_first_user_message,
        });
        let published = log.published();
        Self {
            log,
            owner_lease: Mutex::new(Some(owner_lease)),
            canonical_dir,
            dir,
            visibility: Arc::new(SessionVisibility::new(projection, published)),
            last_indexed_state: Arc::new(Mutex::new(last_indexed_state)),
            last_accessed_tick: AtomicU64::new(access_tick),
            last_accessed_ms: AtomicU64::new(elapsed_ms),
        }
    }

    pub(super) fn touch(&self, access_tick: u64, elapsed_ms: u64) {
        self.last_accessed_tick
            .store(access_tick, Ordering::Relaxed);
        self.last_accessed_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    /// 判断本热会话是否满足全部安全驱逐不变式：无未确认 durability、已处于 `Idle` 或 `Error`
    /// 且无需启动修复、写句柄已落盘且空闲、SQLite 索引已追平当前 `last_seq`。
    pub(super) fn is_evictable(&self) -> bool {
        if self.visibility.pending_through_seq().is_some() {
            return false;
        }
        let model = self.visibility.snapshot();
        if !matches!(model.execution.phase, Phase::Idle | Phase::Error)
            || model.needs_startup_repair()
        {
            return false;
        }
        if !self
            .last_indexed_state
            .lock()
            .is_some_and(|state| state.last_seq == model.stats.last_seq && state.settled)
        {
            return false;
        }
        self.log.is_clean_for_eviction()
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
        last_indexed_state: &Mutex<Option<IndexedMetaState>>,
        model: &SessionReadModel,
        log_next_seq: u64,
        known_stamp: Option<LogStamp>,
        committed_batch: Option<&[StoredEvent]>,
    ) {
        let last_seq = model.stats.last_seq;
        if last_seq.checked_add(1) != Some(log_next_seq) {
            return;
        }
        let settled = !model.needs_startup_repair();
        let prev = *last_indexed_state.lock();
        if prev.is_some_and(|state| state.last_seq == last_seq && state.settled == settled) {
            return;
        }
        let Some(stamp) = known_stamp.or_else(|| {
            let log_path =
                FileSystemSessionRepository::event_log_path(dir, &model.identity.session_id);
            LogStamp::read(&log_path)
        }) else {
            index.invalidate_disk_reconciled();
            return;
        };

        if let Some(prev_state) = prev {
            let can_use_narrow = prev_state.last_seq == last_seq
                || committed_batch.is_some_and(|batch| {
                    batch
                        .first()
                        .is_some_and(|first| prev_state.last_seq.checked_add(1) == Some(first.seq))
                        && !batch_affects_indexed_content(
                            batch,
                            prev_state.search_text_full,
                            prev_state.has_first_user_message,
                        )
                });
            if can_use_narrow {
                let updated_at = format_rfc3339(model.stats.updated_at);
                match index.update_progress_metadata(
                    &model.identity.session_id,
                    settled,
                    &stamp,
                    &updated_at,
                    model.execution.phase,
                    last_seq,
                ) {
                    Some(true) => {
                        *last_indexed_state.lock() = Some(IndexedMetaState {
                            last_seq,
                            settled,
                            ..prev_state
                        });
                        return;
                    },
                    Some(false) => {
                        // Index row missing (e.g., DB recreated); fall back to full upsert.
                    },
                    None => return,
                }
            }
        }

        let summary = model.to_summary();
        let search_text = extract_search_text_from_model(model);
        let search_text_full = is_search_text_saturated(&search_text);
        let has_first_user_message = summary.first_user_message.is_some();
        let entry = IndexedSessionUpsert {
            session_dir: dir.to_path_buf(),
            settled,
            stamp,
            summary,
            search_text,
        };
        if index.upsert_session(&entry) {
            *last_indexed_state.lock() = Some(IndexedMetaState {
                last_seq,
                settled,
                search_text_full,
                has_first_user_message,
            });
        } else {
            index.invalidate_disk_reconciled();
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
                None,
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

/// 判断本批次已提交事件是否可能影响 SQLite 索引的 FTS / 模型元数据列
/// （`model_id` / `model_override` / `first_user_message` / `search_text`）。
fn batch_affects_indexed_content(
    batch: &[StoredEvent],
    search_text_full: bool,
    has_first_user_message: bool,
) -> bool {
    batch.iter().any(|event| match &event.payload {
        DurableEventPayload::SessionStarted(_)
        | DurableEventPayload::ModelIdChanged { .. }
        | DurableEventPayload::SessionModelConfigured { .. }
        | DurableEventPayload::TranscriptRewritten { .. }
        | DurableEventPayload::SessionForked { .. } => true,
        DurableEventPayload::UserMessage { .. } => !has_first_user_message || !search_text_full,
        DurableEventPayload::AssistantMessage { .. }
        | DurableEventPayload::ToolCallRequested { .. }
        | DurableEventPayload::TurnAbortedContext => !search_text_full,
        _ => false,
    })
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
        Self::with_storage_root(astrcode_dir())
    }

    /// 在指定 AstrCode 数据根目录下创建文件系统会话仓库（使用 `<storage_root>/projects`）。
    pub fn with_storage_root(storage_root: PathBuf) -> Self {
        Self::with_projects_base(storage_root.join("projects"))
    }

    pub(crate) fn with_projects_base(projects_base: PathBuf) -> Self {
        Self::with_projects_base_and_eviction(
            projects_base,
            DEFAULT_MAX_HOT_SESSIONS,
            DEFAULT_HOT_SESSION_IDLE_TTL,
        )
    }

    pub(crate) fn with_projects_base_and_eviction(
        projects_base: PathBuf,
        max_hot_sessions: usize,
        hot_session_idle_ttl: Duration,
    ) -> Self {
        if let Err(e) = std::fs::create_dir_all(&projects_base) {
            tracing::warn!(
                "Failed to create projects dir {}: {e}",
                projects_base.display()
            );
        }
        let index = Arc::new(SessionIndex::new(&projects_base));
        Self {
            projects_base,
            owner: Arc::new(()),
            sessions: RwLock::new(HashMap::new()),
            hot_eviction: HotSessionEviction::new(max_hot_sessions, hot_session_idle_ttl),
            open_lanes: Arc::new(Mutex::new(HashMap::new())),
            cold_summaries: RwLock::new(HashMap::new()),
            index,
            catalog_sync: RwLock::new(CatalogSyncState::default()),
            diagnostics: RepositoryDiagnostics::default(),
        }
    }

    /// 返回当前仓库的运行时诊断快照（内存缓存规模与累计查询/驱逐统计）。
    pub fn diagnostics(&self) -> SessionRepositoryDiagnostics {
        let hot_sessions = self.sessions.read().len();
        let cold_summary_entries = self.cold_summaries.read().len();
        let active_lifecycle_lanes = self.open_lanes.lock().len();
        self.diagnostics
            .snapshot(hot_sessions, cold_summary_entries, active_lifecycle_lanes)
    }

    pub(super) fn next_access_stamp(&self) -> (u64, u64) {
        self.hot_eviction.next_access_stamp()
    }

    /// 按容量上限（LRU）与空闲 TTL 驱逐已落盘且无活跃引用的冷 `SessionMeta`，释放内存与
    /// `.astrcode-session-owner.lock` 文件句柄。
    ///
    /// 锁顺序不变式：调用方不得持有任何 `session_lifecycle_lane` 或 `sessions` 锁；本函数对每个候选
    /// 仅非阻塞 `try_lock` 其 lane，并在 `sessions` 写锁内二次校验 `Arc::strong_count == 1` 与
    /// `is_evictable()` 后再摘除并关闭。
    pub(super) async fn evict_cold_sessions(&self, protect: Option<&SessionId>) {
        let now_ms = self.hot_eviction.elapsed_ms();
        let ttl_ms = self.hot_eviction.idle_ttl_ms();
        let max_hot_sessions = self.hot_eviction.max_sessions();

        let candidates: Vec<(SessionId, bool)> = {
            let sessions = self.sessions.read();
            let over_capacity = sessions.len() > max_hot_sessions;
            let mut expired = Vec::new();
            let mut active = Vec::new();
            for (id, meta) in sessions.iter() {
                if protect.is_some_and(|protected| protected == id) {
                    continue;
                }
                let last_ms = meta.last_accessed_ms.load(Ordering::Relaxed);
                let tick = meta.last_accessed_tick.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last_ms) >= ttl_ms {
                    expired.push((tick, id.clone(), true));
                } else if over_capacity {
                    active.push((tick, id.clone(), false));
                }
            }
            if expired.is_empty() && !over_capacity {
                return;
            }
            expired.sort_unstable_by_key(|(tick, _, _)| *tick);
            active.sort_unstable_by_key(|(tick, _, _)| *tick);
            expired
                .into_iter()
                .chain(active)
                .map(|(_, id, is_expired)| (id, is_expired))
                .collect()
        };

        for (candidate_id, is_expired) in candidates {
            if !is_expired && self.sessions.read().len() <= max_hot_sessions {
                break;
            }
            let lane = self.session_lifecycle_lane(&candidate_id);
            let Ok(_permit) = lane.try_lock() else {
                continue;
            };
            let evicted = {
                let mut sessions = self.sessions.write();
                let still_over_capacity = sessions.len() > max_hot_sessions;
                let should_remove = sessions.get(&candidate_id).is_some_and(|meta| {
                    let still_expired = self
                        .hot_eviction
                        .elapsed_ms()
                        .saturating_sub(meta.last_accessed_ms.load(Ordering::Relaxed))
                        >= ttl_ms;
                    (still_expired || still_over_capacity)
                        && Arc::strong_count(meta) == 1
                        && meta.is_evictable()
                });
                if should_remove {
                    sessions.remove(&candidate_id)
                } else {
                    None
                }
            };
            if let Some(meta) = evicted {
                meta.close_for_removal().await;
                self.diagnostics.record_hot_session_eviction();
                tracing::debug!(
                    session_id = %candidate_id,
                    expired = is_expired,
                    "evicted idle session metadata from hot cache"
                );
            }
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
    ) -> Arc<SessionLifecycleLane> {
        let mut lanes = self.open_lanes.lock();
        if let Some(existing) = lanes.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        let lane = Arc::new(SessionLifecycleLane {
            session_id: session_id.clone(),
            mutex: tokio::sync::Mutex::new(()),
            lanes: Arc::clone(&self.open_lanes),
        });
        lanes.insert(session_id.clone(), Arc::downgrade(&lane));
        lane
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
            let (tick, elapsed_ms) = self.next_access_stamp();
            meta.touch(tick, elapsed_ms);
            return Ok(meta);
        }

        let opened = {
            let lane = self.session_lifecycle_lane(session_id);
            let _permit = lane.lock().await;

            // 拿到 lane 后再查一次:前一个 opener 可能已经完成了插入。
            if let Some(meta) = self.sessions.read().get(session_id).cloned() {
                let (tick, elapsed_ms) = self.next_access_stamp();
                meta.touch(tick, elapsed_ms);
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
            let (tick, elapsed_ms) = self.next_access_stamp();
            let opened = Arc::new(SessionMeta::new(
                dir,
                owner_lease,
                log,
                projection,
                indexed_on_open,
                tick,
                elapsed_ms,
            ));

            self.sessions
                .write()
                .insert(session_id.clone(), Arc::clone(&opened));
            self.cold_summaries.write().remove(session_id);
            opened
        };
        self.evict_cold_sessions(Some(session_id)).await;
        Ok(opened)
    }
}
