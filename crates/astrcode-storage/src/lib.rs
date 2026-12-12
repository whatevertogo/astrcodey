//! astrcode-storage: Session persistence and config storage.
//!
//! JSONL event log and atomic config writes.

pub mod config_store;
mod durable_write;
mod error;
mod event_log;
#[cfg(feature = "testing")]
pub mod in_memory;
pub(crate) mod session_blobs;
pub mod session_repo;
pub mod sqlite_wal;
#[cfg(feature = "testing")]
pub mod testing;
pub(crate) mod tool_artifacts;
mod traits;
mod types;
pub(crate) mod zstd_file;

#[cfg(test)]
mod test_support;

pub use error::StorageError;
pub use traits::{
    EventReader, SessionBlobStore, SessionEventJournal, SessionPathResolver, SessionReader,
    SessionStore, ToolResultArtifactStore,
};
pub use types::{
    CompactSnapshotInput, MAX_SEARCH_MESSAGES_CONTEXT_WINDOW, MAX_SEARCH_MESSAGES_LIMIT,
    SessionCatalog, SessionMessageContextEntry, SessionMessageHit, SessionMessageQuery,
    SessionMessageRole, SessionQuery, SessionSourceFilter, ToolResultArtifactInput,
    ToolResultArtifactRef,
};
