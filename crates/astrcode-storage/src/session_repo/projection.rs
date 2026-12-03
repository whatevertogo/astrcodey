//! 会话对外可见状态的原子提交点：读模型快照、已发布日志水印与 sticky durability 状态。
//!
//! 锁顺序不变式：`SessionVisibility` 的短临界区可调用 `WriteHandle::publish_watermark`，
//! 绝不反向获取，且绝不跨 I/O 或 `.await` 持有。

use std::sync::Arc;

use astrcode_core::{
    event::{DurableEvent, StoredEvent},
    types::SessionId,
};
use astrcode_session_projection::{PreparedProjectionBatch, ProjectionError, SessionReadModel};
use parking_lot::RwLock;

use super::{
    durability::{self, UncertainDurability},
    invalid_event,
};
use crate::{
    StorageError,
    event_log::{PublishedWatermark, WriteHandle},
};

struct VisibilityState {
    model: Arc<SessionReadModel>,
    published: PublishedWatermark,
    uncertain: Option<UncertainDurability>,
}

/// 会话对外可见状态：读端纳秒级拍快照无锁并发，写端在单一临界区原子推进投影与水印。
pub(super) struct SessionVisibility {
    state: RwLock<VisibilityState>,
}

impl SessionVisibility {
    pub(super) fn new(model: SessionReadModel, published: PublishedWatermark) -> Self {
        Self {
            state: RwLock::new(VisibilityState {
                model: Arc::new(model),
                published,
                uncertain: None,
            }),
        }
    }

    pub(super) fn snapshot(&self) -> Arc<SessionReadModel> {
        Arc::clone(&self.state.read().model)
    }

    pub(super) fn ensure_no_uncertain_durability(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        match self.state.read().uncertain.as_ref() {
            Some(uncertain) => Err(uncertain.error(session_id)),
            None => Ok(()),
        }
    }

    /// 原子校验无 sticky durability 错误并返回当前已发布水印快照。
    pub(super) fn confirmed_watermark(
        &self,
        session_id: &SessionId,
    ) -> Result<PublishedWatermark, StorageError> {
        let guard = self.state.read();
        if let Some(uncertain) = guard.uncertain.as_ref() {
            return Err(uncertain.error(session_id));
        }
        Ok(guard.published)
    }

    pub(super) fn prepare_batch(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<PreparedProjectionBatch, StorageError> {
        let guard = self.state.read();
        PreparedProjectionBatch::prepare(guard.model.as_ref(), events).map_err(
            |error| match error {
                ProjectionError::SequenceOverflow => StorageError::CorruptLog(error.to_string()),
                error => invalid_event(error),
            },
        )
    }

    /// 原子推进读模型与已发布水印，保证 `session_read_model` 与磁盘 `replay_*` 看到同一提交点。
    pub(super) fn commit_batch(
        &self,
        batch: PreparedProjectionBatch,
        watermark: PublishedWatermark,
        handle: &WriteHandle,
    ) -> (Vec<StoredEvent>, Arc<SessionReadModel>) {
        let mut guard = self.state.write();
        let stored = batch.apply(&mut guard.model);
        guard.published = watermark;
        handle.publish_watermark(watermark);
        (stored, Arc::clone(&guard.model))
    }

    pub(super) fn record_uncertain(
        &self,
        session_id: &SessionId,
        uncertain: UncertainDurability,
    ) -> StorageError {
        let error = uncertain.error(session_id);
        self.state.write().uncertain = Some(uncertain);
        error
    }

    pub(super) fn pending_through_seq(&self) -> Option<u64> {
        self.state
            .read()
            .uncertain
            .as_ref()
            .map(UncertainDurability::through_seq)
    }

    pub(super) fn pending_offsets_for(&self, expected_through_seq: u64) -> Vec<(u64, u64)> {
        let guard = self.state.read();
        match guard.uncertain.as_ref() {
            Some(UncertainDurability::PendingProjection {
                pending_offsets,
                through_seq,
                ..
            }) if *through_seq == expected_through_seq => pending_offsets.clone(),
            _ => Vec::new(),
        }
    }

    pub(super) fn update_uncertain_reason(
        &self,
        session_id: &SessionId,
        expected_through_seq: u64,
        reason: String,
    ) -> StorageError {
        let mut guard = self.state.write();
        let Some(uncertain) = guard.uncertain.as_mut() else {
            return StorageError::CorruptLog(
                "durability marker disappeared before fsync completed".into(),
            );
        };
        if uncertain.through_seq() != expected_through_seq {
            return durability::uncertain_seq_mismatch(
                expected_through_seq,
                uncertain.through_seq(),
            );
        }
        uncertain.set_reason(reason);
        uncertain.error(session_id)
    }

    /// fsync 确认后原子发布挂起批次、推进水印并清除 sticky marker；校验失败时保留 marker。
    pub(super) fn confirm_uncertain(
        &self,
        expected_through_seq: u64,
        log_next_seq: u64,
        handle: &WriteHandle,
    ) -> Result<(Vec<StoredEvent>, Arc<SessionReadModel>), StorageError> {
        let mut guard = self.state.write();
        match guard.uncertain.as_ref() {
            Some(uncertain) if uncertain.through_seq() != expected_through_seq => {
                return Err(durability::uncertain_seq_mismatch(
                    expected_through_seq,
                    uncertain.through_seq(),
                ));
            },
            None => {
                return Err(StorageError::CorruptLog(
                    "durability marker disappeared before confirmation completed".into(),
                ));
            },
            Some(_) => {},
        }

        if let Some(UncertainDurability::PendingProjection {
            batch, through_seq, ..
        }) = guard.uncertain.as_ref()
        {
            let expected_next_seq = through_seq
                .checked_add(1)
                .ok_or_else(durability::sequence_overflow)?;
            if log_next_seq != expected_next_seq {
                return Err(StorageError::CorruptLog(format!(
                    "event log next seq {log_next_seq} does not match pending durability boundary \
                     {expected_next_seq}"
                )));
            }
            let projection_next_seq = guard
                .model
                .stats
                .last_seq
                .checked_add(1)
                .ok_or_else(durability::sequence_overflow)?;
            let expected_first_seq = batch.first_seq();
            if projection_next_seq != expected_first_seq {
                return Err(StorageError::CorruptLog(format!(
                    "projection next seq {projection_next_seq} does not match pending durability \
                     batch start {expected_first_seq}"
                )));
            }
        }

        match guard.uncertain.take() {
            Some(UncertainDurability::PendingProjection {
                batch,
                committed_len,
                ..
            }) => {
                let stored = batch.apply(&mut guard.model);
                let watermark = PublishedWatermark {
                    next_seq: log_next_seq,
                    committed_len,
                };
                guard.published = watermark;
                handle.publish_watermark(watermark);
                Ok((stored, Arc::clone(&guard.model)))
            },
            Some(UncertainDurability::Published { .. }) => {
                Ok((Vec::new(), Arc::clone(&guard.model)))
            },
            None => Err(StorageError::CorruptLog(
                "durability marker disappeared before confirmation completed".into(),
            )),
        }
    }
}
