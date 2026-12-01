//! 追加式 JSONL 事件日志，用于会话持久化。
//!
//! 每个会话对应一个事件日志文件，事件以换行分隔的 JSON 对象写入，
//! 写入后不可修改。存储层在追加时分配单调递增的 `seq` 序号。

use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use astrcode_core::{
    event::{DurableEvent, DurableEventPayload, EVENT_FORMAT_VERSION, EventEnvelope, StoredEvent},
    types::{SessionId, ToolCallId, utf8_prefix},
};
use astrcode_session_projection::{
    PreparedProjectionBatch, SessionReadModel, SessionReadModelProjection, SessionSummary,
    SessionSummaryProjection,
};
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;

use crate::{
    StorageError,
    durable_write::spawn_blocking_storage,
    session_repo::settled_session::{self, LogStamp},
};

const READ_BUFFER_BYTES: usize = 64 * 1024;
const MAX_RETAINED_WRITE_BUFFER_BYTES: usize = 64 * 1024;
const OFFSET_INDEX_STRIDE: u64 = 64;
const SESSION_STARTED_TYPE: &str = "session_started";
const TOOL_CALL_SETTLED_TYPE: &str = "tool_call_settled";

#[derive(Deserialize)]
struct RecordHeader<'a> {
    format_version: u32,
    seq: u64,
    session_id: &'a str,
}

#[derive(Deserialize)]
struct EventKindHeader<'a> {
    format_version: u32,
    seq: u64,
    session_id: &'a str,
    #[serde(borrow)]
    payload: PayloadKind<'a>,
}

#[derive(Deserialize)]
struct PayloadKind<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

struct SparseOffsetIndex {
    offsets: Vec<u64>,
}

impl SparseOffsetIndex {
    fn new() -> Self {
        Self {
            offsets: Vec::new(),
        }
    }

    fn with_initial_zero() -> Self {
        Self { offsets: vec![0] }
    }

    fn record(&mut self, seq: u64, offset: u64) {
        if seq.is_multiple_of(OFFSET_INDEX_STRIDE)
            && (self.offsets.len() as u64) == seq / OFFSET_INDEX_STRIDE
        {
            self.offsets.push(offset);
        }
    }

    fn floor_offset(&self, target_seq: u64) -> Option<(u64, u64)> {
        if self.offsets.is_empty() {
            return None;
        }
        let bucket = usize::try_from(target_seq / OFFSET_INDEX_STRIDE)
            .unwrap_or(usize::MAX)
            .min(self.offsets.len() - 1);
        Some(((bucket as u64) * OFFSET_INDEX_STRIDE, self.offsets[bucket]))
    }
}

fn validate_event(
    event: &StoredEvent,
    line_number: usize,
    path: &Path,
) -> Result<(), StorageError> {
    if event.session_id.as_str().is_empty() {
        return Err(corrupt_log(path, line_number, "event has empty session_id"));
    }
    if (0..1_000_000_000).contains(&event.timestamp.as_nanosecond()) {
        tracing::warn!(
            "Event at {}:{} has epoch-zero timestamp; may indicate corruption",
            path.display(),
            line_number,
        );
    }
    Ok(())
}

#[derive(Default)]
struct EventStreamValidator {
    session_id: Option<SessionId>,
    next_seq: u64,
}

impl EventStreamValidator {
    fn observe(
        &mut self,
        event: &StoredEvent,
        line_number: usize,
        path: &Path,
    ) -> Result<(), StorageError> {
        if event.seq != self.next_seq {
            return Err(corrupt_log(
                path,
                line_number,
                format!("expected seq {}, got {}", self.next_seq, event.seq),
            ));
        }

        match &self.session_id {
            None => {
                if event.turn_id.is_some() {
                    return Err(corrupt_log(
                        path,
                        line_number,
                        "SessionStarted must be a session-level event",
                    ));
                }
                if !matches!(event.payload, DurableEventPayload::SessionStarted(_)) {
                    return Err(corrupt_log(
                        path,
                        line_number,
                        "first event must be SessionStarted",
                    ));
                }
                self.session_id = Some(event.session_id.clone());
            },
            Some(session_id) => {
                if &event.session_id != session_id {
                    return Err(corrupt_log(
                        path,
                        line_number,
                        format!(
                            "event belongs to session {}, expected {}",
                            event.session_id, session_id
                        ),
                    ));
                }
                if matches!(event.payload, DurableEventPayload::SessionStarted(_)) {
                    return Err(corrupt_log(
                        path,
                        line_number,
                        "SessionStarted may only appear at seq 0",
                    ));
                }
            },
        }

        self.next_seq += 1;
        Ok(())
    }

    fn finish(self, path: &Path) -> Result<SessionId, StorageError> {
        self.session_id
            .ok_or_else(|| StorageError::CorruptLog(format!("{} is empty", path.display())))
    }
}

fn corrupt_log(path: &Path, line_number: usize, message: impl Into<String>) -> StorageError {
    StorageError::CorruptLog(format!(
        "{}:{}: {}",
        path.display(),
        line_number,
        message.into()
    ))
}

fn corrupt_indexed_event(
    path: &Path,
    expected_seq: u64,
    expected_session: &SessionId,
    event: &StoredEvent,
) -> StorageError {
    if event.seq != expected_seq {
        corrupt_log(
            path,
            0,
            format!("expected seq {expected_seq}, got {}", event.seq),
        )
    } else if &event.session_id != expected_session {
        corrupt_log(
            path,
            0,
            format!(
                "event belongs to session {}, expected {expected_session}",
                event.session_id
            ),
        )
    } else if matches!(event.payload, DurableEventPayload::SessionStarted(_)) {
        corrupt_log(path, 0, "SessionStarted may only appear at seq 0")
    } else {
        corrupt_log(path, 0, "invalid event record")
    }
}

fn unsupported_event_format(path: &Path, line: usize, input: &str) -> Option<StorageError> {
    #[derive(Deserialize)]
    struct EventTag {
        #[serde(rename = "type")]
        kind: String,
    }

    let record: serde_json::Value = serde_json::from_str(input).ok()?;
    let found = record
        .get("format_version")
        .map(u32::deserialize)
        .transpose()
        .ok()?;
    if found == Some(EVENT_FORMAT_VERSION) {
        return None;
    }

    record.get("seq")?.as_u64()?;
    let event = EventEnvelope::<EventTag>::deserialize(&record).ok()?;
    if event.id.as_str().is_empty()
        || event.session_id.as_str().is_empty()
        || event.payload.kind.is_empty()
    {
        return None;
    }
    Some(StorageError::UnsupportedEventFormat {
        path: path.to_path_buf(),
        line,
        found,
    })
}

fn parse_event_line(
    path: &Path,
    line_number: usize,
    line: &str,
) -> Result<StoredEvent, StorageError> {
    let trimmed = line.trim();
    let event = serde_json::from_str::<StoredEvent>(trimmed).map_err(|error| {
        if let Some(error) = unsupported_event_format(path, line_number, trimmed) {
            return error;
        }
        let preview = if trimmed.len() > 100 {
            format!("{}...", utf8_prefix(trimmed, 100))
        } else {
            trimmed.to_string()
        };
        StorageError::CorruptLog(format!(
            "failed to parse event at {}:{} (content: '{}'): {}",
            path.display(),
            line_number,
            preview,
            error
        ))
    })?;
    validate_event(&event, line_number, path)?;
    Ok(event)
}

struct ScanResult {
    session_id: SessionId,
    next_seq: u64,
    committed_end: u64,
    saw_incomplete_tail: bool,
    offsets: SparseOffsetIndex,
}

fn scan_events_from_file(
    file: &mut File,
    path: &Path,
    max_bytes: Option<u64>,
    mut visit: impl FnMut(StoredEvent) -> Result<bool, StorageError>,
) -> Result<ScanResult, StorageError> {
    file.seek(SeekFrom::Start(0)).map_err(StorageError::Io)?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER_BYTES,
        (&*file).take(max_bytes.unwrap_or(u64::MAX)),
    );
    let mut validator = EventStreamValidator::default();
    let mut offsets = SparseOffsetIndex::new();
    let mut line_number = 0usize;
    let mut byte_offset = 0u64;
    let mut committed_end = 0u64;
    let mut saw_incomplete_tail = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let record_start = byte_offset;
        let bytes_read = reader.read_until(b'\n', &mut line).map_err(|e| {
            StorageError::Io(std::io::Error::new(e.kind(), enhance_read_error(path, e)))
        })?;
        if bytes_read == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            tracing::warn!(
                path = %path.display(),
                discarded_bytes = bytes_read,
                "ignored incomplete trailing event log record while scanning"
            );
            saw_incomplete_tail = true;
            break;
        }
        byte_offset = byte_offset.saturating_add(bytes_read as u64);
        committed_end = byte_offset;
        let line_str = std::str::from_utf8(&line)
            .map_err(|error| corrupt_log(path, line_number + 1, error.to_string()))?;
        if line_str.trim().is_empty() {
            continue;
        }
        line_number += 1;
        let event = parse_event_line(path, line_number, line_str)?;
        validator.observe(&event, line_number, path)?;
        offsets.record(event.seq, record_start);
        if !visit(event)? {
            let next_seq = validator.next_seq;
            let session_id = validator.finish(path)?;
            return Ok(ScanResult {
                session_id,
                next_seq,
                committed_end,
                saw_incomplete_tail,
                offsets,
            });
        }
    }
    let next_seq = validator.next_seq;
    let session_id = validator.finish(path)?;
    Ok(ScanResult {
        session_id,
        next_seq,
        committed_end,
        saw_incomplete_tail,
        offsets,
    })
}

fn replay_events_from_file(
    file: &mut File,
    path: &Path,
    max_bytes: Option<u64>,
    after_seq: Option<u64>,
    max_events: Option<usize>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if max_events == Some(0) {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    scan_events_from_file(file, path, max_bytes, |event| {
        if after_seq.is_none_or(|seq| event.seq > seq) {
            events.push(event);
        }
        Ok(!max_events.is_some_and(|limit| events.len() >= limit))
    })?;
    Ok(events)
}

fn replay_events_at_path(
    path: &Path,
    max_bytes: Option<u64>,
    after_seq: Option<u64>,
    max_events: Option<usize>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if max_events == Some(0) {
        return Ok(Vec::new());
    }
    let mut file = File::open(path).map_err(|e| {
        StorageError::Io(std::io::Error::new(e.kind(), enhance_open_error(path, e)))
    })?;
    replay_events_from_file(&mut file, path, max_bytes, after_seq, max_events)
}

fn replay_range_via_index(
    path: &Path,
    session_id: &SessionId,
    anchor_seq: u64,
    anchor_offset: u64,
    after_seq: u64,
    max_events: Option<usize>,
) -> Result<Option<Vec<StoredEvent>>, StorageError> {
    if max_events == Some(0) {
        return Ok(Some(Vec::new()));
    }
    let file = File::open(path).map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_open_error(path, error),
        ))
    })?;
    let file_len = file.metadata().map_err(StorageError::Io)?.len();
    if anchor_offset >= file_len {
        return Ok(None);
    }
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
    reader
        .seek(SeekFrom::Start(anchor_offset))
        .map_err(StorageError::Io)?;

    let mut line = Vec::new();
    let mut expected_seq = anchor_seq;
    let mut is_anchor = true;
    let mut events = Vec::new();

    loop {
        line.clear();
        let bytes_read = reader.read_until(b'\n', &mut line).map_err(|error| {
            StorageError::Io(std::io::Error::new(
                error.kind(),
                enhance_read_error(path, error),
            ))
        })?;
        if bytes_read == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            if is_anchor {
                return Ok(None);
            }
            tracing::warn!(
                path = %path.display(),
                discarded_bytes = bytes_read,
                "ignored incomplete trailing event log record while scanning"
            );
            break;
        }
        let line_str = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(error) => {
                if is_anchor {
                    return Ok(None);
                }
                return Err(corrupt_log(path, 0, error.to_string()));
            },
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }

        if expected_seq > after_seq {
            let event = match parse_event_line(path, 0, trimmed) {
                Ok(event) => event,
                Err(_) if is_anchor => return Ok(None),
                Err(error) => return Err(error),
            };
            if event.seq != expected_seq
                || &event.session_id != session_id
                || matches!(event.payload, DurableEventPayload::SessionStarted(_))
            {
                if is_anchor {
                    return Ok(None);
                }
                return Err(corrupt_indexed_event(
                    path,
                    expected_seq,
                    session_id,
                    &event,
                ));
            }
            is_anchor = false;
            events.push(event);
            if max_events.is_some_and(|limit| events.len() >= limit) {
                break;
            }
        } else {
            let header_valid =
                serde_json::from_str::<EventKindHeader<'_>>(trimmed).is_ok_and(|header| {
                    header.format_version == EVENT_FORMAT_VERSION
                        && header.seq == expected_seq
                        && header.session_id == session_id.as_str()
                        && (expected_seq == 0 || header.payload.kind != SESSION_STARTED_TYPE)
                });
            if !header_valid {
                if is_anchor {
                    return Ok(None);
                }
                let event = parse_event_line(path, 0, trimmed)?;
                return Err(corrupt_indexed_event(
                    path,
                    expected_seq,
                    session_id,
                    &event,
                ));
            }
            if expected_seq == 0 {
                let event = match parse_event_line(path, 1, trimmed) {
                    Ok(event) => event,
                    Err(_) if is_anchor => return Ok(None),
                    Err(error) => return Err(error),
                };
                if event.turn_id.is_some()
                    || !matches!(event.payload, DurableEventPayload::SessionStarted(_))
                {
                    if is_anchor {
                        return Ok(None);
                    }
                    return Err(corrupt_log(
                        path,
                        1,
                        "first event must be session-level SessionStarted",
                    ));
                }
            }
            is_anchor = false;
        }

        expected_seq = expected_seq
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("session event sequence overflow".into()))?;
    }

    if is_anchor {
        return Ok(None);
    }
    Ok(Some(events))
}

fn find_event_end_via_index(
    file: &mut File,
    committed_end: u64,
    session_id: &SessionId,
    target_seq: u64,
    anchor_seq: u64,
    anchor_offset: u64,
) -> Result<Option<u64>, StorageError> {
    if anchor_offset >= committed_end || target_seq < anchor_seq {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(anchor_offset))?;
    let mut reader = BufReader::with_capacity(
        READ_BUFFER_BYTES,
        (&*file).take(committed_end - anchor_offset),
    );
    let mut line = Vec::new();
    let mut pos = anchor_offset;
    let mut expected_seq = anchor_seq;
    loop {
        line.clear();
        let bytes_read = reader.read_until(b'\n', &mut line)?;
        if bytes_read == 0 || !line.ends_with(b"\n") {
            return Ok(None);
        }
        let next_pos = pos + bytes_read as u64;
        let Ok(line_str) = std::str::from_utf8(&line) else {
            return Ok(None);
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            pos = next_pos;
            continue;
        }
        let Ok(header) = serde_json::from_str::<RecordHeader<'_>>(trimmed) else {
            return Ok(None);
        };
        if header.format_version != EVENT_FORMAT_VERSION
            || header.seq != expected_seq
            || header.session_id != session_id.as_str()
        {
            return Ok(None);
        }
        if header.seq == target_seq {
            return Ok(Some(next_pos));
        }
        if header.seq > target_seq {
            return Ok(None);
        }
        expected_seq = expected_seq
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("session event sequence overflow".into()))?;
        pos = next_pos;
    }
}

fn replay_events_before_at_path(
    path: &Path,
    before_seq: Option<u64>,
    max_events: usize,
    seek_session: Option<&SessionId>,
    indexed_anchor: Option<(u64, u64)>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if max_events == 0 {
        return Ok(Vec::new());
    }
    let (mut file, committed_end) = open_reverse_scan(path)?;

    if let Some((before, session_id)) = before_seq.zip(seek_session) {
        let cursor_end = match indexed_anchor {
            Some((anchor_seq, anchor_offset)) => find_event_end_via_index(
                &mut file,
                committed_end,
                session_id,
                before,
                anchor_seq,
                anchor_offset,
            )?,
            None => None,
        };
        let cursor_end = match cursor_end {
            Some(end) => Some(end),
            None => find_event_end(&mut file, committed_end, session_id, before)?,
        };
        if let Some(cursor_end) = cursor_end {
            // Include the cursor record to verify the sequence and session at the join.
            let count = max_events.min(usize::try_from(before).unwrap_or(usize::MAX));
            if let Some(anchored_count) = count.checked_add(1) {
                let mut events =
                    collect_reverse_page(&mut file, path, cursor_end, None, anchored_count)?;
                if events.len() == anchored_count
                    && events
                        .last()
                        .is_some_and(|event| event.seq == before && &event.session_id == session_id)
                {
                    events.pop();
                    return Ok(events);
                }
            }
        }
    }

    collect_reverse_page(&mut file, path, committed_end, before_seq, max_events)
}

fn collect_reverse_page(
    file: &mut File,
    path: &Path,
    end: u64,
    before_seq: Option<u64>,
    max_events: usize,
) -> Result<Vec<StoredEvent>, StorageError> {
    let mut events = Vec::with_capacity(max_events);
    scan_events_reverse(file, path, end, |event| {
        if before_seq.is_none_or(|before| event.seq < before) {
            events.push(event);
        }
        events.len() < max_events
    })?;
    events.reverse();
    Ok(events)
}

fn find_event_end(
    file: &mut File,
    committed_end: u64,
    session_id: &SessionId,
    target_seq: u64,
) -> Result<Option<u64>, StorageError> {
    const MAX_PROBE_BYTES: u64 = 256 * 1024;

    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut low = 0;
    let mut high = committed_end;
    while low < high {
        let midpoint = low + (high - low) / 2;
        // Probe the record containing the midpoint. Both new bounds then land
        // on line boundaries, so a large record is never probed twice.
        let probe_floor = low.max(midpoint.saturating_sub(MAX_PROBE_BYTES));
        let start = match previous_line_end(reader.get_mut(), probe_floor, midpoint)? {
            Some(start) => start,
            None if probe_floor == low => low,
            None => return Ok(None),
        };
        reader.seek(SeekFrom::Start(start))?;
        line.clear();
        reader
            .by_ref()
            .take((high - start).min(MAX_PROBE_BYTES))
            .read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Ok(None);
        }
        let Ok(header) = serde_json::from_slice::<RecordHeader<'_>>(&line) else {
            return Ok(None);
        };
        if header.format_version != EVENT_FORMAT_VERSION || header.session_id != session_id.as_str()
        {
            return Ok(None);
        }

        let end = start + line.len() as u64;
        match header.seq.cmp(&target_seq) {
            std::cmp::Ordering::Less => low = end,
            std::cmp::Ordering::Greater => high = start,
            std::cmp::Ordering::Equal => return Ok(Some(end)),
        }
    }

    Ok(None)
}

fn open_reverse_scan(path: &Path) -> Result<(File, u64), StorageError> {
    let mut file = File::open(path).map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_open_error(path, error),
        ))
    })?;
    let file_len = file.metadata()?.len();
    let end = previous_line_end(&mut file, 0, file_len)?.unwrap_or(0);
    Ok((file, end))
}

fn scan_events_reverse(
    file: &mut File,
    path: &Path,
    mut position: u64,
    mut visit: impl FnMut(StoredEvent) -> bool,
) -> Result<(), StorageError> {
    const REVERSE_SCAN_CHUNK_BYTES: u64 = 64 * 1024;

    let mut newer_seq = None;
    let mut session_id = None;
    let mut visit_line = |line: &[u8]| -> Result<bool, StorageError> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(true);
        }
        let line = std::str::from_utf8(line).map_err(|error| {
            StorageError::CorruptLog(format!(
                "event at {} is not valid UTF-8: {error}",
                path.display()
            ))
        })?;
        let event = parse_event_line(path, 0, line)?;
        if let Some(expected_newer) = newer_seq
            && event.seq.checked_add(1) != Some(expected_newer)
        {
            return Err(corrupt_log(
                path,
                0,
                format!(
                    "expected reverse seq {}, got {}",
                    expected_newer.saturating_sub(1),
                    event.seq
                ),
            ));
        }
        if let Some(expected_session) = &session_id {
            if &event.session_id != expected_session {
                return Err(corrupt_log(
                    path,
                    0,
                    format!(
                        "event belongs to session {}, expected {}",
                        event.session_id, expected_session
                    ),
                ));
            }
        } else {
            session_id = Some(event.session_id.clone());
        }
        newer_seq = Some(event.seq);
        Ok(visit(event))
    };

    let mut buffer = vec![0; REVERSE_SCAN_CHUNK_BYTES as usize];
    let mut reversed_fragment = Vec::new();
    while position > 0 {
        let start = position.saturating_sub(REVERSE_SCAN_CHUNK_BYTES);
        let chunk = &mut buffer[..(position - start) as usize];
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(chunk))
            .map_err(StorageError::Io)?;

        let mut lines = chunk.rsplit(|byte| *byte == b'\n');
        let leading_fragment = if start == 0 { None } else { lines.next_back() };
        for line in lines {
            let should_continue = if reversed_fragment.is_empty() {
                visit_line(line)?
            } else {
                // Fragments arrive from the end of the record. Reverse once after assembly.
                reversed_fragment.extend(line.iter().rev());
                reversed_fragment.reverse();
                let should_continue = visit_line(&reversed_fragment)?;
                reversed_fragment.clear();
                should_continue
            };
            if !should_continue {
                return Ok(());
            }
        }

        if let Some(fragment) = leading_fragment {
            reversed_fragment.extend(fragment.iter().rev());
        }
        position = start;
    }

    Ok(())
}

fn previous_line_end(
    file: &mut File,
    lower_bound: u64,
    mut position: u64,
) -> Result<Option<u64>, StorageError> {
    const CHUNK_BYTES: usize = 8 * 1024;
    let mut buffer = [0; CHUNK_BYTES];
    while position > lower_bound {
        let start = position.saturating_sub(CHUNK_BYTES as u64).max(lower_bound);
        let chunk = &mut buffer[..(position - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        if let Some(newline) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(Some(start + newline as u64 + 1));
        }
        position = start;
    }
    Ok(None)
}

fn tool_settlements_after_via_index(
    path: &Path,
    session_id: &SessionId,
    anchor_seq: u64,
    anchor_offset: u64,
    after_seq: u64,
    call_ids: &mut HashSet<ToolCallId>,
) -> Result<Option<Vec<StoredEvent>>, StorageError> {
    let file = File::open(path).map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_open_error(path, error),
        ))
    })?;
    let file_len = file.metadata().map_err(StorageError::Io)?.len();
    if anchor_offset >= file_len {
        return Ok(None);
    }
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
    reader
        .seek(SeekFrom::Start(anchor_offset))
        .map_err(StorageError::Io)?;

    let mut line = Vec::new();
    let mut expected_seq = anchor_seq;
    let mut is_anchor = true;
    let mut settlements = Vec::new();

    loop {
        line.clear();
        let bytes_read = reader.read_until(b'\n', &mut line).map_err(|error| {
            StorageError::Io(std::io::Error::new(
                error.kind(),
                enhance_read_error(path, error),
            ))
        })?;
        if bytes_read == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            if is_anchor {
                return Ok(None);
            }
            tracing::warn!(
                path = %path.display(),
                discarded_bytes = bytes_read,
                "ignored incomplete trailing event log record while scanning"
            );
            break;
        }
        let line_str = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(error) => {
                if is_anchor {
                    return Ok(None);
                }
                return Err(corrupt_log(path, 0, error.to_string()));
            },
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }

        let header = match serde_json::from_str::<EventKindHeader<'_>>(trimmed) {
            Ok(header) => header,
            Err(_) if is_anchor => return Ok(None),
            Err(_) => {
                let event = parse_event_line(path, 0, trimmed)?;
                return Err(corrupt_indexed_event(
                    path,
                    expected_seq,
                    session_id,
                    &event,
                ));
            },
        };
        if header.format_version != EVENT_FORMAT_VERSION
            || header.seq != expected_seq
            || header.session_id != session_id.as_str()
            || (expected_seq > 0 && header.payload.kind == SESSION_STARTED_TYPE)
        {
            if is_anchor {
                return Ok(None);
            }
            let event = parse_event_line(path, 0, trimmed)?;
            return Err(corrupt_indexed_event(
                path,
                expected_seq,
                session_id,
                &event,
            ));
        }

        if expected_seq == 0 {
            let event = match parse_event_line(path, 1, trimmed) {
                Ok(event) => event,
                Err(_) if is_anchor => return Ok(None),
                Err(error) => return Err(error),
            };
            if event.turn_id.is_some()
                || !matches!(event.payload, DurableEventPayload::SessionStarted(_))
            {
                if is_anchor {
                    return Ok(None);
                }
                return Err(corrupt_log(
                    path,
                    1,
                    "first event must be session-level SessionStarted",
                ));
            }
        }
        is_anchor = false;

        if header.seq > after_seq && header.payload.kind == TOOL_CALL_SETTLED_TYPE {
            let event = parse_event_line(path, 0, trimmed)?;
            if let DurableEventPayload::ToolCallSettled { call_id, .. } = &event.payload
                && call_ids.remove(call_id)
            {
                settlements.push(event);
                if call_ids.is_empty() {
                    break;
                }
            }
        }

        expected_seq = expected_seq
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("session event sequence overflow".into()))?;
    }

    if is_anchor {
        return Ok(None);
    }
    Ok(Some(settlements))
}

fn read_summary_from_file(
    file: &mut File,
    path: &Path,
    session_id: SessionId,
    max_bytes: Option<u64>,
) -> Result<SessionSummary, StorageError> {
    let mut projection = SessionSummaryProjection::new(session_id);
    scan_events_from_file(file, path, max_bytes, |event| {
        projection
            .apply(&event)
            .map_err(|error| StorageError::CorruptLog(format!("{}: {error}", path.display())))?;
        Ok(true)
    })?;
    projection
        .into_summary()
        .map_err(|error| StorageError::CorruptLog(format!("{}: {error}", path.display())))
}

// ── Write-side state ──────────────────────────────────────────────────────────

#[cfg(test)]
static FAIL_NEXT_OPEN_SYNC_PATHS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

struct WriterState {
    writer: File,
    session_id: SessionId,
    next_seq: u64,
    committed_len: u64,
    path: PathBuf,
    dirty: bool,
    poisoned: Option<String>,
    encode_buf: Vec<u8>,
    #[cfg(windows)]
    change_time_frozen: bool,
    #[cfg(any(test, feature = "testing"))]
    fail_next_sync: bool,
}

#[cfg(windows)]
fn set_file_change_time_mode(file: &File, change_time: i64) -> bool {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
    };

    let info = FILE_BASIC_INFO {
        ChangeTime: change_time,
        ..Default::default()
    };
    // SAFETY: `info` is a valid initialized `FILE_BASIC_INFO` buffer and `file` owns the handle.
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileBasicInfo,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        ) != 0
    }
}

/// 抑制 NTFS 在已刷盘句柄关闭时自动刷新 `ChangeTime`,避免刚写入的 `settled-session.json` 印记在
/// `CloseHandle` 后失效。
#[cfg(windows)]
fn freeze_change_time_after_sync(file: &File) -> bool {
    set_file_change_time_mode(file, -1)
}

#[cfg(windows)]
fn unfreeze_change_time_before_write(file: &File) {
    let _ = set_file_change_time_mode(file, -2);
}

impl WriterState {
    fn append_stored_batch(
        &mut self,
        events: &[StoredEvent],
    ) -> Result<Vec<(u64, u64)>, StorageError> {
        if events.is_empty() {
            return Err(StorageError::InvalidEvent(
                "event log batch cannot be empty".into(),
            ));
        }

        let mut encoded = std::mem::take(&mut self.encode_buf);
        encoded.clear();
        let mut pending_offsets = Vec::new();
        let mut next_seq = self.next_seq;
        let encode_result = (|| -> Result<(), StorageError> {
            for event in events {
                if event.seq != next_seq {
                    return Err(StorageError::InvalidEvent(format!(
                        "event log expected seq {next_seq}, got {}",
                        event.seq
                    )));
                }
                if event.session_id != self.session_id {
                    return Err(StorageError::InvalidEvent(format!(
                        "cannot append event for session {} to log for {}",
                        event.session_id, self.session_id
                    )));
                }
                if matches!(event.payload, DurableEventPayload::SessionStarted(_)) {
                    return Err(StorageError::InvalidEvent(
                        "SessionStarted may only be written while creating a log".into(),
                    ));
                }
                if event.seq.is_multiple_of(OFFSET_INDEX_STRIDE) {
                    pending_offsets.push((
                        event.seq,
                        self.committed_len.saturating_add(encoded.len() as u64),
                    ));
                }
                serde_json::to_writer(&mut encoded, event)?;
                encoded.push(b'\n');
                next_seq = next_seq.checked_add(1).ok_or_else(|| {
                    StorageError::CorruptLog("session event sequence overflow".into())
                })?;
            }
            Ok(())
        })();

        let result = encode_result.and_then(|()| self.write_committed_record(&encoded));
        if encoded.capacity() > MAX_RETAINED_WRITE_BUFFER_BYTES {
            encoded = Vec::new();
        }
        self.encode_buf = encoded;
        result?;

        self.next_seq = next_seq;
        self.dirty = true;
        Ok(pending_offsets)
    }

    fn write_committed_record(&mut self, encoded: &[u8]) -> Result<(), StorageError> {
        if let Some(reason) = &self.poisoned {
            return Err(StorageError::Io(std::io::Error::other(format!(
                "event log writer is unavailable after failed recovery: {reason}"
            ))));
        }

        #[cfg(windows)]
        if self.change_time_frozen {
            unfreeze_change_time_before_write(&self.writer);
            self.change_time_frozen = false;
        }

        let committed_len = self.committed_len;
        if let Err(write_error) = self.writer.write_all(encoded) {
            if let Err(rollback_error) = self.rollback_partial_write(committed_len) {
                let reason = format!(
                    "write failed: {write_error}; rollback to {committed_len} bytes failed: \
                     {rollback_error}"
                );
                self.poisoned = Some(reason.clone());
                return Err(StorageError::Io(std::io::Error::new(
                    write_error.kind(),
                    reason,
                )));
            }
            return Err(StorageError::Io(std::io::Error::new(
                write_error.kind(),
                format!(
                    "failed to append event log '{}'; partial write was rolled back: {write_error}",
                    self.path.display()
                ),
            )));
        }
        self.committed_len = self.committed_len.saturating_add(encoded.len() as u64);
        Ok(())
    }

    fn rollback_partial_write(&mut self, committed_len: u64) -> std::io::Result<()> {
        self.writer.set_len(committed_len)?;
        self.writer.seek(SeekFrom::Start(committed_len))?;
        self.committed_len = committed_len;
        Ok(())
    }

    fn flush_and_sync(&mut self) -> Result<(), StorageError> {
        if !self.dirty {
            return Ok(());
        }
        #[cfg(any(test, feature = "testing"))]
        if std::mem::take(&mut self.fail_next_sync) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected fsync failure",
            )));
        }
        self.writer.sync_all().map_err(|e| {
            StorageError::Io(std::io::Error::new(
                e.kind(),
                enhance_sync_error(&self.path, e),
            ))
        })?;
        #[cfg(windows)]
        {
            self.change_time_frozen = freeze_change_time_after_sync(&self.writer);
        }
        self.dirty = false;
        Ok(())
    }
}

// ── EventLog ──────────────────────────────────────────────────────────────────

pub(crate) enum AppendAndSyncError {
    Append(StorageError),
    Sync(StorageError),
}

fn create_at_path(
    path: PathBuf,
    initial_event: DurableEvent,
) -> Result<(WriterState, StoredEvent, Option<LogStamp>), StorageError> {
    if initial_event.turn_id.is_some()
        || !matches!(
            initial_event.payload,
            DurableEventPayload::SessionStarted(_)
        )
    {
        return Err(StorageError::InvalidEvent(
            "event log creation requires a session-level SessionStarted event".into(),
        ));
    }
    let session_id = initial_event.session_id.clone();
    let stored_event = StoredEvent::new(0, initial_event);
    let mut writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| {
            StorageError::Io(std::io::Error::new(e.kind(), enhance_open_error(&path, e)))
        })?;
    let mut encoded = serde_json::to_vec(&stored_event)?;
    encoded.push(b'\n');
    writer.write_all(&encoded)?;
    writer.sync_all().map_err(|e| {
        StorageError::Io(std::io::Error::new(e.kind(), enhance_sync_error(&path, e)))
    })?;
    #[cfg(windows)]
    let change_time_frozen = freeze_change_time_after_sync(&writer);
    let committed_len = encoded.len() as u64;
    let stamp = LogStamp::from_file(&writer, Some(committed_len));
    Ok((
        WriterState {
            writer,
            session_id,
            next_seq: 1,
            committed_len,
            path,
            dirty: false,
            poisoned: None,
            encode_buf: Vec::new(),
            #[cfg(windows)]
            change_time_frozen,
            #[cfg(any(test, feature = "testing"))]
            fail_next_sync: false,
        },
        stored_event,
        stamp,
    ))
}

/// 进程之前可能经历过结果不确定的 fsync；在本进程确认落盘前不得重放既有记录。
fn open_and_sync_existing_log(path: &Path) -> Result<(File, u64), StorageError> {
    #[cfg(test)]
    if take_fail_next_open_sync(path) {
        return Err(StorageError::Io(std::io::Error::other(
            "injected fsync failure",
        )));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| {
            StorageError::Io(std::io::Error::new(
                error.kind(),
                enhance_open_error(path, error),
            ))
        })?;
    let confirmed_len = file.metadata().map_err(StorageError::Io)?.len();
    file.sync_all().map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_sync_error(path, error),
        ))
    })?;
    Ok((file, confirmed_len))
}

fn finish_open_writer_state(
    mut file: File,
    path: PathBuf,
    confirmed_len: u64,
    scan: ScanResult,
) -> Result<WriterState, StorageError> {
    #[cfg(windows)]
    let mut change_time_frozen = false;
    if scan.saw_incomplete_tail {
        file.set_len(scan.committed_end).map_err(StorageError::Io)?;
        file.sync_all().map_err(StorageError::Io)?;
        #[cfg(windows)]
        {
            change_time_frozen = freeze_change_time_after_sync(&file);
        }
        tracing::warn!(
            path = %path.display(),
            discarded_bytes = confirmed_len.saturating_sub(scan.committed_end),
            "discarded incomplete trailing event log record"
        );
    }
    file.seek(SeekFrom::Start(scan.committed_end))
        .map_err(StorageError::Io)?;
    Ok(WriterState {
        writer: file,
        session_id: scan.session_id,
        next_seq: scan.next_seq,
        committed_len: scan.committed_end,
        path,
        dirty: false,
        poisoned: None,
        encode_buf: Vec::new(),
        #[cfg(windows)]
        change_time_frozen,
        #[cfg(any(test, feature = "testing"))]
        fail_next_sync: false,
    })
}

fn open_with_projection_at_path(
    dir: PathBuf,
    path: PathBuf,
    expected_session_id: SessionId,
) -> Result<(WriterState, SparseOffsetIndex, SessionReadModel, bool), StorageError> {
    let (mut file, confirmed_len) = open_and_sync_existing_log(&path)?;
    let stamp_before = LogStamp::from_file(&file, Some(confirmed_len));
    let mut projection = SessionReadModelProjection::new(expected_session_id);
    let mut scan = scan_events_from_file(&mut file, &path, Some(confirmed_len), |event| {
        projection
            .apply(&event)
            .map_err(|error| StorageError::CorruptLog(error.to_string()))?;
        Ok(true)
    })?;
    let model = projection
        .into_model()
        .map_err(|error| StorageError::CorruptLog(error.to_string()))?;
    let offsets = std::mem::replace(&mut scan.offsets, SparseOffsetIndex::new());
    let saw_incomplete_tail = scan.saw_incomplete_tail;
    let committed_end = scan.committed_end;
    let state = finish_open_writer_state(file, path, confirmed_len, scan)?;

    let settled_recorded = if !model.needs_startup_repair() {
        let stamp_after = LogStamp::from_file(&state.writer, Some(committed_end));
        if let Some(stamp) = stamp_after
            && (saw_incomplete_tail || stamp_before.as_ref() == Some(&stamp))
        {
            settled_session::write_if_stale_blocking(&dir, stamp, model.to_summary())
        } else {
            false
        }
    } else {
        false
    };

    Ok((state, offsets, model, settled_recorded))
}

#[cfg(test)]
fn take_fail_next_open_sync(path: &Path) -> bool {
    FAIL_NEXT_OPEN_SYNC_PATHS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path)
}

/// 追加式 JSONL 事件日志，无空闲后台任务，仅在写路径使用阻塞线程池。
pub(crate) struct EventLog {
    path: Arc<PathBuf>,
    session_id: SessionId,
    write_lane: tokio::sync::Mutex<()>,
    state: Arc<Mutex<Option<WriterState>>>,
    next_seq: Arc<AtomicU64>,
    offsets: Arc<RwLock<SparseOffsetIndex>>,
}

impl Drop for EventLog {
    fn drop(&mut self) {
        let taken = {
            let mut guard = self.state.lock();
            match guard.as_ref() {
                None => None,
                Some(writer) if !writer.dirty => {
                    drop(guard.take());
                    None
                },
                Some(_) => guard.take(),
            }
        };
        let Some(mut writer) = taken else {
            return;
        };
        let path = Arc::clone(&self.path);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                if let Err(error) = writer.flush_and_sync() {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "failed to flush event log on drop"
                    );
                }
            });
        } else if let Err(error) = writer.flush_and_sync() {
            tracing::warn!(
                path = %path.display(),
                %error,
                "failed to flush event log on drop"
            );
        }
    }
}

impl EventLog {
    /// 创建新事件日志文件并提交初始 `SessionStarted` 事件。
    pub(crate) async fn create(
        path: PathBuf,
        initial_event: DurableEvent,
    ) -> Result<(Self, StoredEvent, Option<LogStamp>), StorageError> {
        let (state, stored_event, stamp) =
            spawn_blocking_storage("event log", move || create_at_path(path, initial_event))
                .await?;
        Ok((
            Self::from_parts(state, SparseOffsetIndex::with_initial_zero()),
            stored_event,
            stamp,
        ))
    }

    /// 单句柄冷打开现有事件日志并流式构建 `SessionReadModel`。
    pub(crate) async fn open_with_projection(
        dir: PathBuf,
        path: PathBuf,
        expected_session_id: SessionId,
    ) -> Result<(Self, SessionReadModel, bool), StorageError> {
        let (state, offsets, model, settled_recorded) =
            spawn_blocking_storage("event log", move || {
                open_with_projection_at_path(dir, path, expected_session_id)
            })
            .await?;
        Ok((Self::from_parts(state, offsets), model, settled_recorded))
    }

    pub(crate) async fn replay_read_only_range(
        path: PathBuf,
        after_seq: Option<u64>,
        max_events: Option<usize>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        spawn_blocking_storage("event log", move || {
            let (mut file, confirmed_len) = open_and_sync_existing_log(&path)?;
            replay_events_from_file(&mut file, &path, Some(confirmed_len), after_seq, max_events)
        })
        .await
    }

    fn from_parts(state: WriterState, offsets: SparseOffsetIndex) -> Self {
        let path = Arc::new(state.path.clone());
        let session_id = state.session_id.clone();
        let next_seq = Arc::new(AtomicU64::new(state.next_seq));
        Self {
            path,
            session_id,
            write_lane: tokio::sync::Mutex::new(()),
            state: Arc::new(Mutex::new(Some(state))),
            next_seq,
            offsets: Arc::new(RwLock::new(offsets)),
        }
    }

    async fn with_writer_state<R>(
        &self,
        op: impl FnOnce(
            &mut WriterState,
            &AtomicU64,
            &RwLock<SparseOffsetIndex>,
        ) -> Result<R, StorageError>
        + Send
        + 'static,
    ) -> Result<R, StorageError>
    where
        R: Send + 'static,
    {
        let _write_guard = self.write_lane.lock().await;
        let state = Arc::clone(&self.state);
        let next_seq = Arc::clone(&self.next_seq);
        let offsets = Arc::clone(&self.offsets);
        let path = Arc::clone(&self.path);
        spawn_blocking_storage("event log", move || {
            let mut guard = state.lock();
            let Some(writer) = guard.as_mut() else {
                return Err(StorageError::Io(std::io::Error::other(format!(
                    "event log '{}' writer is closed",
                    path.display()
                ))));
            };
            op(writer, &next_seq, &offsets)
        })
        .await
    }

    /// 追加已通过 projection 校验的事件批次，不重建或克隆载荷。
    pub(crate) async fn append_prepared_batch(
        &self,
        batch: PreparedProjectionBatch,
    ) -> Result<PreparedProjectionBatch, StorageError> {
        self.with_writer_state(move |writer, next_seq, offsets| {
            let pending_offsets = writer.append_stored_batch(batch.events())?;
            next_seq.store(writer.next_seq, Ordering::Release);
            record_offsets(offsets, &pending_offsets);
            Ok(batch)
        })
        .await
    }

    /// 在单次阻塞任务中完成追加、挂起 marker 登记和 fsync，保持取消安全。
    pub(crate) async fn append_prepared_batch_and_sync(
        &self,
        batch: PreparedProjectionBatch,
        on_appended: impl FnOnce(PreparedProjectionBatch) + Send + 'static,
    ) -> Result<(), AppendAndSyncError> {
        let _write_guard = self.write_lane.lock().await;
        let state = Arc::clone(&self.state);
        let next_seq = Arc::clone(&self.next_seq);
        let offsets = Arc::clone(&self.offsets);
        let path = Arc::clone(&self.path);
        spawn_blocking_storage("event log", move || {
            let mut guard = state.lock();
            let Some(writer) = guard.as_mut() else {
                return Ok(Err(AppendAndSyncError::Append(StorageError::Io(
                    std::io::Error::other(format!(
                        "event log '{}' writer is closed",
                        path.display()
                    )),
                ))));
            };
            let pending_offsets = match writer.append_stored_batch(batch.events()) {
                Ok(pending_offsets) => pending_offsets,
                Err(error) => return Ok(Err(AppendAndSyncError::Append(error))),
            };
            next_seq.store(writer.next_seq, Ordering::Release);
            record_offsets(&offsets, &pending_offsets);
            on_appended(batch);
            if let Err(error) = writer.flush_and_sync() {
                return Ok(Err(AppendAndSyncError::Sync(error)));
            }
            Ok(Ok(()))
        })
        .await
        .map_err(AppendAndSyncError::Append)?
    }

    /// 从头重放全部事件。
    pub(crate) async fn replay_all(&self) -> Result<Vec<StoredEvent>, StorageError> {
        let path = (*self.path).clone();
        spawn_blocking_storage("event log", move || {
            replay_events_at_path(&path, None, None, None)
        })
        .await
    }

    /// 从头重放最多 `max_events` 条事件。
    pub(crate) async fn replay_from_start_limited(
        &self,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let path = (*self.path).clone();
        spawn_blocking_storage("event log", move || {
            replay_events_at_path(&path, None, None, Some(max_events))
        })
        .await
    }

    /// 重放位于可选排他上界之前的最新事件。
    ///
    /// 调用方在读锁保护下确保日志自打开校验后不会被并发追加。
    pub(crate) async fn replay_before_limited(
        &self,
        before_seq: Option<u64>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let path = (*self.path).clone();
        let latest_seq = self.count().saturating_sub(1);
        let seek_session = before_seq
            .is_some_and(|before| latest_seq.saturating_sub(before) > max_events.max(64) as u64)
            .then(|| self.session_id.clone());
        let indexed_anchor = if seek_session.is_some() {
            before_seq.and_then(|before| self.offsets.read().floor_offset(before))
        } else {
            None
        };
        spawn_blocking_storage("event log", move || {
            replay_events_before_at_path(
                &path,
                before_seq,
                max_events,
                seek_session.as_ref(),
                indexed_anchor,
            )
        })
        .await
    }

    pub(crate) async fn tool_settlements_after(
        &self,
        after_seq: u64,
        mut call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let path = (*self.path).clone();
        let session_id = self.session_id.clone();
        let anchor = self.offsets.read().floor_offset(after_seq);
        spawn_blocking_storage("event log", move || {
            if let Some((anchor_seq, anchor_offset)) = anchor
                && let Some(settlements) = tool_settlements_after_via_index(
                    &path,
                    &session_id,
                    anchor_seq,
                    anchor_offset,
                    after_seq,
                    &mut call_ids,
                )?
            {
                return Ok(settlements);
            }

            let mut settlements = Vec::new();
            let (mut file, committed_end) = open_reverse_scan(&path)?;
            scan_events_reverse(&mut file, &path, committed_end, |event| {
                if event.seq <= after_seq {
                    return false;
                }
                if let DurableEventPayload::ToolCallSettled { call_id, .. } = &event.payload
                    && call_ids.remove(call_id)
                {
                    settlements.push(event);
                }
                !call_ids.is_empty()
            })?;
            Ok(settlements)
        })
        .await
    }

    /// 重放 `seq` 之后的所有事件。
    pub(crate) async fn replay_after(&self, seq: u64) -> Result<Vec<StoredEvent>, StorageError> {
        let path = (*self.path).clone();
        let session_id = self.session_id.clone();
        let anchor = self
            .count()
            .checked_sub(1)
            .and_then(|latest_seq| self.offsets.read().floor_offset(seq.min(latest_seq)));
        spawn_blocking_storage("event log", move || {
            if let Some((anchor_seq, anchor_offset)) = anchor
                && let Some(events) = replay_range_via_index(
                    &path,
                    &session_id,
                    anchor_seq,
                    anchor_offset,
                    seq,
                    None,
                )?
            {
                return Ok(events);
            }
            replay_events_at_path(&path, None, Some(seq), None)
        })
        .await
    }

    /// 重放 `seq` 之后最多 `max_events` 条事件。
    pub(crate) async fn replay_after_limited(
        &self,
        seq: u64,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        if max_events == 0 {
            return Ok(Vec::new());
        }

        let path = (*self.path).clone();
        let session_id = self.session_id.clone();
        let anchor = self
            .count()
            .checked_sub(1)
            .and_then(|latest_seq| self.offsets.read().floor_offset(seq.min(latest_seq)));
        spawn_blocking_storage("event log", move || {
            if let Some((anchor_seq, anchor_offset)) = anchor
                && let Some(events) = replay_range_via_index(
                    &path,
                    &session_id,
                    anchor_seq,
                    anchor_offset,
                    seq,
                    Some(max_events),
                )?
            {
                return Ok(events);
            }

            replay_events_at_path(&path, None, Some(seq), Some(max_events))
        })
        .await
    }

    /// 无锁读取事件总数。
    pub(crate) fn count(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }

    /// 若存在未同步写入则执行 fsync。
    pub(crate) async fn force_sync(&self) -> Result<(), StorageError> {
        self.with_writer_state(|writer, _, _| writer.flush_and_sync())
            .await
    }

    /// 刷盘并同步关闭底层文件句柄。
    pub(crate) async fn close(&self) {
        let _write_guard = self.write_lane.lock().await;
        let state = Arc::clone(&self.state);
        let path = Arc::clone(&self.path);
        if let Err(error) = spawn_blocking_storage("event log close", move || {
            if let Some(mut writer) = state.lock().take() {
                let result = writer.flush_and_sync();
                drop(writer);
                result?;
            }
            Ok(())
        })
        .await
        {
            tracing::warn!(
                path = %path.display(),
                %error,
                "failed to flush event log on writer close"
            );
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn fail_next_sync(&self) -> Result<(), StorageError> {
        self.with_writer_state(|writer, _, _| {
            writer.fail_next_sync = true;
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_open_sync_for_testing(path: PathBuf) {
        FAIL_NEXT_OPEN_SYNC_PATHS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path);
    }

    /// 直接从事件日志同步生成会话摘要及其同步后的文件印记。
    pub(crate) fn read_summary_with_stamp(
        path: &Path,
        session_id: SessionId,
    ) -> Result<Option<(Option<LogStamp>, SessionSummary)>, StorageError> {
        let (mut file, confirmed_len) = match open_and_sync_existing_log(path) {
            Ok(opened) => opened,
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let stamp = LogStamp::from_file(&file, Some(confirmed_len));
        let summary = read_summary_from_file(&mut file, path, session_id, Some(confirmed_len))?;
        Ok(Some((stamp, summary)))
    }
}

fn record_offsets(offsets: &RwLock<SparseOffsetIndex>, pending_offsets: &[(u64, u64)]) {
    if pending_offsets.is_empty() {
        return;
    }
    let mut index = offsets.write();
    for &(seq, offset) in pending_offsets {
        index.record(seq, offset);
    }
}

fn enhance_open_error(path: &Path, e: std::io::Error) -> String {
    match e.kind() {
        ErrorKind::PermissionDenied => format!(
            "permission denied: cannot open session file '{}'. Check file permissions or if \
             another process has locked it.",
            path.display()
        ),
        ErrorKind::NotFound => format!(
            "session file '{}' not found. The session may have been deleted.",
            path.display()
        ),
        _ => format!("failed to open session file '{}'", path.display()),
    }
}

fn enhance_read_error(path: &Path, e: std::io::Error) -> String {
    match e.kind() {
        ErrorKind::InvalidData => format!(
            "session file '{}' contains invalid UTF-8 data. The file may be corrupted. Consider \
             deleting this session.",
            path.display()
        ),
        ErrorKind::UnexpectedEof => format!(
            "unexpected end of session file '{}'. The file may be truncated or still being \
             written.",
            path.display()
        ),
        _ => format!(
            "failed to read session file '{}' (I/O error: {})",
            path.display(),
            e
        ),
    }
}

fn enhance_sync_error(path: &Path, e: std::io::Error) -> String {
    format!(
        "failed to sync event log '{}' to disk: {}",
        path.display(),
        e
    )
}

#[cfg(test)]
mod tests;
