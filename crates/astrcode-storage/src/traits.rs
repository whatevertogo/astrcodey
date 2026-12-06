use std::{collections::HashSet, path::PathBuf, sync::Arc};

use astrcode_core::{
    blob::SessionBlobRef,
    event::{DurableEvent, DurableEventPayload, StoredEvent},
    tool::ToolResultArtifactSlice,
    types::{Cursor, SessionId, ToolCallId},
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};

pub use crate::event_consumer::*;
use crate::{
    CompactSnapshotInput, SessionCatalog, SessionQuery, StorageError, ToolResultArtifactInput,
    ToolResultArtifactRef,
};

/// 解析十进制事件序号游标；磁盘与内存存储实现共用。
pub(crate) fn parse_cursor(cursor: &Cursor) -> Result<u64, StorageError> {
    cursor
        .parse()
        .map_err(|_| StorageError::InvalidId(format!("Invalid cursor: {cursor}")))
}

#[async_trait::async_trait]
pub trait EventReader: Send + Sync {
    async fn replay_events(&self, session_id: &SessionId)
    -> Result<Vec<StoredEvent>, StorageError>;

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError>;

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError>;

    async fn replay_from_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let mut events = self.replay_from(session_id, cursor).await?;
        events.truncate(max_events);
        Ok(events)
    }

    /// Replays up to `max_events` events from `seq == 0` within the confirmed watermark.
    async fn replay_from_start_limited(
        &self,
        session_id: &SessionId,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let mut events = self.replay_events(session_id).await?;
        events.truncate(max_events);
        Ok(events)
    }

    /// Replays the newest events whose sequence is strictly less than `before`.
    ///
    /// The returned events remain in ascending sequence order. `None` selects
    /// the newest page of the session.
    async fn replay_before_limited(
        &self,
        session_id: &SessionId,
        before: Option<&Cursor>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let before_seq = before.map(parse_cursor).transpose()?;
        let mut events = self.replay_events(session_id).await?;
        if let Some(before_seq) = before_seq {
            events.retain(|event| event.seq < before_seq);
        }
        let keep_from = events.len().saturating_sub(max_events);
        Ok(events.split_off(keep_from))
    }

    /// Finds at most one settlement per requested call from a single committed
    /// snapshot, strictly after `after_seq`. The result order is unspecified.
    async fn tool_settlements_after(
        &self,
        session_id: &SessionId,
        after_seq: u64,
        mut call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        if call_ids.is_empty() {
            return Ok(Vec::new());
        }
        let max_matches = call_ids.len();
        let events = self.replay_from(session_id, &after_seq.to_string()).await?;
        Ok(events
            .into_iter()
            .rev()
            .filter(|event| {
                matches!(
                    &event.payload,
                    DurableEventPayload::ToolCallSettled { call_id, .. } if call_ids.remove(call_id)
                )
            })
            .take(max_matches)
            .collect())
    }

    async fn replay_events_active_or_recycled(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_events(session_id).await
    }

    async fn replay_from_active_or_recycled_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_from_limited(session_id, cursor, max_events)
            .await
    }

    async fn replay_from_start_active_or_recycled_limited(
        &self,
        session_id: &SessionId,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let mut events = self.replay_events(session_id).await?;
        events.truncate(max_events);
        Ok(events)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError>;

    /// Lists every active session, including nested subagent sessions.
    async fn list_all_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        self.list_sessions().await
    }
}

#[async_trait::async_trait]
pub trait SessionReader: Send + Sync {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError>;

    /// Rebuild a recycled session without making it active or registering runtime state.
    async fn recycled_session_read_model(
        &self,
        _session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        Err(StorageError::Unsupported(
            "reading recycled sessions is not supported by this storage implementation".into(),
        ))
    }

    /// Read the active read model, falling back to the recycled record when no active
    /// session exists for `session_id`. Only `NotFound` triggers the fallback; other
    /// errors propagate unchanged.
    async fn session_read_model_active_or_recycled(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        match self.session_read_model(session_id).await {
            Ok(model) => Ok(model),
            Err(StorageError::NotFound(_)) => self.recycled_session_read_model(session_id).await,
            Err(error) => Err(error),
        }
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError>;

    /// Root sessions whose current log revision still needs startup inspection.
    async fn sessions_to_inspect_on_startup(&self) -> Result<Vec<SessionId>, StorageError> {
        Ok(self
            .list_session_summaries()
            .await?
            .into_iter()
            .map(|summary| summary.session_id)
            .collect())
    }

    async fn list_session_catalog(&self) -> Result<SessionCatalog, StorageError> {
        let summaries = self.list_session_summaries().await?;
        let total_count = summaries.len();
        Ok(SessionCatalog {
            summaries,
            total_count,
            has_more: false,
            ..SessionCatalog::default()
        })
    }

    /// Lists every active session, including nested subagent sessions.
    ///
    /// User-facing catalog APIs may intentionally use [`Self::list_session_summaries`]
    /// to show roots only. Lineage and administrative APIs need this complete view.
    async fn list_all_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        self.list_session_summaries().await
    }

    /// Queries active session summaries with optional full-text search, structured filters,
    /// `updated_at DESC, session_id ASC` ordering, pagination metadata, and log diagnostics.
    async fn query_session_catalog(
        &self,
        query: &SessionQuery,
    ) -> Result<SessionCatalog, StorageError> {
        let (mut summaries, unsupported_log_count, corrupt_log_count) =
            if query.includes_subagents() {
                (self.list_all_session_summaries().await?, 0, 0)
            } else {
                let catalog = self.list_session_catalog().await?;
                (
                    catalog.summaries,
                    catalog.unsupported_log_count,
                    catalog.corrupt_log_count,
                )
            };
        summaries
            .retain(|summary| query.matches_summary(summary, summary.parent_session_id.is_none()));
        let total_count = summaries.len();
        Ok(query.paginate_catalog(
            summaries,
            total_count,
            unsupported_log_count,
            corrupt_log_count,
        ))
    }
}

#[async_trait::async_trait]
pub trait SessionPathResolver: Send + Sync {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError>;

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError>;
}

#[async_trait::async_trait]
pub trait ToolResultArtifactStore: Send + Sync {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, StorageError>;

    async fn write_tool_result_artifact(
        &self,
        _session_id: &SessionId,
        _artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, StorageError> {
        Err(StorageError::Unsupported(
            "tool result artifact storage is not supported".into(),
        ))
    }
}

#[async_trait::async_trait]
pub trait SessionBlobStore: Send + Sync {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<SessionBlobRef, StorageError>;

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError>;

    async fn copy_session_blobs(
        &self,
        source_session_id: &SessionId,
        target_session_id: &SessionId,
        blob_ids: &[String],
    ) -> Result<(), StorageError> {
        for blob_id in blob_ids {
            let bytes = self.read_session_blob(source_session_id, blob_id).await?;
            let written = self.write_session_blob(target_session_id, bytes).await?;
            if written.blob_id != *blob_id {
                return Err(StorageError::CorruptLog(format!(
                    "copied session blob `{blob_id}` produced mismatched digest `{}`",
                    written.blob_id
                )));
            }
        }
        Ok(())
    }
}

/// Durable session event 的存储写端口。
#[async_trait::async_trait]
pub trait SessionEventJournal: Send + Sync {
    /// 原子创建 session 并提交 seq=0 的 `SessionStarted`。
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError>;

    /// Atomically append one or more consecutive events from the same session.
    ///
    /// Implementations commit the whole batch as one recoverable append before advancing their
    /// projection. Sequence numbers are assigned in input order, and the returned batch has
    /// exactly one stored event per input event.
    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError>;

    /// Append a batch and fsync it before making it visible through the read model.
    ///
    /// Implementations with an in-memory projection must not apply the batch until fsync
    /// succeeds. If fsync returns an ambiguous failure after the write, they must retain that
    /// exact batch for [`Self::retry_uncertain_sync`] and reject later mutations.
    ///
    /// Default: delegates to [`Self::append_events`], for implementations without a durability
    /// barrier (mirroring the [`Self::sync_durable_events`] default).
    async fn append_events_and_sync(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.append_events(events).await
    }

    async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.append_events(vec![event])
            .await?
            .pop()
            .ok_or_else(crate::error::short_batch_result)
    }

    async fn sync_durable_events(&self, _session_id: &SessionId) -> Result<(), StorageError> {
        Ok(())
    }

    /// Retry fsync for the exact sequence boundary left uncertain by a prior durable operation.
    ///
    /// Newly confirmed records are returned so the ordered event sink can publish them after
    /// durability confirmation. An empty result means no unpublished batch remains.
    ///
    /// Default: `Ok(Vec::new())`, for implementations that never report uncertain durability.
    async fn retry_uncertain_sync(
        &self,
        _session_id: &SessionId,
        _expected_through_seq: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        Ok(Vec::new())
    }

    /// Reject operation admission while this process owns an ambiguous fsync result.
    ///
    /// Default: `Ok(())`, for implementations that never report uncertain durability.
    async fn ensure_no_uncertain_durability(
        &self,
        _session_id: &SessionId,
    ) -> Result<(), StorageError> {
        Ok(())
    }
}

/// 完整 session repository 的组合入口。
///
/// 独立调用方使用上面的 reader/journal 窄端口；生命周期、checkpoint 和辅助快照只由
/// repository 门面使用，不再为它们各建一个单实现 trait。
#[async_trait::async_trait]
pub trait SessionStore:
    EventReader
    + SessionEventJournal
    + SessionReader
    + SessionPathResolver
    + ToolResultArtifactStore
    + SessionBlobStore
{
    async fn event_consumer_state(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> Result<EventConsumerState, StorageError>;

    /// Monotonically advances an at-least-once event consumer checkpoint.
    async fn checkpoint_event_consumer(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
    ) -> Result<EventConsumerCheckpointOutcome, StorageError>;

    /// Records a failed delivery and atomically quarantines plus checkpoints it at the limit.
    async fn record_event_consumer_failure(
        &self,
        _session_id: &SessionId,
        _consumer_id: &str,
        _expected_revision: u64,
        _seq: u64,
        _error: &str,
        _quarantine_after: u32,
    ) -> Result<EventConsumerFailureOutcome, StorageError> {
        Err(StorageError::Unsupported(
            "event consumer quarantine is not supported by this store".into(),
        ))
    }

    async fn set_event_consumer_paused(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        paused: bool,
    ) -> Result<EventConsumerState, StorageError>;

    async fn reset_event_consumer_checkpoint(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        reset: EventConsumerCheckpointReset,
    ) -> Result<EventConsumerState, StorageError>;

    async fn open_session(&self, _session_id: &SessionId) -> Result<(), StorageError> {
        Ok(())
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError>;

    async fn recycle_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        tracing::warn!(
            session_id = %session_id,
            "SessionStore::recycle_session fell back to delete_session; this storage implementation does not preserve recycled session data"
        );
        self.delete_session(session_id).await
    }

    async fn restore_session(&self, _session_id: &SessionId) -> Result<(), StorageError> {
        Err(StorageError::Unsupported(
            "restore_session is not supported by this storage implementation".into(),
        ))
    }

    async fn write_compact_snapshot(
        &self,
        _session_id: &SessionId,
        _snapshot: CompactSnapshotInput,
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }
}
