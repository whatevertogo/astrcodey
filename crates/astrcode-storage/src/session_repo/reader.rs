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
    tokenizer::{candidate_token_set, tokenize_query},
    types::{Cursor, SessionId, ToolCallId, utf8_prefix},
};
use astrcode_session_projection::{SessionReadModel, SessionSummary, replay};

use super::{
    FileSystemSessionRepository, SessionMeta, corrupt_projection,
    dir_scan::{find_session_dir_blocking, is_subagent_dir},
    log_stamp::LogStamp,
    session_index::{
        ColdQueryPlan, FastColdQueryOutcome, IndexedMessageRow, IndexedSessionUpsert,
        extract_indexed_message,
    },
    validate_storage_session_id,
};
use crate::{
    EventReader, SessionCatalog, SessionMessageContextEntry, SessionMessageHit,
    SessionMessageQuery, SessionMessageRole, SessionQuery, SessionReader, StorageError,
    durable_write::spawn_blocking_storage, event_log::EventLog, traits::parse_cursor,
};

/// 冷会话摘要读取的并发上限:每次读取伴随一次 fsync,并发不能无界。
const SUMMARY_READ_CONCURRENCY: usize = 8;
/// SQLite 索引完全不可用时，降级 JSONL 扫描最多检查最近更新的会话数。
const FALLBACK_MESSAGE_SCAN_SESSIONS: usize = 50;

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
            let fetch_limit = cold_fetch_limit(query);
            let index = Arc::clone(&self.index);
            let query_for_fast = query.clone();
            let exclude_for_fast = exclude_ids.clone();
            let outcome = spawn_blocking_storage("session index fast query", move || {
                Ok(index.query_cold_summaries_if_current(
                    expected_gen,
                    &query_for_fast,
                    &exclude_for_fast,
                    fetch_limit,
                ))
            })
            .await?;

            if let FastColdQueryOutcome::Hit(cold_result) = outcome {
                let total_count = cold_result.total_count.saturating_add(hot_matches.len());
                let mut merged = cold_result.summaries;
                if query.limit != Some(0) {
                    merged.extend(hot_matches);
                }
                return Ok(query.paginate_catalog(
                    merged,
                    total_count,
                    unsupported_log_count,
                    corrupt_log_count,
                ));
            }
        }

        #[cfg(test)]
        self.catalog_reconcile_runs.fetch_add(1, Ordering::Relaxed);

        let locations = if root_only {
            self.list_root_session_locations().await?
        } else {
            self.list_all_session_locations().await?
        };
        let reconciled = self.reconcile_locations(&locations, root_only).await?;
        let unsupported_log_count = reconciled.unsupported_log_count;
        let corrupt_log_count = reconciled.corrupt_log_count;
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

        let cold_ids = valid_active_ids
            .iter()
            .filter(|id| !exclude_ids.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        let fetch_limit = cold_fetch_limit(query);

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
                            Ok(Some((Some(stamp), summary, search_text, max_seq, messages))) => {
                                Ok(Some(IndexedSessionUpsert {
                                    session_dir: session_dir.clone(),
                                    settled: false,
                                    stamp,
                                    summary,
                                    search_text,
                                    messages: Some((max_seq, messages)),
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
                    ))
                })
                .await?
            },
            None => None,
        };

        let Some(cold_result) = cold_result else {
            return Ok(fallback_filter_catalog(
                reconciled.into_catalog(),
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
        let total_count = cold_result.total_count.saturating_add(hot_matches.len());
        let mut merged = cold_result.summaries;
        if query.limit != Some(0) {
            merged.extend(hot_matches);
        }
        Ok(query.paginate_catalog(
            merged,
            total_count,
            unsupported_log_count,
            corrupt_log_count,
        ))
    }

    async fn search_messages(
        &self,
        query: &SessionMessageQuery,
    ) -> Result<Vec<SessionMessageHit>, StorageError> {
        let q_tokens = tokenize_query(&query.query);
        if q_tokens.is_empty() {
            return Ok(Vec::new());
        }
        let limit = query.effective_limit();

        // 1. Probe SQLite first so any schema upgrade or on-disk corruption triggers recreation
        //    and bumps `index.generation()` BEFORE we compare against `catalog_sync`.
        let index_for_probe = Arc::clone(&self.index);
        let initial_lagging = spawn_blocking_storage("probe session message index", move || {
            Ok(index_for_probe.sessions_needing_message_backfill())
        })
        .await?;

        // 2. Ensure cold sessions on disk are reconciled into SQLite whenever unsynced or after a
        //    corruption/schema rebuild bumped `generation`.
        let needs_reconcile = match self.catalog_sync.read().synced_diagnostics(false) {
            Some((synced_gen, _, _)) => synced_gen != self.index.generation(),
            None => true,
        };
        if needs_reconcile {
            let locations = self.list_all_session_locations().await?;
            let reconciled = self.reconcile_locations(&locations, false).await?;
            let open_metas: Vec<Arc<SessionMeta>> =
                self.sessions.read().values().cloned().collect();
            for meta in open_metas {
                *meta.last_indexed_state.lock() = None;
                meta.record_index_if_clean(&self.index, None, None).await;
            }
            self.catalog_sync.write().record_synced(
                false,
                self.index.generation(),
                reconciled.unsupported_log_count,
                reconciled.corrupt_log_count,
            );
        }

        // 3. Incrementally top up any indexed active session whose `indexed_msg_seq` lags behind
        //    its `latest_cursor` (e.g. cold open right after schema rebuild).
        let lagging = if needs_reconcile {
            let index_for_check = Arc::clone(&self.index);
            spawn_blocking_storage("check message backfill", move || {
                Ok(index_for_check.sessions_needing_message_backfill())
            })
            .await?
        } else {
            initial_lagging
        };
        if let Some(lagging) = lagging
            && !lagging.is_empty()
        {
            let backfills = run_bounded_blocking_workers(
                lagging,
                SUMMARY_READ_CONCURRENCY,
                "session message backfill",
                |(sid, dir, after_seq)| {
                    let log_path = FileSystemSessionRepository::event_log_path(dir, sid);
                    match EventLog::read_messages_after_blocking(&log_path, *after_seq) {
                        Ok((through_seq, rows)) => Ok(Some((sid.clone(), through_seq, rows))),
                        Err(_) => Ok(None),
                    }
                },
            )
            .await?;
            let index_for_fill = Arc::clone(&self.index);
            let _ = spawn_blocking_storage("append backfilled messages", move || {
                for (sid, through_seq, rows) in backfills.into_iter().flatten() {
                    let _ = index_for_fill.append_session_messages(&sid, through_seq, &rows);
                }
                Ok(())
            })
            .await;
        }

        // 3. Identify open hot sessions that may hold unsynced buffered events beyond SQLite.
        let mut unsynced_hot: Vec<Arc<SessionMeta>> = Vec::new();
        let mut exclude_hot_ids: HashSet<SessionId> = HashSet::new();
        {
            let sessions = self.sessions.read();
            for (sid, meta) in sessions.iter() {
                let last_seq = meta.visibility.snapshot().stats.last_seq;
                let synced_seq = meta.last_indexed_state.lock().map(|(seq, _)| seq);
                if synced_seq != Some(last_seq) {
                    exclude_hot_ids.insert(sid.clone());
                    unsynced_hot.push(Arc::clone(meta));
                }
            }
        }

        // 4. Primary SQLite FTS5 BM25 query.
        let index_for_query = Arc::clone(&self.index);
        let query_clone = query.clone();
        let exclude_clone = exclude_hot_ids.clone();
        let sqlite_hits = spawn_blocking_storage("session message fts5 search", move || {
            Ok(index_for_query.search_messages(&query_clone, &exclude_clone))
        })
        .await?;

        if let Some(mut hits) = sqlite_hits {
            // Overlay any unsynced open hot sessions so freshly appended messages are visible.
            for meta in unsynced_hot {
                let model = meta.visibility.snapshot();
                let summary = model.to_summary();
                if !session_matches_message_filters(&summary, query) {
                    continue;
                }
                let Ok(watermark) = meta.confirmed_watermark(&summary.session_id) else {
                    continue;
                };
                if let Ok(events) = meta.log.replay_all_at(watermark).await {
                    let rows: Vec<IndexedMessageRow> =
                        events.iter().filter_map(extract_indexed_message).collect();
                    hits.extend(scan_message_rows_in_memory(&summary, &rows, query));
                }
            }
            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| b.timestamp.cmp(&a.timestamp))
                    .then_with(|| b.seq.cmp(&a.seq))
            });
            hits.truncate(limit);
            return Ok(hits);
        }

        // 5. Degraded fallback when SQLite is completely unavailable: bounded JSONL scan over the
        //    most recently updated matching sessions.
        let locations = self.list_all_session_locations().await?;
        let mut catalog = self.catalog_for_locations(&locations, false).await?;
        catalog
            .summaries
            .retain(|s| session_matches_message_filters(s, query));
        catalog.summaries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        catalog.summaries.truncate(FALLBACK_MESSAGE_SCAN_SESSIONS);

        let mut fallback_hits = Vec::new();
        for summary in catalog.summaries {
            let Some(dir) = locations.get(&summary.session_id) else {
                continue;
            };
            let log_path = Self::event_log_path(dir, &summary.session_id);
            let rows = spawn_blocking_storage("fallback message scan", move || {
                match EventLog::read_messages_after_blocking(&log_path, 0) {
                    Ok((_, rows)) => Ok(rows),
                    Err(_) => Ok(Vec::new()),
                }
            })
            .await?;
            fallback_hits.extend(scan_message_rows_in_memory(&summary, &rows, query));
        }
        fallback_hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.timestamp.cmp(&a.timestamp))
                .then_with(|| b.seq.cmp(&a.seq))
        });
        fallback_hits.truncate(limit);
        Ok(fallback_hits)
    }
}

fn session_matches_message_filters(summary: &SessionSummary, query: &SessionMessageQuery) -> bool {
    if !query
        .source_extension
        .matches(summary.source_extension.as_deref())
    {
        return false;
    }
    if let Some(ref wd) = query.working_dir
        && summary.working_dir != *wd
    {
        return false;
    }
    if let Some(ref ids) = query.session_ids
        && !ids.iter().any(|id| id == &summary.session_id)
    {
        return false;
    }
    true
}

fn scan_message_rows_in_memory(
    summary: &SessionSummary,
    rows: &[IndexedMessageRow],
    query: &SessionMessageQuery,
) -> Vec<SessionMessageHit> {
    let q_tokens = tokenize_query(&query.query);
    if q_tokens.is_empty() {
        return Vec::new();
    }
    let ctx_win = query.effective_context_window();
    let role_filter: Option<HashSet<SessionMessageRole>> =
        query.roles.as_ref().map(|r| r.iter().copied().collect());
    let mut hits = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(ref roles) = role_filter
            && !roles.contains(&row.role)
        {
            continue;
        }
        if let Some(ref from) = query.time_from
            && row.timestamp.as_str() < from.as_str()
        {
            continue;
        }
        if let Some(ref to) = query.time_to
            && row.timestamp.as_str() > to.as_str()
        {
            continue;
        }
        let doc_tokens = candidate_token_set(&row.text_preview, None, q_tokens.column);
        let matched = q_tokens
            .tokens
            .iter()
            .filter(|t| doc_tokens.contains(*t))
            .count();
        if matched == 0 {
            continue;
        }
        let score = matched as f64 / q_tokens.tokens.len().max(1) as f64;
        let mut context = Vec::new();
        if ctx_win > 0 {
            if let Some(prev) = idx.checked_sub(1).and_then(|i| rows.get(i)) {
                context.push(SessionMessageContextEntry {
                    seq: prev.seq,
                    message_id: prev.message_id.clone(),
                    role: prev.role,
                    timestamp: prev.timestamp.clone(),
                    text_preview: utf8_prefix(&prev.text_preview, 512).to_owned(),
                });
            }
            if let Some(next) = rows.get(idx + 1) {
                context.push(SessionMessageContextEntry {
                    seq: next.seq,
                    message_id: next.message_id.clone(),
                    role: next.role,
                    timestamp: next.timestamp.clone(),
                    text_preview: utf8_prefix(&next.text_preview, 512).to_owned(),
                });
            }
        }
        hits.push(SessionMessageHit {
            session_id: summary.session_id.clone(),
            working_dir: summary.working_dir.clone(),
            source_extension: summary.source_extension.clone(),
            seq: row.seq,
            message_id: row.message_id.clone(),
            role: row.role,
            timestamp: row.timestamp.clone(),
            snippet: utf8_prefix(&row.text_preview, 512).to_owned(),
            score,
            context,
        });
    }
    hits
}

struct ReconciledCatalog {
    summaries: Vec<Arc<SessionSummary>>,
    unsupported_log_count: u32,
    corrupt_log_count: u32,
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
        max_seq: u64,
        messages: Vec<IndexedMessageRow>,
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
        Ok(self
            .reconcile_locations(locations, root_only)
            .await?
            .into_catalog())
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
        };
        let (open_metas, cold_candidates) = {
            let sessions = self.sessions.read();
            let mut open_metas = Vec::new();
            let mut cold_candidates = Vec::with_capacity(locations.len());
            for (session_id, session_dir) in locations {
                match sessions.get(session_id) {
                    // 已打开的会话直接使用内存中的投影
                    Some(meta) => open_metas.push(Arc::clone(meta)),
                    None => cold_candidates.push((session_id.clone(), session_dir.clone())),
                }
            }
            (open_metas, cold_candidates)
        };
        for meta in open_metas {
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
                        let cached = cache.get(&session_id).and_then(|(dir, stamp, summary)| {
                            (dir == &session_dir).then(|| (stamp.clone(), Arc::clone(summary)))
                        });
                        if cached.is_none() {
                            has_miss = true;
                        }
                        (session_id, session_dir, cached)
                    })
                    .collect::<Vec<_>>();
                (inputs, has_miss)
            };

            let indexed_map = if has_memory_miss {
                let index = Arc::clone(&self.index);
                Arc::new(
                    spawn_blocking_storage("session index read", move || {
                        Ok(index.load_active_entries(root_only))
                    })
                    .await?,
                )
            } else {
                Arc::new(HashMap::new())
            };

            let indexed_for_workers = Arc::clone(&indexed_map);
            let outcomes = run_bounded_blocking_workers(
                cold_inputs,
                SUMMARY_READ_CONCURRENCY,
                "session summary",
                move |(session_id, session_dir, cached)| {
                    let log_path =
                        FileSystemSessionRepository::event_log_path(session_dir, session_id);
                    let current_stamp = LogStamp::read(&log_path);
                    if let (Some((cached_stamp, summary)), Some(current)) =
                        (cached.as_ref(), current_stamp.as_ref())
                        && cached_stamp == current
                    {
                        return Ok(ColdSummaryOutcome::Hit(Arc::clone(summary)));
                    }
                    if let (Some(entry), Some(current)) =
                        (indexed_for_workers.get(session_id), current_stamp.as_ref())
                        && entry.session_dir == *session_dir
                        && &entry.stamp == current
                    {
                        return Ok(ColdSummaryOutcome::Indexed {
                            session_id: session_id.clone(),
                            dir: session_dir.clone(),
                            stamp: entry.stamp.clone(),
                            summary: Arc::new(entry.summary.clone()),
                        });
                    }
                    // 解码失败(旧格式或损坏的日志)只跳过该会话并告警:列表边界必须隔离
                    // 单会话失败,不能让一个坏日志拖垮整个枚举;直接打开该会话仍按严格解码失败。
                    // IO/durability 错误必须传播:跳过会把未确认的写入伪装成会话不存在。
                    match EventLog::read_summary_with_stamp(&log_path, session_id.clone()) {
                        Ok(Some((stamp, summary, search_text, max_seq, messages))) => {
                            Ok(ColdSummaryOutcome::Scanned {
                                session_id: session_id.clone(),
                                dir: session_dir.clone(),
                                stamp,
                                summary: Arc::new(summary),
                                search_text,
                                max_seq,
                                messages,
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
            let mut to_prune = if has_memory_miss {
                indexed_map
                    .keys()
                    .filter(|id| !locations.contains_key(*id))
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };

            {
                let mut cache = self.cold_summaries.write();
                for outcome in outcomes {
                    match outcome {
                        ColdSummaryOutcome::Hit(summary) => catalog.summaries.push(summary),
                        ColdSummaryOutcome::Indexed {
                            session_id,
                            dir,
                            stamp,
                            summary,
                        } => {
                            cache.insert(session_id, (dir, stamp, Arc::clone(&summary)));
                            catalog.summaries.push(summary);
                        },
                        ColdSummaryOutcome::Scanned {
                            session_id,
                            dir,
                            stamp,
                            summary,
                            search_text,
                            max_seq,
                            messages,
                        } => {
                            if let Some(stamp) = stamp {
                                cache.insert(
                                    session_id,
                                    (dir.clone(), stamp.clone(), Arc::clone(&summary)),
                                );
                                to_upsert.push(IndexedSessionUpsert {
                                    session_dir: dir,
                                    settled: false,
                                    stamp,
                                    summary: (*summary).clone(),
                                    search_text,
                                    messages: Some((max_seq, messages)),
                                });
                            } else {
                                cache.remove(&session_id);
                            }
                            catalog.summaries.push(summary);
                        },
                        ColdSummaryOutcome::Missing(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                        },
                        ColdSummaryOutcome::Unsupported(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                            catalog.unsupported_log_count += 1;
                        },
                        ColdSummaryOutcome::Corrupt(session_id) => {
                            cache.remove(&session_id);
                            to_prune.push(session_id);
                            catalog.corrupt_log_count += 1;
                        },
                    }
                }
            }

            if !to_upsert.is_empty() || !to_prune.is_empty() {
                let index = Arc::clone(&self.index);
                let _ = spawn_blocking_storage("session index sync", move || {
                    if !to_upsert.is_empty() {
                        index.upsert_batch(&to_upsert);
                    }
                    if !to_prune.is_empty() {
                        index.remove_sessions(&to_prune);
                    }
                    Ok(())
                })
                .await;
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

fn fallback_filter_catalog(
    catalog: SessionCatalog,
    locations: &BTreeMap<SessionId, PathBuf>,
    query: &SessionQuery,
    projects_base: &Path,
) -> SessionCatalog {
    let filtered: Vec<SessionSummary> = catalog
        .summaries
        .into_iter()
        .filter(|summary| {
            let is_root = locations
                .get(&summary.session_id)
                .map(|dir| !is_subagent_dir(dir, projects_base))
                .unwrap_or_else(|| summary.parent_session_id.is_none());
            query.matches_summary(summary, is_root)
        })
        .collect();
    let total_count = filtered.len();
    query.paginate_catalog(
        filtered,
        total_count,
        catalog.unsupported_log_count,
        catalog.corrupt_log_count,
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
