use astrcode_core::types::utf8_prefix;
use serde::{Deserialize, Serialize};

use crate::StorageError;

pub(crate) const EVENT_CONSUMER_AUDIT_RECORD_LIMIT: usize = 128;
const EVENT_CONSUMER_ERROR_MAX_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventConsumerState {
    pub checkpoint: Option<u64>,
    pub paused: bool,
    pub revision: u64,
    pub consecutive_failures: u32,
    pub quarantined_count: u64,
    pub skipped_count: u64,
    pub quarantined: Vec<EventConsumerQuarantine>,
    pub skips: Vec<EventConsumerSkip>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventConsumerQuarantine {
    pub seq: u64,
    pub revision: u64,
    pub attempts: u32,
    pub last_error: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventConsumerSkip {
    pub from_seq: Option<u64>,
    pub to_seq: Option<u64>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventConsumerCheckpointReset {
    Beginning,
    StreamHead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventConsumerCheckpointOutcome {
    Accepted,
    StaleRevision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventConsumerFailureOutcome {
    Recorded { attempts: u32 },
    Quarantined { attempts: u32 },
    AlreadyConsumed,
    StaleRevision,
}

/// consumer 状态编辑的结果：`Changed` 需要把变更后的状态持久化，`Unchanged` 无需落盘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsumerStateEdit<T> {
    Changed(T),
    Unchanged(T),
}

#[cfg(feature = "testing")]
impl<T> ConsumerStateEdit<T> {
    pub(crate) fn into_value(self) -> T {
        match self {
            Self::Changed(value) | Self::Unchanged(value) => value,
        }
    }
}

impl EventConsumerState {
    pub(crate) fn checkpoint(
        &mut self,
        expected_revision: u64,
        seq: u64,
    ) -> Result<ConsumerStateEdit<EventConsumerCheckpointOutcome>, StorageError> {
        if self.revision != expected_revision {
            return Ok(ConsumerStateEdit::Unchanged(
                EventConsumerCheckpointOutcome::StaleRevision,
            ));
        }
        if self.checkpoint.is_some_and(|checkpoint| checkpoint >= seq) {
            return Ok(ConsumerStateEdit::Unchanged(
                EventConsumerCheckpointOutcome::Accepted,
            ));
        }
        self.checkpoint = Some(seq);
        self.consecutive_failures = 0;
        Ok(ConsumerStateEdit::Changed(
            EventConsumerCheckpointOutcome::Accepted,
        ))
    }

    pub(crate) fn record_failure(
        &mut self,
        expected_revision: u64,
        seq: u64,
        error: &str,
        quarantine_after: u32,
    ) -> Result<ConsumerStateEdit<EventConsumerFailureOutcome>, StorageError> {
        if self.revision != expected_revision {
            return Ok(ConsumerStateEdit::Unchanged(
                EventConsumerFailureOutcome::StaleRevision,
            ));
        }
        if self.checkpoint.is_some_and(|checkpoint| checkpoint >= seq) {
            return Ok(ConsumerStateEdit::Unchanged(
                EventConsumerFailureOutcome::AlreadyConsumed,
            ));
        }
        self.consecutive_failures = self
            .consecutive_failures
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("consumer failure count overflow".into()))?;
        let attempts = self.consecutive_failures;
        if attempts >= quarantine_after {
            self.record_quarantine(seq, attempts, error)?;
            self.checkpoint = Some(seq);
            self.consecutive_failures = 0;
            Ok(ConsumerStateEdit::Changed(
                EventConsumerFailureOutcome::Quarantined { attempts },
            ))
        } else {
            Ok(ConsumerStateEdit::Changed(
                EventConsumerFailureOutcome::Recorded { attempts },
            ))
        }
    }

    pub(crate) fn set_paused(&mut self, paused: bool) -> ConsumerStateEdit<Self> {
        if self.paused == paused {
            return ConsumerStateEdit::Unchanged(self.clone());
        }
        self.paused = paused;
        ConsumerStateEdit::Changed(self.clone())
    }

    pub(crate) fn reset_checkpoint(
        &mut self,
        reset: EventConsumerCheckpointReset,
        event_count: u64,
    ) -> Result<ConsumerStateEdit<Self>, StorageError> {
        let previous_checkpoint = self.checkpoint;
        self.checkpoint = match reset {
            EventConsumerCheckpointReset::Beginning => None,
            EventConsumerCheckpointReset::StreamHead => event_count.checked_sub(1),
        };
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("event consumer revision overflow".into()))?;
        self.consecutive_failures = 0;
        if reset == EventConsumerCheckpointReset::StreamHead
            && self.checkpoint != previous_checkpoint
        {
            self.record_skip(previous_checkpoint, self.checkpoint)?;
        }
        Ok(ConsumerStateEdit::Changed(self.clone()))
    }

    pub(crate) fn record_quarantine(
        &mut self,
        seq: u64,
        attempts: u32,
        error: &str,
    ) -> Result<(), StorageError> {
        if self
            .quarantined
            .iter()
            .any(|record| record.seq == seq && record.revision == self.revision)
        {
            return Ok(());
        }
        self.quarantined_count = self
            .quarantined_count
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("consumer quarantine count overflow".into()))?;
        push_recent(
            &mut self.quarantined,
            EventConsumerQuarantine {
                seq,
                revision: self.revision,
                attempts,
                last_error: utf8_prefix(error, EVENT_CONSUMER_ERROR_MAX_BYTES).to_owned(),
            },
        );
        Ok(())
    }

    pub(crate) fn record_skip(
        &mut self,
        from_seq: Option<u64>,
        to_seq: Option<u64>,
    ) -> Result<(), StorageError> {
        self.skipped_count = self
            .skipped_count
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("consumer skip count overflow".into()))?;
        push_recent(
            &mut self.skips,
            EventConsumerSkip {
                from_seq,
                to_seq,
                revision: self.revision,
            },
        );
        Ok(())
    }

    pub(crate) fn validate_audit_bounds(&self) -> Result<(), StorageError> {
        if self.quarantined.len() > EVENT_CONSUMER_AUDIT_RECORD_LIMIT {
            return Err(StorageError::CorruptLog(
                "consumer quarantine audit exceeds its persisted record limit".into(),
            ));
        }
        if self.skips.len() > EVENT_CONSUMER_AUDIT_RECORD_LIMIT {
            return Err(StorageError::CorruptLog(
                "consumer skip audit exceeds its persisted record limit".into(),
            ));
        }
        let quarantined_records = u64::try_from(self.quarantined.len()).map_err(|_| {
            StorageError::CorruptLog("consumer quarantine audit is too large".into())
        })?;
        let skip_records = u64::try_from(self.skips.len())
            .map_err(|_| StorageError::CorruptLog("consumer skip audit is too large".into()))?;
        if self.quarantined_count < quarantined_records {
            return Err(StorageError::CorruptLog(
                "consumer quarantine count is smaller than its persisted audit".into(),
            ));
        }
        if self.skipped_count < skip_records {
            return Err(StorageError::CorruptLog(
                "consumer skip count is smaller than its persisted audit".into(),
            ));
        }
        if self
            .quarantined
            .iter()
            .any(|record| record.last_error.len() > EVENT_CONSUMER_ERROR_MAX_BYTES)
        {
            return Err(StorageError::CorruptLog(
                "consumer quarantine error exceeds its persisted byte limit".into(),
            ));
        }
        Ok(())
    }
}

fn push_recent<T>(records: &mut Vec<T>, record: T) {
    if records.len() == EVENT_CONSUMER_AUDIT_RECORD_LIMIT {
        records.remove(0);
    }
    records.push(record);
}

/// 校验 event consumer id 非空；磁盘与内存存储实现共用。
pub(crate) fn validate_event_consumer_id(consumer_id: &str) -> Result<(), StorageError> {
    if consumer_id.is_empty() {
        return Err(StorageError::InvalidId(
            "event consumer id cannot be empty".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_consumer_seq_bound(
    noun: &'static str,
    seq: u64,
    event_count: u64,
) -> Result<(), StorageError> {
    if seq >= event_count {
        return Err(StorageError::InvalidId(format!(
            "event consumer {noun} {seq} is beyond the session event log"
        )));
    }
    Ok(())
}

pub(crate) fn validate_quarantine_after(quarantine_after: u32) -> Result<(), StorageError> {
    if quarantine_after == 0 {
        return Err(StorageError::InvalidId(
            "event consumer quarantine limit must be greater than zero".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumer_audit_keeps_totals_and_bounded_recent_records() {
        let mut state = EventConsumerState::default();
        let record_count = EVENT_CONSUMER_AUDIT_RECORD_LIMIT + 2;
        let error = "故".repeat(EVENT_CONSUMER_ERROR_MAX_BYTES);

        for index in 0..record_count {
            state.revision = index as u64;
            state.record_quarantine(index as u64, 20, &error).unwrap();
            state
                .record_skip(
                    index.checked_sub(1).map(|seq| seq as u64),
                    Some(index as u64),
                )
                .unwrap();
        }

        assert_eq!(state.quarantined_count, record_count as u64);
        assert_eq!(state.skipped_count, record_count as u64);
        assert_eq!(state.quarantined.len(), EVENT_CONSUMER_AUDIT_RECORD_LIMIT);
        assert_eq!(state.skips.len(), EVENT_CONSUMER_AUDIT_RECORD_LIMIT);
        assert_eq!(state.quarantined[0].seq, 2);
        assert!(
            state
                .quarantined
                .iter()
                .all(|record| record.last_error.len() <= EVENT_CONSUMER_ERROR_MAX_BYTES)
        );
        state.validate_audit_bounds().unwrap();

        state.quarantined_count = 0;
        assert!(matches!(
            state.validate_audit_bounds(),
            Err(StorageError::CorruptLog(message))
                if message.contains("quarantine count")
        ));
    }
}
