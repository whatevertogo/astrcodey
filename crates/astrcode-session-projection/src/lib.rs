//! Pure session state derived from durable core events.
//!
//! This crate owns read models and reducers. It intentionally contains no
//! storage I/O or session orchestration.

mod agents;
mod error;
mod execution;
mod model;
mod model_context;
mod presentation;
mod reducer;
pub mod session_lineage;
mod transcript_walk;

pub use agents::{AgentSessionLinkView, AgentSessionStatus};
pub use error::ProjectionError;
pub use execution::{ActiveStepView, PendingInput, PendingToolApprovalView, SessionExecutionState};
pub use model::{SessionEventStats, SessionIdentity, SessionReadModel, SessionSummary};
pub use model_context::{
    CompactionView, SequencedLlmMessage, SessionModelContext, SessionSystemPrompt,
    UnansweredToolCall,
};
pub use presentation::{SessionArtifactView, SessionPresentation};
pub use reducer::{
    PreparedProjectionBatch, SessionReadModelProjection, SessionSummaryProjection, reduce, replay,
};
pub use transcript_walk::{
    TranscriptItem, TranscriptWalkOptions, walk_persisted_messages, walk_sequenced_messages,
};
