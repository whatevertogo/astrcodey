//! astrcode-storage: Session persistence and config storage.
//!
//! JSONL event log and atomic config writes.

pub mod config_store;
mod durable_write;
mod error;
mod event_log;
#[cfg(feature = "testing")]
pub mod in_memory;
pub mod session_repo;
#[cfg(feature = "testing")]
pub mod testing;
pub(crate) mod tool_artifacts;
mod traits;
mod types;

#[cfg(test)]
mod test_support;

pub use error::StorageError;
pub use traits::{
    EventConsumerCheckpointOutcome, EventConsumerCheckpointReset, EventConsumerFailureOutcome,
    EventConsumerQuarantine, EventConsumerSkip, EventConsumerState, EventReader,
    SessionEventJournal, SessionPathResolver, SessionReader, SessionStore, ToolResultArtifactStore,
};
pub use types::{
    CompactSnapshotInput, SessionCatalog, SessionQuery, ToolResultArtifactInput,
    ToolResultArtifactRef,
};

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
