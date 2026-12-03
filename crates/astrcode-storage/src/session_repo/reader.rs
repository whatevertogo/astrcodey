//! 读端口实现:[`EventReader`] 与 [`SessionReader`]。

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use astrcode_core::{
    event::StoredEvent,
    types::{Cursor, SessionId, ToolCallId},
};
use astrcode_session_projection::{SessionReadModel, SessionSummary, replay};

use super::{
    FileSystemSessionRepository, corrupt_projection, settled_session, validate_storage_session_id,
};
use crate::{
    EventReader, SessionCatalog, SessionReader, StorageError, event_log::EventLog,
    traits::parse_cursor,
};

/// 冷会话摘要读取的并发上限:每次读取伴随一次 fsync,并发不能无界。
const SUMMARY_READ_CONCURRENCY: usize = 8;

#[async_trait::async_trait]
impl EventReader for FileSystemSessionRepository {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        meta.log.replay_all_at(watermark).await
    }

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let cursor = meta.visibility.snapshot().cursor();
        Ok(Some(cursor))
    }

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        let seq = parse_cursor(cursor)?;
        meta.log.replay_after_at(watermark, seq).await
    }

    async fn replay_from_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        let seq = parse_cursor(cursor)?;
        meta.log
            .replay_after_limited_at(watermark, seq, max_events)
            .await
    }

    async fn replay_from_start_limited(
        &self,
        session_id: &SessionId,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        meta.log
            .replay_from_start_limited_at(watermark, max_events)
            .await
    }

    async fn replay_before_limited(
        &self,
        session_id: &SessionId,
        before: Option<&Cursor>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        let before_seq = before.map(parse_cursor).transpose()?;
        meta.log
            .replay_before_limited_at(watermark, before_seq, max_events)
            .await
    }

    async fn tool_settlements_after(
        &self,
        session_id: &SessionId,
        after_seq: u64,
        call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        if call_ids.is_empty() {
            return Ok(Vec::new());
        }
        let meta = self.get_or_open_meta(session_id).await?;
        let watermark = meta.confirmed_watermark(session_id)?;
        meta.log
            .tool_settlements_after_at(watermark, after_seq, call_ids)
            .await
    }

    async fn replay_events_active_or_recycled(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        match self.replay_events(session_id).await {
            Ok(events) => Ok(events),
            Err(StorageError::NotFound(_)) => {
                self.recycled_events_range(session_id, None, None).await
            },
            Err(error) => Err(error),
        }
    }

    async fn replay_from_active_or_recycled_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        match self
            .replay_from_limited(session_id, cursor, max_events)
            .await
        {
            Ok(events) => Ok(events),
            Err(StorageError::NotFound(_)) => {
                let seq = parse_cursor(cursor)?;
                self.recycled_events_range(session_id, Some(seq), Some(max_events))
                    .await
            },
            Err(error) => Err(error),
        }
    }

    async fn replay_from_start_active_or_recycled_limited(
        &self,
        session_id: &SessionId,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        match self.replay_from_start_limited(session_id, max_events).await {
            Ok(events) => Ok(events),
            Err(StorageError::NotFound(_)) => {
                self.recycled_events_range(session_id, None, Some(max_events))
                    .await
            },
            Err(error) => Err(error),
        }
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        Ok(self
            .list_root_session_locations()
            .await?
            .into_keys()
            .collect())
    }

    async fn list_all_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        Ok(self
            .list_all_session_locations()
            .await?
            .into_keys()
            .collect())
    }
}

#[async_trait::async_trait]
impl SessionReader for FileSystemSessionRepository {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        Ok(meta.visibility.snapshot())
    }

    async fn recycled_session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        let events = self.recycled_events_range(session_id, None, None).await?;
        let model = replay(session_id.clone(), &events).map_err(corrupt_projection)?;
        Ok(Arc::new(model))
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        Ok(self.list_session_catalog().await?.summaries)
    }

    async fn sessions_to_inspect_on_startup(&self) -> Result<Vec<SessionId>, StorageError> {
        let locations = self
            .list_root_session_locations()
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        let outputs = run_bounded_blocking_workers(
            locations,
            SUMMARY_READ_CONCURRENCY,
            "startup session inspection",
            |(id, dir)| {
                let log_path = FileSystemSessionRepository::event_log_path(dir, id);
                Ok(settled_session::read_with_stamp(dir, &log_path, id, None)
                    .is_none()
                    .then(|| id.clone()))
            },
        )
        .await?;
        let mut pending = outputs.into_iter().flatten().collect::<Vec<_>>();
        pending.sort();
        Ok(pending)
    }

    async fn list_session_catalog(&self) -> Result<SessionCatalog, StorageError> {
        let locations = self.list_root_session_locations().await?;
        self.catalog_for_locations(locations).await
    }

    async fn list_all_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        let locations = self.list_all_session_locations().await?;
        Ok(self.catalog_for_locations(locations).await?.summaries)
    }
}

enum ColdSummaryOutcome {
    Hit(SessionSummary),
    Loaded {
        session_id: SessionId,
        dir: PathBuf,
        stamp: Option<settled_session::LogStamp>,
        summary: SessionSummary,
    },
    Missing(SessionId),
    Unsupported(SessionId),
    Corrupt(SessionId),
}

impl FileSystemSessionRepository {
    async fn recycled_events_range(
        &self,
        session_id: &SessionId,
        after_seq: Option<u64>,
        max_events: Option<usize>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        validate_storage_session_id(session_id)?;
        let recycled_dir = self
            .find_recycled_session_dir(session_id)
            .await
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        EventLog::replay_read_only_range(
            Self::event_log_path(&recycled_dir, session_id),
            after_seq,
            max_events,
        )
        .await
    }

    async fn catalog_for_locations(
        &self,
        locations: BTreeMap<SessionId, PathBuf>,
    ) -> Result<SessionCatalog, StorageError> {
        let mut catalog = SessionCatalog {
            summaries: Vec::with_capacity(locations.len()),
            ..SessionCatalog::default()
        };
        let (open_metas, cold_candidates) = {
            let sessions = self.sessions.read();
            let mut open_metas = Vec::new();
            let mut cold_candidates = Vec::with_capacity(locations.len());
            for (session_id, session_dir) in locations {
                match sessions.get(&session_id) {
                    // 已打开的会话直接使用内存中的投影
                    Some(meta) => open_metas.push(Arc::clone(meta)),
                    None => cold_candidates.push((session_id, session_dir)),
                }
            }
            (open_metas, cold_candidates)
        };
        for meta in open_metas {
            catalog
                .summaries
                .push(meta.visibility.snapshot().to_summary());
        }

        if !cold_candidates.is_empty() {
            let cold_inputs = {
                let cache = self.cold_summaries.read();
                cold_candidates
                    .into_iter()
                    .map(|(session_id, session_dir)| {
                        let cached = cache.get(&session_id).and_then(|(dir, stamp, summary)| {
                            (dir == &session_dir).then(|| (stamp.clone(), summary.clone()))
                        });
                        (session_id, session_dir, cached)
                    })
                    .collect::<Vec<_>>()
            };

            let outcomes = run_bounded_blocking_workers(
                cold_inputs,
                SUMMARY_READ_CONCURRENCY,
                "session summary",
                |(session_id, session_dir, cached)| {
                    let log_path =
                        FileSystemSessionRepository::event_log_path(session_dir, session_id);
                    let current_stamp = settled_session::LogStamp::read(&log_path);
                    if let (Some((cached_stamp, summary)), Some(current)) =
                        (cached.as_ref(), current_stamp.as_ref())
                        && cached_stamp == current
                    {
                        return Ok(ColdSummaryOutcome::Hit(summary.clone()));
                    }
                    if let Some((stamp, summary)) = settled_session::read_with_stamp(
                        session_dir,
                        &log_path,
                        session_id,
                        current_stamp.as_ref(),
                    ) {
                        return Ok(ColdSummaryOutcome::Loaded {
                            session_id: session_id.clone(),
                            dir: session_dir.clone(),
                            stamp: Some(stamp),
                            summary,
                        });
                    }
                    // 解码失败(旧格式或损坏的日志)只跳过该会话并告警:列表边界必须隔离
                    // 单会话失败,不能让一个坏日志拖垮整个枚举;直接打开该会话仍按严格解码失败。
                    // IO/durability 错误必须传播:跳过会把未确认的写入伪装成会话不存在。
                    match EventLog::read_summary_with_stamp(&log_path, session_id.clone()) {
                        Ok(Some((stamp, summary))) => Ok(ColdSummaryOutcome::Loaded {
                            session_id: session_id.clone(),
                            dir: session_dir.clone(),
                            stamp,
                            summary,
                        }),
                        Ok(None) => Ok(ColdSummaryOutcome::Missing(session_id.clone())),
                        Err(error @ StorageError::UnsupportedEventFormat { .. }) => {
                            tracing::warn!(
                                %error,
                                "skipping unsupported session event log during listing"
                            );
                            Ok(ColdSummaryOutcome::Unsupported(session_id.clone()))
                        },
                        Err(
                            error @ (StorageError::CorruptLog(_) | StorageError::Serialization(_)),
                        ) => {
                            tracing::warn!(
                                %error,
                                "skipping corrupt session event log during listing"
                            );
                            Ok(ColdSummaryOutcome::Corrupt(session_id.clone()))
                        },
                        Err(error) => Err(error),
                    }
                },
            )
            .await?;

            let mut cache = self.cold_summaries.write();
            for outcome in outcomes {
                match outcome {
                    ColdSummaryOutcome::Hit(summary) => catalog.summaries.push(summary),
                    ColdSummaryOutcome::Loaded {
                        session_id,
                        dir,
                        stamp,
                        summary,
                    } => {
                        if let Some(stamp) = stamp {
                            cache.insert(session_id, (dir, stamp, summary.clone()));
                        } else {
                            cache.remove(&session_id);
                        }
                        catalog.summaries.push(summary);
                    },
                    ColdSummaryOutcome::Missing(session_id) => {
                        cache.remove(&session_id);
                    },
                    ColdSummaryOutcome::Unsupported(session_id) => {
                        cache.remove(&session_id);
                        catalog.unsupported_log_count += 1;
                    },
                    ColdSummaryOutcome::Corrupt(session_id) => {
                        cache.remove(&session_id);
                        catalog.corrupt_log_count += 1;
                    },
                }
            }
        }

        catalog
            .summaries
            .sort_by(|left, right| left.session_id.cmp(&right.session_id));
        Ok(catalog)
    }
}

/// 在至多 `worker_limit` 个并发阻塞 worker 上执行无序批处理工作，保持冷读取并发受控。
async fn run_bounded_blocking_workers<I, O, F>(
    items: Vec<I>,
    worker_limit: usize,
    noun: &'static str,
    work: F,
) -> Result<Vec<O>, StorageError>
where
    I: Send + Sync + 'static,
    O: Send + 'static,
    F: Fn(&I) -> Result<O, StorageError> + Send + Sync + 'static,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }

    let total = items.len();
    let worker_count = total.min(worker_limit.max(1));
    let items = Arc::new(items);
    let next_index = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicBool::new(false));
    let work = Arc::new(work);
    let mut workers = tokio::task::JoinSet::new();

    for _ in 0..worker_count {
        let items = Arc::clone(&items);
        let next_index = Arc::clone(&next_index);
        let aborted = Arc::clone(&aborted);
        let work = Arc::clone(&work);
        workers.spawn_blocking(move || {
            let mut local = Vec::new();
            while !aborted.load(Ordering::Relaxed) {
                let index = next_index.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                match work(item) {
                    Ok(output) => local.push(output),
                    Err(error) => {
                        aborted.store(true, Ordering::Relaxed);
                        return Err(error);
                    },
                }
            }
            Ok(local)
        });
    }

    let mut outputs = Vec::with_capacity(total);
    while let Some(joined) = workers.join_next().await {
        let batch = joined.map_err(|error| {
            StorageError::Io(std::io::Error::other(format!(
                "{noun} blocking task failed: {error}"
            )))
        })??;
        outputs.extend(batch);
    }
    Ok(outputs)
}
