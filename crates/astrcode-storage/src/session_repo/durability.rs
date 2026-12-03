//! fsync 结果不确定时的 sticky durability 状态机。
//!
//! 一次 fsync 返回模糊失败后,该会话不得继续写入或读取新事件,直到通过
//! `retry_uncertain_sync` 精确确认或重新打开。

use astrcode_core::types::SessionId;
use astrcode_session_projection::PreparedProjectionBatch;

use crate::StorageError;

pub(super) enum UncertainDurability {
    PendingProjection {
        batch: PreparedProjectionBatch,
        pending_offsets: Vec<(u64, u64)>,
        committed_len: u64,
        through_seq: u64,
        reason: String,
    },
    Published {
        through_seq: u64,
        reason: String,
    },
}

impl UncertainDurability {
    pub(super) const fn through_seq(&self) -> u64 {
        match self {
            Self::PendingProjection { through_seq, .. } | Self::Published { through_seq, .. } => {
                *through_seq
            },
        }
    }

    pub(super) fn reason(&self) -> &str {
        match self {
            Self::PendingProjection { reason, .. } | Self::Published { reason, .. } => reason,
        }
    }

    pub(super) fn set_reason(&mut self, reason: String) {
        match self {
            Self::PendingProjection {
                reason: current, ..
            }
            | Self::Published {
                reason: current, ..
            } => *current = reason,
        }
    }

    pub(super) fn error(&self, session_id: &SessionId) -> StorageError {
        StorageError::DurabilityUncertain {
            session_id: session_id.clone(),
            through_seq: self.through_seq(),
            reason: self.reason().to_owned(),
        }
    }
}

pub(super) fn uncertain_seq_mismatch(expected: u64, actual: u64) -> StorageError {
    StorageError::InvalidEvent(format!(
        "durability confirmation expected pending seq {expected}, found {actual}"
    ))
}

pub(super) fn sequence_overflow() -> StorageError {
    StorageError::CorruptLog("session event sequence overflow".into())
}

/// The event log must sit exactly at the batch's first seq before an append.
pub(super) fn ensure_log_positioned_for(
    log_next_seq: u64,
    prepared: &PreparedProjectionBatch,
) -> Result<(), StorageError> {
    let expected_seq = prepared.first_seq();
    if log_next_seq != expected_seq {
        return Err(StorageError::CorruptLog(format!(
            "event log next seq {log_next_seq} does not match projection next seq {expected_seq}"
        )));
    }
    Ok(())
}
