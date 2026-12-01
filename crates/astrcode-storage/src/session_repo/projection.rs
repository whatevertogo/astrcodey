//! 由事件日志同步维护的会话读模型缓存。

use std::sync::Arc;

use astrcode_core::event::{DurableEvent, StoredEvent};
use astrcode_session_projection::{PreparedProjectionBatch, ProjectionError, SessionReadModel};
use parking_lot::RwLock;

use super::invalid_event;
use crate::StorageError;

/// `Arc` 快照式读模型:读者零锁拷贝,提交时整体替换。
pub(super) struct SessionProjection {
    model: RwLock<Arc<SessionReadModel>>,
}

impl SessionProjection {
    pub(super) fn new(model: SessionReadModel) -> Self {
        Self {
            model: RwLock::new(Arc::new(model)),
        }
    }

    pub(super) fn snapshot(&self) -> Arc<SessionReadModel> {
        Arc::clone(&self.model.read())
    }

    pub(super) fn prepare_batch(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<PreparedProjectionBatch, StorageError> {
        let model = self.model.read();
        PreparedProjectionBatch::prepare(model.as_ref(), events).map_err(|error| match error {
            ProjectionError::SequenceOverflow => StorageError::CorruptLog(error.to_string()),
            error => invalid_event(error),
        })
    }

    pub(super) fn apply_committed(&self, batch: PreparedProjectionBatch) -> Vec<StoredEvent> {
        let mut model = self.model.write();
        batch.apply(&mut model)
    }

    pub(super) fn try_apply_confirmed(
        &self,
        batch: PreparedProjectionBatch,
    ) -> Result<Vec<StoredEvent>, (PreparedProjectionBatch, StorageError)> {
        let mut model = self.model.write();
        let Some(projection_next_seq) = model.stats.last_seq.checked_add(1) else {
            return Err((batch, super::durability::sequence_overflow()));
        };
        let expected_first_seq = batch.first_seq();
        if projection_next_seq != expected_first_seq {
            return Err((
                batch,
                StorageError::CorruptLog(format!(
                    "projection next seq {projection_next_seq} does not match pending durability \
                     batch start {expected_first_seq}"
                )),
            ));
        }
        Ok(batch.apply(&mut model))
    }
}
