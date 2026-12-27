//! Projection 顺序、会话归属与压缩边界校验错误。

use astrcode_core::types::SessionId;
use thiserror::Error;

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum ProjectionError {
    #[error("projection batch cannot be empty")]
    EmptyBatch,
    #[error("non-completed tool settlement at seq {0} must contain an error result")]
    InvalidToolCallSettlement(u64),
    #[error("tool call lifecycle at seq {0} has no matching pending declaration")]
    UnmatchedToolCallSettlement(u64),
    #[error("tool call declaration at seq {0} is already pending")]
    ToolCallAlreadyPending(u64),
    #[error("input settlement at seq {seq} references non-pending input {accepted_seq}")]
    InputNotPending { seq: u64, accepted_seq: u64 },
    #[error("session event sequence overflow")]
    SequenceOverflow,
    #[error("session {0} has no SessionStarted event")]
    MissingSessionStarted(SessionId),
    #[error("event belongs to session {actual}, expected {expected}")]
    SessionMismatch {
        expected: SessionId,
        actual: SessionId,
    },
    #[error("first event must have seq 0, got {0}")]
    InvalidFirstSequence(u64),
    #[error("first event must be SessionStarted")]
    InvalidFirstEvent,
    #[error("SessionStarted must be a session-level event")]
    SessionStartedHasTurn,
    #[error("duplicate SessionStarted at seq {0}")]
    DuplicateSessionStarted(u64),
    #[error("expected event seq {expected}, got {actual}")]
    NonContiguousSequence { expected: u64, actual: u64 },
    #[error(
        "compaction replaced_through_seq {replaced_through_seq} exceeds current seq {current_seq}"
    )]
    InvalidCompactionSeq {
        replaced_through_seq: u64,
        current_seq: u64,
    },
    #[error("fork input token anchor at seq {0} does not match its transcript or model window")]
    InvalidForkInputTokenAnchor(u64),
}
