//! 读端口实现:[`EventReader`] 与 [`SessionReader`]。

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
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
    ColdSummaryEntry, FileSystemSessionRepository, SessionMeta, corrupt_projection,
    dir_scan::{find_session_dir_blocking, is_subagent_dir},
    log_stamp::LogStamp,
    session_index::{ColdQueryPlan, FastColdQueryOutcome, IndexedSessionUpsert},
    validate_storage_session_id,
};
use crate::{
    EventReader, SessionCatalog, SessionQuery, SessionReader, StorageError,
    durable_write::spawn_blocking_storage, event_log::EventLog, traits::parse_cursor,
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
        match EventReader::replay_from_start_limited(self, session_id, max_events).await {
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
        if locations.is_empty() {
            return Ok(Vec::new());
        }
        let index = Arc::clone(&self.index);
        let indexed = Arc::new(
            spawn_blocking_storage("session index read", move || {
                Ok(index.load_active_entries(true))
            })
            .await?,
        );
        let outputs = run_bounded_blocking_workers(
            locations,
            SUMMARY_READ_CONCURRENCY,
            "startup session inspection",
            move |(id, dir)| {
                let Some(entry) = indexed.get(id) else {
                    return Ok(Some(id.clone()));
                };
                if !entry.settled || entry.session_dir != *dir {
                    return Ok(Some(id.clone()));
                }
                let log_path = FileSystemSessionRepository::event_log_path(dir, id);
                Ok((LogStamp::read(&log_path).as_ref() != Some(&entry.stamp)).then(|| id.clone()))
            },
        )
        .await?;
        let mut pending = outputs.into_iter().flatten().collect::<Vec<_>>();
        pending.sort();
        Ok(pending)
    }

    async fn list_session_catalog(&self) -> Result<SessionCatalog, StorageError> {
        let locations = self.list_root_session_locations().await?;
        self.catalog_for_locations(&locations, true).await
    }

    async fn list_all_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        let locations = self.list_all_session_locations().await?;
        Ok(self
            .catalog_for_locations(&locations, false)
            .await?
            .summaries)
    }

    async fn query_session_catalog(
        &self,
        query: &SessionQuery,
    ) -> Result<SessionCatalog, StorageError> {
        let root_only = !query.includes_subagents();

        // 稳态快速路径：完成一次全量磁盘对账后，直接由 SQLite + FTS5
        // 执行分页/检索并叠加内存热会话， 避免每次查询都遍历全部项目目录并逐个打开冷
        // `.jsonl` 文件读取 `LogStamp`。
        let synced = self.catalog_sync.read().synced_diagnostics(root_only);
        if let Some((expected_gen, unsupported_log_count, corrupt_log_count)) = synced {
            let open_metas: Vec<Arc<SessionMeta>> = self
                .sessions
                .read()
                .values()
                .filter(|meta| !root_only || !is_subagent_dir(&meta.dir, &self.projects_base))
                .cloned()
                .collect();
            let (exclude_ids, hot_matches) =
                collect_hot_matches(&open_metas, query, &self.projects_base);
            let push_offset_to_sql = hot_matches.is_empty();
            let (fetch_limit, sql_offset) = if push_offset_to_sql {
                (query.limit, query.offset)
            } else {
                (cold_fetch_limit(query), 0)
            };
            let index = Arc::clone(&self.index);
            let query_for_fast = query.clone();
            let exclude_for_fast = exclude_ids.clone();
            let outcome = spawn_blocking_storage("session index fast query", move || {
                Ok(index.query_cold_summaries_if_current(
                    expected_gen,
                    &query_for_fast,
                    &exclude_for_fast,
                    fetch_limit,
                    sql_offset,
                ))
            })
            .await?;

            if let FastColdQueryOutcome::Hit(cold_result) = outcome {
                self.diagnostics.record_catalog_fast_path_hit();
                return Ok(finalize_cold_query(
                    query,
                    cold_result,
                    hot_matches,
                    push_offset_to_sql,
                    unsupported_log_count,
                    corrupt_log_count,
                ));
            }
        }

        self.diagnostics.record_catalog_reconcile_run();

        let locations = if root_only {
            self.list_root_session_locations().await?
        } else {
            self.list_all_session_locations().await?
        };
        let reconciled = self.reconcile_locations(&locations, root_only).await?;
        let unsupported_log_count = reconciled.unsupported_log_count;
        let corrupt_log_count = reconciled.corrupt_log_count;
        let has_text_search = query
            .text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());

        if let Some(synced_gen) = reconciled.synced_generation
            && !has_text_search
        {
            self.catalog_sync.write().record_synced(
                root_only,
                synced_gen,
                unsupported_log_count,
                corrupt_log_count,
            );
            return Ok(filter_reconciled_catalog(
                reconciled,
                &locations,
                query,
                &self.projects_base,
            ));
        }

        let valid_active_ids: HashSet<SessionId> = reconciled
            .summaries
            .iter()
            .map(|summary| summary.session_id.clone())
            .collect();

        // 热会话可能包含尚未 sync 落盘的缓冲追加事件，统一用内存完整读模型快照叠加过滤。
        let open_metas: Vec<Arc<SessionMeta>> = {
            let sessions = self.sessions.read();
            valid_active_ids
                .iter()
                .filter_map(|id| sessions.get(id).cloned())
                .collect()
        };
        let (exclude_ids, hot_matches) =
            collect_hot_matches(&open_metas, query, &self.projects_base);
        let push_offset_to_sql = hot_matches.is_empty();
        let (fetch_limit, sql_offset) = if push_offset_to_sql {
            (query.limit, query.offset)
        } else {
            (cold_fetch_limit(query), 0)
        };

        if let Some(synced_gen) = reconciled.synced_generation {
            let index = Arc::clone(&self.index);
            let query_for_fast = query.clone();
            let exclude_for_fast = exclude_ids.clone();
            let outcome = spawn_blocking_storage("session index query", move || {
                Ok(index.query_cold_summaries_if_current(
                    synced_gen,
                    &query_for_fast,
                    &exclude_for_fast,
                    fetch_limit,
                    sql_offset,
                ))
            })
            .await?;
            if let FastColdQueryOutcome::Hit(cold_result) = outcome {
                self.catalog_sync.write().record_synced(
                    root_only,
                    cold_result.generation,
                    unsupported_log_count,
                    corrupt_log_count,
                );
                return Ok(finalize_cold_query(
                    query,
                    cold_result,
                    hot_matches,
                    push_offset_to_sql,
                    unsupported_log_count,
                    corrupt_log_count,
                ));
            }
        }

        let cold_ids = valid_active_ids
            .iter()
            .filter(|id| !exclude_ids.contains(*id))
            .cloned()
            .collect::<Vec<_>>();

        let index = Arc::clone(&self.index);
        let query_for_plan = query.clone();
        let exclude_for_plan = exclude_ids.clone();
        let plan = spawn_blocking_storage("session index query", move || {
            Ok(index.reconcile_or_query_cold_summaries(
                &valid_active_ids,
                &cold_ids,
                root_only,
                &query_for_plan,
                &exclude_for_plan,
                fetch_limit,
                sql_offset,
            ))
        })
        .await?;

        let cold_result = match plan {
            Some(ColdQueryPlan::Ready(result)) => Some(result),
            Some(ColdQueryPlan::NeedsBackfill {
                missing: missing_cold_ids,
                generation: expected_gen,
            }) => {
                // 典型触发：热缓存命中期间外部清理/损坏了索引文件，按需从 JSONL 补齐缺失行。
                let missing_inputs = missing_cold_ids
                    .into_iter()
                    .filter_map(|id| locations.get(&id).cloned().map(|dir| (id, dir)))
                    .collect::<Vec<_>>();
                let upserts = run_bounded_blocking_workers(
                    missing_inputs,
                    SUMMARY_READ_CONCURRENCY,
                    "session index backfill",
                    |(session_id, session_dir)| {
                        let log_path =
                            FileSystemSessionRepository::event_log_path(session_dir, session_id);
                        match EventLog::read_summary_with_stamp(&log_path, session_id.clone()) {
                            Ok(Some((Some(stamp), summary, search_text))) => {
                                Ok(Some(IndexedSessionUpsert {
                                    session_dir: session_dir.clone(),
                                    settled: false,
                                    stamp,
                                    summary,
                                    search_text,
                                }))
                            },
                            Ok(_)
                            | Err(
                                StorageError::UnsupportedEventFormat { .. }
                                | StorageError::CorruptLog(_)
                                | StorageError::Serialization(_),
                            ) => Ok(None),
                            Err(error) => Err(error),
                        }
                    },
                )
                .await?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                let index = Arc::clone(&self.index);
                let query_for_retry = query.clone();
                spawn_blocking_storage("session index backfill query", move || {
                    Ok(index.upsert_and_query_cold_summaries(
                        expected_gen,
                        &upserts,
                        &query_for_retry,
                        &exclude_ids,
                        fetch_limit,
                        sql_offset,
                    ))
                })
                .await?
            },
            None => None,
        };

        let Some(cold_result) = cold_result else {
            return Ok(filter_reconciled_catalog(
                reconciled,
                &locations,
                query,
                &self.projects_base,
            ));
        };
        self.catalog_sync.write().record_synced(
            root_only,
            cold_result.generation,
            unsupported_log_count,
            corrupt_log_count,
        );
        Ok(finalize_cold_query(
            query,
            cold_result,
            hot_matches,
            push_offset_to_sql,
            unsupported_log_count,
            corrupt_log_count,
        ))
    }
}

struct ReconciledCatalog {
    summaries: Vec<Arc<SessionSummary>>,
    unsupported_log_count: u32,
    corrupt_log_count: u32,
    synced_generation: Option<u64>,
}

impl ReconciledCatalog {
    fn into_catalog(self) -> SessionCatalog {
        let mut summaries: Vec<SessionSummary> = self
            .summaries
            .into_iter()
            .map(Arc::unwrap_or_clone)
            .collect();
        summaries.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        let total_count = summaries.len();
        SessionCatalog {
            summaries,
            total_count,
            has_more: false,
            unsupported_log_count: self.unsupported_log_count,
            corrupt_log_count: self.corrupt_log_count,
        }
    }
}

enum ColdSummaryOutcome {
    Hit(Arc<SessionSummary>),
    Indexed {
        session_id: SessionId,
        dir: PathBuf,
        stamp: LogStamp,
        summary: Arc<SessionSummary>,
    },
    Scanned {
        session_id: SessionId,
        dir: PathBuf,
        stamp: Option<LogStamp>,
        summary: Arc<SessionSummary>,
        search_text: String,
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
        locations: &BTreeMap<SessionId, PathBuf>,
        root_only: bool,
    ) -> Result<SessionCatalog, StorageError> {
        let reconciled = self.reconcile_locations(locations, root_only).await?;
        if let Some(synced_gen) = reconciled.synced_generation {
            self.catalog_sync.write().record_synced(
                root_only,
                synced_gen,
                reconciled.unsupported_log_count,
                reconciled.corrupt_log_count,
            );
        }
        Ok(reconciled.into_catalog())
    }

    async fn reconcile_locations(
        &self,
        locations: &BTreeMap<SessionId, PathBuf>,
        root_only: bool,
    ) -> Result<ReconciledCatalog, StorageError> {
        let mut catalog = ReconciledCatalog {
            summaries: Vec::with_capacity(locations.len()),
            unsupported_log_count: 0,
            corrupt_log_count: 0,
            synced_generation: None,
        };
        let (open_metas, cold_candidates) = {
            let sessions = self.sessions.read();
            let mut open_metas = Vec::new();
            let mut cold_candidates = Vec::with_capacity(locations.len());
            for (session_id, session_dir) in locations {
                match sessions.get(session_id) {
                    // 已打开的会话直接使用内存中的投影
                    Some(meta) => open_metas.push((session_id.clone(), Arc::clone(meta))),
                    None => cold_candidates.push((session_id.clone(), session_dir.clone())),
                }
            }
            (open_metas, cold_candidates)
        };
        let mut open_meta_dirs = Vec::with_capacity(open_metas.len());
        for (session_id, meta) in open_metas {
            open_meta_dirs.push((session_id, meta.dir.clone()));
            catalog
                .summaries
                .push(Arc::new(meta.visibility.snapshot().to_summary()));
        }

        if !cold_candidates.is_empty() {
            let (cold_inputs, has_memory_miss) = {
                let cache = self.cold_summaries.read();
                let mut has_miss = false;
                let inputs = cold_candidates
                    .into_iter()
                    .map(|(session_id, session_dir)| {
                        let cached = cache.get(&session_id).and_then(|entry| {
                            (entry.dir == session_dir)
                                .then(|| (entry.stamp.clone(), Arc::clone(&entry.summary)))
                        });
                        if cached.is_none() {
                            has_miss = true;
                        }
                        (session_id, session_dir, cached)
                    })
                    .collect::<Vec<_>>();
                (inputs, has_miss)
            };

            let mut needs_full_reconcile = !root_only && self.index.needs_disk_reconcile();
            let (indexed_map, indexed_gen) = if has_memory_miss || needs_full_reconcile {
                let index = Arc::clone(&self.index);
                match spawn_blocking_storage("session index read", move || {
                    Ok(index.load_active_entries_with_generation(root_only))
                })
                .await?
                {
                    Some((entries, generation)) => (Arc::new(entries), Some(generation)),
                    None => (Arc::new(HashMap::new()), None),
                }
            } else {
                (Arc::new(HashMap::new()), None)
            };
            // `load_active_entries` 首次打开或重建 SQLite 时可能发现 `disk_reconciled =
            // 0`，需重读状态。
            needs_full_reconcile = !root_only && self.index.needs_disk_reconcile();

            let indexed_for_workers = Arc::clone(&indexed_map);
            let outcomes = run_bounded_blocking_workers(
                cold_inputs,
                SUMMARY_READ_CONCURRENCY,
                "session summary",
                move |(session_id, session_dir, cached)| {
                    let log_path =
                        FileSystemSessionRepository::event_log_path(session_dir, session_id);
                    let indexed_entry = indexed_for_workers
                        .get(session_id)
                        .filter(|entry| entry.session_dir == *session_dir);
                    if (cached.is_some() || indexed_entry.is_some())
                        && let Some(current) = LogStamp::read(&log_path)
                    {
                        let indexed_matches =
                            indexed_entry.is_some_and(|entry| entry.stamp == current);
                        if let Some((cached_stamp, summary)) = cached.as_ref()
                            && cached_stamp == &current
                            && (!needs_full_reconcile || indexed_matches)
                        {
                            return Ok(ColdSummaryOutcome::Hit(Arc::clone(summary)));
                        }
                        if let Some(entry) = indexed_entry
                            && entry.stamp == current
                        {
                            return Ok(ColdSummaryOutcome::Indexed {
                                session_id: session_id.clone(),
                                dir: session_dir.clone(),
                                stamp: entry.stamp.clone(),
                                summary: Arc::new(entry.summary.clone()),
                            });
                        }
                    }
                    // 解码失败(旧格式或损坏的日志)只跳过该会话并告警:列表边界必须隔离
                    // 单会话失败,不能让一个坏日志拖垮整个枚举;直接打开该会话仍按严格解码失败。
                    // IO/durability 错误必须传播:跳过会把未确认的写入伪装成会话不存在。
                    match EventLog::read_summary_with_stamp(&log_path, session_id.clone()) {
                        Ok(Some((stamp, summary, search_text))) => {
                            Ok(ColdSummaryOutcome::Scanned {
                                session_id: session_id.clone(),
                                dir: session_dir.clone(),
                                stamp,
                                summary: Arc::new(summary),
                                search_text,
                            })
                        },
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

            let mut to_upsert = Vec::new();
            let mut to_prune = if has_memory_miss || needs_full_reconcile {
                indexed_map
                    .keys()
                    .filter(|id| !locations.contains_key(*id))
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let mut has_unindexed_disk_dir = needs_full_reconcile
                && open_meta_dirs.iter().any(|(session_id, dir)| {
                    !indexed_map
                        .get(session_id)
                        .is_some_and(|entry| entry.session_dir == *dir)
                });

            let mut any_unstamped = false;
            let mut all_hits_indexed = true;
            {
                let mut cache = self.cold_summaries.write();
                for outcome in outcomes {
                    match outcome {
                        ColdSummaryOutcome::Hit(summary) => {
                            if !indexed_map.contains_key(&summary.session_id) {
                                all_hits_indexed = false;
                            }
                            catalog.summaries.push(summary);
                        },
                        ColdSummaryOutcome::Indexed {
                            session_id,
                            dir,
                            stamp,
                            summary,
                        } => {
                            cache.insert(
                                session_id,
                                ColdSummaryEntry {
                                    dir,
                                    stamp,
                                    summary: Arc::clone(&summary),
                                },
                            );
                            catalog.summaries.push(summary);
                        },
                        ColdSummaryOutcome::Scanned {
                            session_id,
                            dir,
                            stamp,
                            summary,
                            search_text,
                        } => {
                            if let Some(stamp) = stamp {
                                cache.insert(
                                    session_id,
                                    ColdSummaryEntry {
                                        dir: dir.clone(),
                                        stamp: stamp.clone(),
                                        summary: Arc::clone(&summary),
                                    },
                                );
                                to_upsert.push(IndexedSessionUpsert {
                                    session_dir: dir,
                                    settled: false,
                                    stamp,
                                    summary: (*summary).clone(),
                                    search_text,
                                });
                            } else {
                                any_unstamped = true;
                                cache.remove(&session_id);
                                has_unindexed_disk_dir = true;
                            }
                            catalog.summaries.push(summary);
                        },
                        ColdSummaryOutcome::Missing(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                            has_unindexed_disk_dir = true;
                        },
                        ColdSummaryOutcome::Unsupported(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                            catalog.unsupported_log_count += 1;
                            has_unindexed_disk_dir = true;
                        },
                        ColdSummaryOutcome::Corrupt(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                            catalog.corrupt_log_count += 1;
                            has_unindexed_disk_dir = true;
                        },
                    }
                }
            }

            let all_open_indexed = open_meta_dirs.iter().all(|(id, dir)| {
                indexed_map
                    .get(id)
                    .is_some_and(|entry| entry.session_dir == *dir)
            });
            let disk_reconciled = if has_unindexed_disk_dir {
                Some(false)
            } else if needs_full_reconcile {
                Some(true)
            } else {
                None
            };
            let synced_gen =
                if !to_upsert.is_empty() || !to_prune.is_empty() || disk_reconciled.is_some() {
                    let index = Arc::clone(&self.index);
                    spawn_blocking_storage("session index sync", move || {
                        Ok(index.sync_reconciled_batch(
                            indexed_gen,
                            &to_upsert,
                            &to_prune,
                            disk_reconciled,
                        ))
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    indexed_gen
                };
            if all_open_indexed && all_hits_indexed && !any_unstamped {
                catalog.synced_generation = synced_gen;
            }
        }

        Ok(catalog)
    }
}

fn collect_hot_matches(
    open_metas: &[Arc<SessionMeta>],
    query: &SessionQuery,
    projects_base: &Path,
) -> (HashSet<SessionId>, Vec<SessionSummary>) {
    let mut exclude_ids = HashSet::with_capacity(open_metas.len());
    let mut hot_matches = Vec::new();
    for meta in open_metas {
        let model = meta.visibility.snapshot();
        let summary = model.to_summary();
        exclude_ids.insert(summary.session_id.clone());
        if query.matches_read_model(&summary, &model, !is_subagent_dir(&meta.dir, projects_base)) {
            hot_matches.push(summary);
        }
    }
    (exclude_ids, hot_matches)
}

fn cold_fetch_limit(query: &SessionQuery) -> Option<usize> {
    query.limit.map(|limit| {
        if limit == 0 {
            0
        } else {
            limit.saturating_add(query.offset)
        }
    })
}

fn finalize_cold_query(
    query: &SessionQuery,
    cold_result: super::session_index::ColdQueryResult,
    hot_matches: Vec<SessionSummary>,
    offset_applied_in_sql: bool,
    unsupported_log_count: u32,
    corrupt_log_count: u32,
) -> SessionCatalog {
    if offset_applied_in_sql {
        let summaries = cold_result.summaries;
        let has_more = query.offset.saturating_add(summaries.len()) < cold_result.total_count;
        return SessionCatalog {
            summaries,
            total_count: cold_result.total_count,
            has_more,
            unsupported_log_count,
            corrupt_log_count,
        };
    }
    let total_count = cold_result.total_count.saturating_add(hot_matches.len());
    let mut merged = cold_result.summaries;
    if query.limit != Some(0) {
        merged.extend(hot_matches);
    }
    query.paginate_catalog(
        merged,
        total_count,
        unsupported_log_count,
        corrupt_log_count,
    )
}

fn filter_reconciled_catalog(
    reconciled: ReconciledCatalog,
    locations: &BTreeMap<SessionId, PathBuf>,
    query: &SessionQuery,
    projects_base: &Path,
) -> SessionCatalog {
    let filtered: Vec<SessionSummary> = reconciled
        .summaries
        .into_iter()
        .filter(|summary| {
            let is_root = locations
                .get(&summary.session_id)
                .map(|dir| !is_subagent_dir(dir, projects_base))
                .unwrap_or_else(|| summary.parent_session_id.is_none());
            query.matches_summary(summary, is_root)
        })
        .map(Arc::unwrap_or_clone)
        .collect();
    let total_count = filtered.len();
    query.paginate_catalog(
        filtered,
        total_count,
        reconciled.unsupported_log_count,
        reconciled.corrupt_log_count,
    )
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

/// 从指定 AstrCode 数据根目录以纯只读方式重放单个会话的完整事件流。
///
/// 不创建目录、不打开 SQLite 索引、不获取跨进程 `SessionOwnerLease`，适合外部评测或审计
/// 进程读取运行中 server 或已完成容器写出的会话事件日志。
pub async fn replay_session_events_read_only(
    storage_root: &Path,
    session_id: &SessionId,
) -> Result<Vec<StoredEvent>, StorageError> {
    validate_storage_session_id(session_id)?;
    let projects_base = storage_root.join("projects");
    let session_id = session_id.clone();
    spawn_blocking_storage("read-only session replay", move || {
        let session_dir = find_session_dir_blocking(&projects_base, &session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        let log_path = FileSystemSessionRepository::event_log_path(&session_dir, &session_id);
        EventLog::replay_read_only_unlocked_blocking(&log_path)
    })
    .await
}
