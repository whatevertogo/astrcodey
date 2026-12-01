//! Durable event consumer 状态:`event-consumers/<sha256(consumer_id)>.state.json`。
//!
//! 每个 consumer 一个状态文件,read-modify-write 周期在 commit lane 与
//! consumer state lane 双重串行下执行(见 [`SessionMeta::edit_consumer_state`])。

use std::path::{Path, PathBuf};

use astrcode_core::types::SessionId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::SessionMeta;
use crate::{
    EventConsumerState, StorageError,
    durable_write::{replace_durable_file, spawn_blocking_storage},
    traits::{ConsumerStateEdit, validate_consumer_seq_bound},
};

const EVENT_CONSUMER_STATE_VERSION: u8 = 3;

pub(super) fn event_consumer_state_path(
    session_dir: &Path,
    consumer_id: &str,
) -> Result<PathBuf, StorageError> {
    crate::traits::validate_event_consumer_id(consumer_id)?;
    let digest = Sha256::digest(consumer_id.as_bytes());
    Ok(session_dir
        .join("event-consumers")
        .join(format!("{digest:x}.state.json")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedEventConsumerState {
    version: u8,
    cursor: Option<u64>,
    paused: bool,
    revision: u64,
    consecutive_failures: u32,
    quarantined_count: u64,
    skipped_count: u64,
    quarantined: Vec<crate::EventConsumerQuarantine>,
    skips: Vec<crate::EventConsumerSkip>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedEventConsumerStateRef<'a> {
    version: u8,
    cursor: Option<u64>,
    paused: bool,
    revision: u64,
    consecutive_failures: u32,
    quarantined_count: u64,
    skipped_count: u64,
    quarantined: &'a [crate::EventConsumerQuarantine],
    skips: &'a [crate::EventConsumerSkip],
}

impl TryFrom<PersistedEventConsumerState> for EventConsumerState {
    type Error = StorageError;

    fn try_from(state: PersistedEventConsumerState) -> Result<Self, Self::Error> {
        let state = Self {
            checkpoint: state.cursor,
            paused: state.paused,
            revision: state.revision,
            consecutive_failures: state.consecutive_failures,
            quarantined_count: state.quarantined_count,
            skipped_count: state.skipped_count,
            quarantined: state.quarantined,
            skips: state.skips,
        };
        state.validate_audit_bounds()?;
        Ok(state)
    }
}

fn read_event_consumer_state_blocking(path: &Path) -> Result<EventConsumerState, StorageError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EventConsumerState::default());
        },
        Err(error) => return Err(StorageError::Io(error)),
    };
    let state = serde_json::from_slice::<PersistedEventConsumerState>(&bytes).map_err(|error| {
        StorageError::CorruptLog(format!(
            "invalid event consumer state {}: {error}",
            path.display()
        ))
    })?;
    if state.version != EVENT_CONSUMER_STATE_VERSION {
        return Err(StorageError::CorruptLog(format!(
            "unsupported event consumer state version {} in {}",
            state.version,
            path.display()
        )));
    }
    state.try_into()
}

fn write_event_consumer_state_blocking(
    path: &Path,
    state: &EventConsumerState,
) -> Result<(), StorageError> {
    state.validate_audit_bounds()?;
    let bytes = serde_json::to_vec(&PersistedEventConsumerStateRef {
        version: EVENT_CONSUMER_STATE_VERSION,
        cursor: state.checkpoint,
        paused: state.paused,
        revision: state.revision,
        consecutive_failures: state.consecutive_failures,
        quarantined_count: state.quarantined_count,
        skipped_count: state.skipped_count,
        quarantined: &state.quarantined,
        skips: &state.skips,
    })?;
    replace_durable_file(path, &bytes).map_err(StorageError::Io)
}

pub(super) async fn read_event_consumer_state(
    path: PathBuf,
) -> Result<EventConsumerState, StorageError> {
    spawn_blocking_storage("event consumer state reader", move || {
        read_event_consumer_state_blocking(&path)
    })
    .await
}

impl SessionMeta {
    /// 在 commit lane 与 consumer state lane 下执行一个 consumer 状态的
    /// read-modify-write 周期。
    ///
    /// `seq_bound` 给出错误文案名词与上界 seq:越过当前事件日志末尾的
    /// checkpoint/failure 直接拒绝。闭包收到可变的内存状态与当前事件数。
    pub(super) async fn edit_consumer_state<T>(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        seq_bound: Option<(&'static str, u64)>,
        edit: impl FnOnce(&mut EventConsumerState, u64) -> Result<ConsumerStateEdit<T>, StorageError>
        + Send
        + 'static,
    ) -> Result<T, StorageError>
    where
        T: Send + 'static,
    {
        let _consumer_permit = self.consumer_state_lane.acquire().await.map_err(|_| {
            StorageError::Io(std::io::Error::other("event consumer state lane closed"))
        })?;
        let event_count = {
            let _commit_guard = self.acquire_confirmed_read_lane(session_id).await?;
            self.log.count()
        };
        if let Some((noun, seq)) = seq_bound {
            validate_consumer_seq_bound(noun, seq, event_count)?;
        }
        let path = event_consumer_state_path(&self.dir, consumer_id)?;
        spawn_blocking_storage("event consumer state", move || {
            let mut state = read_event_consumer_state_blocking(&path)?;
            match edit(&mut state, event_count)? {
                ConsumerStateEdit::Changed(value) => {
                    write_event_consumer_state_blocking(&path, &state)?;
                    Ok(value)
                },
                ConsumerStateEdit::Unchanged(value) => Ok(value),
            }
        })
        .await
    }
}
