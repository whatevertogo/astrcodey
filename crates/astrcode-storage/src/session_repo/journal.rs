//! 写端口实现:[`SessionEventJournal`]。

use std::sync::Arc;

use astrcode_core::{
    event::{DurableEvent, DurableEventPayload, StoredEvent},
    types::SessionId,
};
use astrcode_session_projection::replay;

use super::{
    FileSystemSessionRepository, SessionMeta, append_session_id,
    durability::{self, UncertainDurability, ensure_log_positioned_for},
    invalid_event,
    owner_lease::SessionOwnerLease,
    validate_storage_session_id,
};
use crate::{
    SessionEventJournal, StorageError, durable_write::spawn_blocking_storage, event_log::EventLog,
};

#[async_trait::async_trait]
impl SessionEventJournal for FileSystemSessionRepository {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        validate_storage_session_id(&event.session_id)?;
        if event.turn_id.is_some() {
            return Err(StorageError::InvalidId(
                "SessionStarted must be a session-level event".into(),
            ));
        }
        let DurableEventPayload::SessionStarted(started) = &event.payload else {
            return Err(StorageError::InvalidId(
                "create_session requires SessionStarted".into(),
            ));
        };
        let session_id = event.session_id.clone();
        let parent_session_id = started.parent.as_ref().map(|parent| &parent.session_id);

        let stored_event = {
            // Invariant: `_permit` drops before `evict_cold_sessions` below (see
            // `session_repo/mod.rs`).
            let lane = self.session_lifecycle_lane(&session_id);
            let _permit = lane.lock().await;

            if self.sessions.read().contains_key(&session_id)
                || self.find_session_dir(&session_id).await.is_some()
            {
                return Err(StorageError::AlreadyExists(session_id));
            }

            let dir = self
                .new_session_dir(
                    &session_id,
                    &started.working_dir,
                    parent_session_id,
                    started.source_extension.as_deref(),
                )
                .await?;
            if let Some(parent) = dir.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let created_dir = match tokio::fs::create_dir(&dir).await {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error.into()),
            };

            let owner_lease = match SessionOwnerLease::acquire(&dir, &self.owner).await {
                Ok(lease) => lease,
                Err(error) => {
                    if created_dir && !matches!(error, StorageError::LockError(_)) {
                        let _ = tokio::fs::remove_dir_all(&dir).await;
                    }
                    return Err(error);
                },
            };

            let (log, stored_event, stamp) =
                match EventLog::create(Self::event_log_path(&dir, &session_id), event).await {
                    Ok(created) => created,
                    Err(error) => {
                        drop(owner_lease);
                        if created_dir && !matches!(error, StorageError::AlreadyExists(_)) {
                            let _ = tokio::fs::remove_dir_all(&dir).await;
                        }
                        return Err(error);
                    },
                };

            let projection = match replay(session_id.clone(), std::slice::from_ref(&stored_event))
                .map_err(invalid_event)
            {
                Ok(projection) => projection,
                Err(error) => {
                    drop(log);
                    drop(owner_lease);
                    if created_dir {
                        let _ = tokio::fs::remove_dir_all(&dir).await;
                    }
                    return Err(error);
                },
            };

            let (tick, elapsed_ms) = self.next_access_stamp();
            let meta = SessionMeta::new(dir, owner_lease, log, projection, false, tick, elapsed_ms);
            meta.record_index_if_clean(&self.index, stamp, Some(vec![stored_event.clone()]))
                .await;
            self.sessions
                .write()
                .insert(session_id.clone(), Arc::new(meta));
            self.cold_summaries.write().remove(&session_id);
            stored_event
        };

        self.evict_cold_sessions(Some(&session_id)).await;

        Ok(stored_event)
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let session_id = append_session_id(&events)?;
        let meta = self.get_or_open_meta(&session_id).await?;
        let mut handle = meta.acquire_confirmed_write_handle(&session_id).await?;
        let prepared = meta.visibility.prepare_batch(events)?;
        ensure_log_positioned_for(handle.next_seq()?, &prepared)?;
        let visibility = Arc::clone(&meta.visibility);

        // WriteHandle 移入阻塞任务，直到落盘与可见性提交完成并 Drop 回收后下一个写者才可进入。
        spawn_blocking_storage("event log", move || {
            let pending_offsets = handle.append_stored_batch(prepared.events())?;
            let watermark = handle.current_watermark()?;
            handle.record_offsets(&pending_offsets);
            let (stored, _) = visibility.commit_batch(prepared, watermark, &handle);
            Ok(stored)
        })
        .await
    }

    async fn append_events_and_sync(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let session_id = append_session_id(&events)?;
        let meta = self.get_or_open_meta(&session_id).await?;
        let mut handle = meta.acquire_confirmed_write_handle(&session_id).await?;
        let prepared = meta.visibility.prepare_batch(events)?;
        ensure_log_positioned_for(handle.next_seq()?, &prepared)?;

        let through_seq = prepared
            .events()
            .last()
            .map(|event| event.seq)
            .ok_or_else(crate::error::short_batch_result)?;
        let visibility = Arc::clone(&meta.visibility);
        let index = Arc::clone(&self.index);
        let last_indexed_state = Arc::clone(&meta.last_indexed_state);
        let dir = meta.dir.clone();

        // 在单次阻塞任务中持有 WriteHandle 完成 append → fsync → 提交/sticky 登记，
        // 期间已发布水印不变，读端无锁看到 fsync 之前的稳定前缀，且外层 Future 取消安全。
        spawn_blocking_storage("event log", move || {
            let pending_offsets = handle.append_stored_batch(prepared.events())?;
            let watermark = handle.current_watermark()?;
            match handle.flush_and_sync() {
                Ok(stamp) => {
                    handle.record_offsets(&pending_offsets);
                    let (stored, model) = visibility.commit_batch(prepared, watermark, &handle);
                    SessionMeta::record_index_if_clean_blocking(
                        &index,
                        &dir,
                        &last_indexed_state,
                        &model,
                        watermark.next_seq,
                        stamp,
                        Some(&stored),
                    );
                    Ok(stored)
                },
                Err(error) => Err(visibility.record_uncertain(
                    &session_id,
                    UncertainDurability::PendingProjection {
                        batch: prepared,
                        pending_offsets,
                        committed_len: watermark.committed_len,
                        through_seq,
                        reason: error.to_string(),
                    },
                )),
            }
        })
        .await
    }

    async fn sync_durable_events(&self, session_id: &SessionId) -> Result<(), StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let mut handle = meta.acquire_confirmed_write_handle(session_id).await?;
        let visibility = Arc::clone(&meta.visibility);
        let index = Arc::clone(&self.index);
        let last_indexed_state = Arc::clone(&meta.last_indexed_state);
        let dir = meta.dir.clone();
        let session_id = session_id.clone();

        spawn_blocking_storage("event log", move || {
            let log_next_seq = handle.next_seq()?;
            let through_seq = log_next_seq.checked_sub(1).ok_or_else(|| {
                StorageError::CorruptLog("created session has an empty event log".into())
            })?;
            let stamp = match handle.flush_sync_and_reclaim() {
                Ok(stamp) => stamp,
                Err(error) => {
                    return Err(visibility.record_uncertain(
                        &session_id,
                        UncertainDurability::Published {
                            through_seq,
                            reason: error.to_string(),
                        },
                    ));
                },
            };
            let model = visibility.snapshot();
            SessionMeta::record_index_if_clean_blocking(
                &index,
                &dir,
                &last_indexed_state,
                &model,
                log_next_seq,
                stamp,
                None,
            );
            Ok(())
        })
        .await
    }

    async fn retry_uncertain_sync(
        &self,
        session_id: &SessionId,
        expected_through_seq: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let mut handle = meta.log.acquire_write_handle().await?;
        let visibility = Arc::clone(&meta.visibility);
        let index = Arc::clone(&self.index);
        let last_indexed_state = Arc::clone(&meta.last_indexed_state);
        let dir = meta.dir.clone();
        let session_id = session_id.clone();

        spawn_blocking_storage("event log", move || {
            match visibility.pending_through_seq() {
                Some(actual_through_seq) => {
                    if actual_through_seq != expected_through_seq {
                        return Err(durability::uncertain_seq_mismatch(
                            expected_through_seq,
                            actual_through_seq,
                        ));
                    }
                },
                None => {
                    let log_next_seq = handle.next_seq()?;
                    let projection = visibility.snapshot();
                    let expected_next_seq = expected_through_seq
                        .checked_add(1)
                        .ok_or_else(durability::sequence_overflow)?;
                    if log_next_seq == expected_next_seq
                        && projection.stats.last_seq == expected_through_seq
                    {
                        return Ok(Vec::new());
                    }
                    return Err(StorageError::InvalidEvent(format!(
                        "session {session_id} has no pending durability confirmation for seq \
                         {expected_through_seq}"
                    )));
                },
            }

            let stamp = match handle.flush_sync_and_reclaim() {
                Ok(stamp) => stamp,
                Err(error) => {
                    return Err(visibility.update_uncertain_reason(
                        &session_id,
                        expected_through_seq,
                        error.to_string(),
                    ));
                },
            };

            let log_next_seq = handle.next_seq()?;
            let pending_offsets = visibility.pending_offsets_for(expected_through_seq);
            handle.record_offsets(&pending_offsets);
            let (stored, model) =
                visibility.confirm_uncertain(expected_through_seq, log_next_seq, &handle)?;
            SessionMeta::record_index_if_clean_blocking(
                &index,
                &dir,
                &last_indexed_state,
                &model,
                log_next_seq,
                stamp,
                Some(&stored),
            );
            Ok(stored)
        })
        .await
    }

    async fn ensure_no_uncertain_durability(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        meta.ensure_no_uncertain_durability(session_id)
    }
}
