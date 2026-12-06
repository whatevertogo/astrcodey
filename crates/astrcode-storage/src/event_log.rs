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
        atomic::{AtomicUsize, Ordering},
    },
};

use astrcode_core::{
    event::{DurableEvent, DurableEventPayload, EVENT_FORMAT_VERSION, EventEnvelope, StoredEvent},
    types::{SessionId, ToolCallId, utf8_prefix},
};
use astrcode_session_projection::{
    SessionReadModel, SessionReadModelProjection, SessionSummary, SessionSummaryProjection,
};
use parking_lot::RwLock;
use serde::Deserialize;

use crate::{
    StorageError,
    durable_write::spawn_blocking_storage,
    session_repo::{log_stamp::LogStamp, session_index::SearchTextCollector},
};

const READ_BUFFER_BYTES: usize = 64 * 1024;
const MAX_RETAINED_WRITE_BUFFER_BYTES: usize = 64 * 1024;
const OFFSET_INDEX_STRIDE: u64 = 64;
const SESSION_STARTED_TYPE: &str = "session_started";
const TOOL_CALL_SETTLED_TYPE: &str = "tool_call_settled";
/// 已回收 `.recycled/` 压缩日志最大解压字节上限（防 zip bomb）。
pub(crate) const MAX_DECOMPRESSED_RECYCLED_LOG_BYTES: u64 = 256 * 1024 * 1024;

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
    visit: impl FnMut(StoredEvent) -> Result<bool, StorageError>,
) -> Result<ScanResult, StorageError> {
    file.seek(SeekFrom::Start(0)).map_err(StorageError::Io)?;
    let reader = BufReader::with_capacity(
        READ_BUFFER_BYTES,
        (&*file).take(max_bytes.unwrap_or(u64::MAX)),
    );
    scan_events_from_reader(reader, path, visit)
}

fn scan_events_from_reader<R: BufRead>(
    mut reader: R,
    path: &Path,
    mut visit: impl FnMut(StoredEvent) -> Result<bool, StorageError>,
) -> Result<ScanResult, StorageError> {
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
            if e.kind() == ErrorKind::InvalidData {
                return corrupt_log(path, line_number + 1, e.to_string());
            }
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

fn replay_events_from_reader<R: BufRead>(
    reader: R,
    path: &Path,
    after_seq: Option<u64>,
    max_events: Option<usize>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if max_events == Some(0) {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    scan_events_from_reader(reader, path, |event| {
        if after_seq.is_none_or(|seq| event.seq > seq) {
            events.push(event);
        }
        Ok(!max_events.is_some_and(|limit| events.len() >= limit))
    })?;
    Ok(events)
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

enum IndexedScanStep {
    Continue,
    Stop,
    InvalidAnchor,
}

fn scan_indexed_lines_from_anchor<T>(
    path: &Path,
    valid_end_offset: u64,
    anchor_seq: u64,
    anchor_offset: u64,
    mut acc: T,
    mut visit: impl FnMut(&mut T, &str, u64, bool) -> Result<IndexedScanStep, StorageError>,
) -> Result<Option<T>, StorageError> {
    let mut file = File::open(path).map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_open_error(path, error),
        ))
    })?;
    let file_len = file.metadata().map_err(StorageError::Io)?.len();
    let scan_end = valid_end_offset.min(file_len);
    if anchor_offset >= scan_end {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(anchor_offset))
        .map_err(StorageError::Io)?;
    let mut reader =
        BufReader::with_capacity(READ_BUFFER_BYTES, (&file).take(scan_end - anchor_offset));

    let mut line = Vec::new();
    let mut expected_seq = anchor_seq;
    let mut is_anchor = true;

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

        match visit(&mut acc, trimmed, expected_seq, is_anchor)? {
            IndexedScanStep::InvalidAnchor => return Ok(None),
            IndexedScanStep::Continue => is_anchor = false,
            IndexedScanStep::Stop => {
                is_anchor = false;
                break;
            },
        }

        expected_seq = expected_seq
            .checked_add(1)
            .ok_or_else(|| StorageError::CorruptLog("session event sequence overflow".into()))?;
    }

    if is_anchor {
        return Ok(None);
    }
    Ok(Some(acc))
}

fn parse_and_validate_indexed_header<'a>(
    path: &Path,
    session_id: &SessionId,
    expected_seq: u64,
    is_anchor: bool,
    trimmed: &'a str,
) -> Result<Option<EventKindHeader<'a>>, StorageError> {
    let header = match serde_json::from_str::<EventKindHeader<'_>>(trimmed) {
        Ok(header)
            if header.format_version == EVENT_FORMAT_VERSION
                && header.seq == expected_seq
                && header.session_id == session_id.as_str()
                && (expected_seq == 0 || header.payload.kind != SESSION_STARTED_TYPE) =>
        {
            header
        },
        _ if is_anchor => return Ok(None),
        _ => {
            let event = parse_event_line(path, 0, trimmed)?;
            return Err(corrupt_indexed_event(
                path,
                expected_seq,
                session_id,
                &event,
            ));
        },
    };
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
    Ok(Some(header))
}

fn replay_range_via_index(
    path: &Path,
    session_id: &SessionId,
    max_bytes: u64,
    anchor_seq: u64,
    anchor_offset: u64,
    after_seq: u64,
    max_events: Option<usize>,
) -> Result<Option<Vec<StoredEvent>>, StorageError> {
    if max_events == Some(0) {
        return Ok(Some(Vec::new()));
    }
    scan_indexed_lines_from_anchor(
        path,
        max_bytes,
        anchor_seq,
        anchor_offset,
        Vec::new(),
        |events, trimmed, expected_seq, is_anchor| {
            if expected_seq > after_seq {
                let event = match parse_event_line(path, 0, trimmed) {
                    Ok(event) => event,
                    Err(_) if is_anchor => return Ok(IndexedScanStep::InvalidAnchor),
                    Err(error) => return Err(error),
                };
                if event.seq != expected_seq
                    || &event.session_id != session_id
                    || matches!(event.payload, DurableEventPayload::SessionStarted(_))
                {
                    if is_anchor {
                        return Ok(IndexedScanStep::InvalidAnchor);
                    }
                    return Err(corrupt_indexed_event(
                        path,
                        expected_seq,
                        session_id,
                        &event,
                    ));
                }
                events.push(event);
                if max_events.is_some_and(|limit| events.len() >= limit) {
                    return Ok(IndexedScanStep::Stop);
                }
            } else if parse_and_validate_indexed_header(
                path,
                session_id,
                expected_seq,
                is_anchor,
                trimmed,
            )?
            .is_none()
            {
                return Ok(IndexedScanStep::InvalidAnchor);
            }
            Ok(IndexedScanStep::Continue)
        },
    )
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
    max_bytes: Option<u64>,
    before_seq: Option<u64>,
    max_events: usize,
    seek_session: Option<&SessionId>,
    indexed_anchor: Option<(u64, u64)>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if max_events == 0 {
        return Ok(Vec::new());
    }
    let (mut file, committed_end) = open_reverse_scan(path, max_bytes)?;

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

fn open_reverse_scan(path: &Path, max_bytes: Option<u64>) -> Result<(File, u64), StorageError> {
    let mut file = File::open(path).map_err(|error| {
        StorageError::Io(std::io::Error::new(
            error.kind(),
            enhance_open_error(path, error),
        ))
    })?;
    let file_len = file.metadata()?.len();
    let scan_limit = max_bytes.map_or(file_len, |limit| limit.min(file_len));
    let end = previous_line_end(&mut file, 0, scan_limit)?.unwrap_or(0);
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
    max_bytes: u64,
    anchor_seq: u64,
    anchor_offset: u64,
    after_seq: u64,
    call_ids: &mut HashSet<ToolCallId>,
) -> Result<Option<Vec<StoredEvent>>, StorageError> {
    scan_indexed_lines_from_anchor(
        path,
        max_bytes,
        anchor_seq,
        anchor_offset,
        Vec::new(),
        |settlements, trimmed, expected_seq, is_anchor| {
            let Some(header) = parse_and_validate_indexed_header(
                path,
                session_id,
                expected_seq,
                is_anchor,
                trimmed,
            )?
            else {
                return Ok(IndexedScanStep::InvalidAnchor);
            };
            if header.seq > after_seq && header.payload.kind == TOOL_CALL_SETTLED_TYPE {
                let event = parse_event_line(path, 0, trimmed)?;
                if let DurableEventPayload::ToolCallSettled { call_id, .. } = &event.payload
                    && call_ids.remove(call_id)
                {
                    settlements.push(event);
                    if call_ids.is_empty() {
                        return Ok(IndexedScanStep::Stop);
                    }
                }
            }
            Ok(IndexedScanStep::Continue)
        },
    )
}

fn read_summary_and_search_text_from_file(
    file: &mut File,
    path: &Path,
    session_id: SessionId,
    max_bytes: Option<u64>,
) -> Result<(SessionSummary, String), StorageError> {
    let mut projection = SessionSummaryProjection::new(session_id);
    let mut search_text = SearchTextCollector::default();
    scan_events_from_file(file, path, max_bytes, |event| {
        search_text.observe(&event.payload);
        projection
            .apply(&event)
            .map_err(|error| StorageError::CorruptLog(format!("{}: {error}", path.display())))?;
        Ok(true)
    })?;
    let summary = projection
        .into_summary()
        .map_err(|error| StorageError::CorruptLog(format!("{}: {error}", path.display())))?;
    Ok((summary, search_text.finish()))
}

// ── Write-side state & SWMR coordination ──────────────────────────────────────

#[cfg(test)]
static FAIL_NEXT_OPEN_SYNC_PATHS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

/// 对外已发布（不可变）日志前缀的水印快照。
///
/// 不变式：磁盘上 `[0, committed_len)` 区间严格包含 `0..next_seq` 完整 `\n` 结尾的
/// JSONL 记录；写操作只会在 `>= committed_len` 处追加或回滚，绝不修改已发布前缀。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublishedWatermark {
    pub(crate) next_seq: u64,
    pub(crate) committed_len: u64,
}

/// 无锁活跃读句柄计数与关闭排空栅栏。
///
/// 不变式：
/// - 最高位 (`CLOSING`) 置位后拒绝新读者；
/// - 低位记录当前持有只读 `File` 句柄的活跃读者数量；
/// - 读路径与写路径完全无锁互斥，`close_and_drain` 仅在删除/回收会话前排空活跃读句柄。
struct ReaderGate {
    state: AtomicUsize,
    drained: tokio::sync::Notify,
}

struct ActiveReaderGuard {
    gate: Arc<ReaderGate>,
}

impl ReaderGate {
    const CLOSING: usize = 1 << (usize::BITS - 1);
    const COUNT_MASK: usize = !Self::CLOSING;

    fn new() -> Self {
        Self {
            state: AtomicUsize::new(0),
            drained: tokio::sync::Notify::new(),
        }
    }

    fn try_enter(self: &Arc<Self>) -> Option<ActiveReaderGuard> {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if (current & Self::CLOSING) != 0 {
                return None;
            }
            let next = current.checked_add(1)?;
            if (next & Self::CLOSING) != 0 {
                return None;
            }
            match self.state.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(ActiveReaderGuard {
                        gate: Arc::clone(self),
                    });
                },
                Err(observed) => current = observed,
            }
        }
    }

    fn begin_close(&self) {
        self.state.fetch_or(Self::CLOSING, Ordering::SeqCst);
    }

    async fn close_and_drain(&self) {
        self.begin_close();
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if (self.state.load(Ordering::SeqCst) & Self::COUNT_MASK) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for ActiveReaderGuard {
    fn drop(&mut self) {
        let prev = self.gate.state.fetch_sub(1, Ordering::SeqCst);
        if (prev & ReaderGate::CLOSING) != 0 && (prev & ReaderGate::COUNT_MASK) == 1 {
            self.gate.drained.notify_waiters();
        }
    }
}

struct WriterState {
    /// 按需打开的 OS 写句柄：冷打开后为 `None`；热写入及连续 `append_events_and_sync`
    /// 期间复用以避免 Windows 频繁开关句柄开销；在 `sync_durable_events` / `retry_uncertain_sync`
    /// / `close` 结清时立刻回收关闭。
    writer: Option<File>,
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

impl Drop for WriterState {
    fn drop(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(file) = self.writer.take() else {
            return;
        };
        let path = std::mem::take(&mut self.path);
        let flush = move || {
            if let Err(error) = file.sync_all() {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "failed to flush event log on drop"
                );
            } else {
                #[cfg(windows)]
                let _ = freeze_change_time_after_sync(&file);
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(flush);
        } else {
            flush();
        }
    }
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

/// 抑制 NTFS 在已刷盘句柄关闭时自动刷新 `ChangeTime`,避免刚写入 SQLite 索引的印记在
/// `CloseHandle` 后失效。
#[cfg(windows)]
fn freeze_change_time_after_sync(file: &File) -> bool {
    set_file_change_time_mode(file, -1)
}

#[cfg(windows)]
fn unfreeze_change_time_before_write(file: &File) {
    let _ = set_file_change_time_mode(file, -2);
}

/// 在已刷盘状态下采集文件印记并立刻关闭回收 OS 写句柄。
fn capture_stamp_and_close(file: File, path: &Path, committed_len: u64) -> Option<LogStamp> {
    #[cfg(windows)]
    {
        let frozen = freeze_change_time_after_sync(&file);
        let stamp = LogStamp::from_file(&file, Some(committed_len));
        drop(file);
        if frozen { stamp } else { LogStamp::read(path) }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        let stamp = LogStamp::from_file(&file, Some(committed_len));
        drop(file);
        stamp
    }
}

impl WriterState {
    fn ensure_open(&mut self) -> Result<&mut File, StorageError> {
        if let Some(ref mut file) = self.writer {
            return Ok(file);
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .map_err(|error| {
                StorageError::Io(std::io::Error::new(
                    error.kind(),
                    enhance_open_error(&self.path, error),
                ))
            })?;
        let actual_len = file.metadata().map_err(StorageError::Io)?.len();
        if actual_len != self.committed_len {
            return Err(StorageError::CorruptLog(format!(
                "event log '{}' length changed externally: expected {} bytes, found {} bytes",
                self.path.display(),
                self.committed_len,
                actual_len,
            )));
        }
        file.seek(SeekFrom::Start(self.committed_len))
            .map_err(StorageError::Io)?;
        #[cfg(windows)]
        {
            self.change_time_frozen = false;
        }
        Ok(self.writer.insert(file))
    }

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

        let committed_len = self.committed_len;
        #[cfg(windows)]
        let need_unfreeze = self.change_time_frozen;
        let file = self.ensure_open()?;
        #[cfg(windows)]
        if need_unfreeze {
            unfreeze_change_time_before_write(file);
        }
        let write_result = file.write_all(encoded);
        #[cfg(windows)]
        if need_unfreeze {
            self.change_time_frozen = false;
        }
        if let Err(write_error) = write_result {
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
        if let Some(file) = self.writer.as_mut() {
            file.set_len(committed_len)?;
            file.seek(SeekFrom::Start(committed_len))?;
        }
        if !self.dirty {
            self.writer = None;
            #[cfg(windows)]
            {
                self.change_time_frozen = false;
            }
        }
        self.committed_len = committed_len;
        Ok(())
    }

    fn flush_and_sync(&mut self, reclaim_handle: bool) -> Result<Option<LogStamp>, StorageError> {
        if !self.dirty {
            if reclaim_handle {
                self.writer = None;
                #[cfg(windows)]
                {
                    self.change_time_frozen = false;
                }
            }
            return Ok(None);
        }
        #[cfg(any(test, feature = "testing"))]
        if std::mem::take(&mut self.fail_next_sync) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected fsync failure",
            )));
        }
        let path = self.path.clone();
        self.ensure_open()?.sync_all().map_err(|e| {
            StorageError::Io(std::io::Error::new(e.kind(), enhance_sync_error(&path, e)))
        })?;
        let stamp = if reclaim_handle {
            #[cfg(windows)]
            {
                self.change_time_frozen = false;
            }
            self.writer
                .take()
                .and_then(|file| capture_stamp_and_close(file, &self.path, self.committed_len))
        } else if let Some(file) = self.writer.as_ref() {
            #[cfg(windows)]
            {
                self.change_time_frozen = freeze_change_time_after_sync(file);
            }
            LogStamp::from_file(file, Some(self.committed_len))
        } else {
            None
        };
        self.dirty = false;
        Ok(stamp)
    }
}

// ── EventLog & WriteHandle ────────────────────────────────────────────────────

fn writer_closed_error(path: &Path) -> StorageError {
    StorageError::Io(std::io::Error::other(format!(
        "event log '{}' writer is closed",
        path.display()
    )))
}

struct EventLogShared {
    path: PathBuf,
    published: RwLock<PublishedWatermark>,
    offsets: RwLock<SparseOffsetIndex>,
}

/// 单写者独占 RAII 写句柄。
///
/// 同一会话任意时刻至多存在一个 `WriteHandle`，可直接移入 `spawn_blocking`：
/// 即使外层 async Future 被取消，写句柄仍会保持独占直到本次写入/刷盘/状态收敛完成并
/// `Drop` 回收后，下一个写者才能进入；所有读路径无需等待此句柄。
pub(crate) struct WriteHandle {
    guard: tokio::sync::OwnedMutexGuard<Option<WriterState>>,
    shared: Arc<EventLogShared>,
}

impl WriteHandle {
    fn writer_ref(&self) -> Result<&WriterState, StorageError> {
        self.guard
            .as_ref()
            .ok_or_else(|| writer_closed_error(&self.shared.path))
    }

    fn writer_mut(&mut self) -> Result<&mut WriterState, StorageError> {
        self.guard
            .as_mut()
            .ok_or_else(|| writer_closed_error(&self.shared.path))
    }

    pub(crate) fn next_seq(&self) -> Result<u64, StorageError> {
        Ok(self.writer_ref()?.next_seq)
    }

    pub(crate) fn current_watermark(&self) -> Result<PublishedWatermark, StorageError> {
        let writer = self.writer_ref()?;
        Ok(PublishedWatermark {
            next_seq: writer.next_seq,
            committed_len: writer.committed_len,
        })
    }

    pub(crate) fn append_stored_batch(
        &mut self,
        events: &[StoredEvent],
    ) -> Result<Vec<(u64, u64)>, StorageError> {
        self.writer_mut()?.append_stored_batch(events)
    }

    /// 刷盘并保持底层写句柄热复用（适用于连续 `append_events_and_sync` 热路径）。
    pub(crate) fn flush_and_sync(&mut self) -> Result<Option<LogStamp>, StorageError> {
        self.writer_mut()?.flush_and_sync(false)
    }

    /// 刷盘并立刻关闭回收底层 OS 写句柄（适用于回合结清、会话释放或故障恢复后）。
    pub(crate) fn flush_sync_and_reclaim(&mut self) -> Result<Option<LogStamp>, StorageError> {
        self.writer_mut()?.flush_and_sync(true)
    }

    pub(crate) fn record_offsets(&self, pending_offsets: &[(u64, u64)]) {
        record_offsets(&self.shared.offsets, pending_offsets);
    }

    pub(crate) fn publish_watermark(&self, watermark: PublishedWatermark) {
        *self.shared.published.write() = watermark;
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn fail_next_sync(&mut self) -> Result<(), StorageError> {
        self.writer_mut()?.fail_next_sync = true;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn has_open_writer_file(&self) -> bool {
        self.guard
            .as_ref()
            .is_some_and(|writer| writer.writer.is_some())
    }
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
    let committed_len = encoded.len() as u64;
    #[cfg(windows)]
    let change_time_frozen = freeze_change_time_after_sync(&writer);
    let stamp = LogStamp::from_file(&writer, Some(committed_len));
    Ok((
        WriterState {
            writer: Some(writer),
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
    file: File,
    path: PathBuf,
    confirmed_len: u64,
    scan: ScanResult,
) -> Result<(WriterState, Option<LogStamp>), StorageError> {
    if scan.saw_incomplete_tail {
        file.set_len(scan.committed_end).map_err(StorageError::Io)?;
        file.sync_all().map_err(StorageError::Io)?;
        tracing::warn!(
            path = %path.display(),
            discarded_bytes = confirmed_len.saturating_sub(scan.committed_end),
            "discarded incomplete trailing event log record"
        );
    }
    let stamp_after = capture_stamp_and_close(file, &path, scan.committed_end);
    Ok((
        WriterState {
            writer: None,
            session_id: scan.session_id,
            next_seq: scan.next_seq,
            committed_len: scan.committed_end,
            path,
            dirty: false,
            poisoned: None,
            encode_buf: Vec::new(),
            #[cfg(windows)]
            change_time_frozen: false,
            #[cfg(any(test, feature = "testing"))]
            fail_next_sync: false,
        },
        stamp_after,
    ))
}

fn open_with_projection_at_path(
    path: PathBuf,
    expected_session_id: SessionId,
    on_verified_stamp: impl FnOnce(&SessionReadModel, LogStamp) -> bool,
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
    let (state, stamp_after) = finish_open_writer_state(file, path, confirmed_len, scan)?;

    let indexed = if let Some(stamp) = stamp_after
        && (saw_incomplete_tail || stamp_before.as_ref() == Some(&stamp))
    {
        on_verified_stamp(&model, stamp)
    } else {
        false
    };

    Ok((state, offsets, model, indexed))
}

#[cfg(test)]
fn take_fail_next_open_sync(path: &Path) -> bool {
    FAIL_NEXT_OPEN_SYNC_PATHS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path)
}

/// 追加式 JSONL 事件日志（SWMR 模型：读端按发布水印无锁并发，写端由独占 `WriteHandle` 串行）。
pub(crate) struct EventLog {
    session_id: SessionId,
    writer: Arc<tokio::sync::Mutex<Option<WriterState>>>,
    shared: Arc<EventLogShared>,
    readers: Arc<ReaderGate>,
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

    /// 单句柄冷打开现有事件日志并流式构建 `SessionReadModel`，校验印记后调用回调并回收写句柄。
    pub(crate) async fn open_with_projection_and_hook(
        path: PathBuf,
        expected_session_id: SessionId,
        on_verified_stamp: impl FnOnce(&SessionReadModel, LogStamp) -> bool + Send + 'static,
    ) -> Result<(Self, SessionReadModel, bool), StorageError> {
        let (state, offsets, model, indexed) = spawn_blocking_storage("event log", move || {
            open_with_projection_at_path(path, expected_session_id, on_verified_stamp)
        })
        .await?;
        Ok((Self::from_parts(state, offsets), model, indexed))
    }

    #[cfg(test)]
    pub(crate) async fn open_with_projection(
        path: PathBuf,
        expected_session_id: SessionId,
    ) -> Result<(Self, SessionReadModel, bool), StorageError> {
        Self::open_with_projection_and_hook(path, expected_session_id, |_, _| false).await
    }

    /// 纯只读重放事件日志（支持 `.jsonl` 与压缩后的 `.jsonl.zst`）。
    ///
    /// 不需要写权限也不调用 `sync_all()`，适合外部评测/审计进程读取其他进程正在持有的
    /// 会话日志或已完成容器写出的只读卷。
    pub(crate) fn replay_read_only_unlocked_blocking(
        path: &Path,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        match replay_events_at_path(path, None, None, None) {
            Ok(events) => Ok(events),
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                let zst_path = crate::zstd_file::with_zstd_extension(path);
                let reader = crate::zstd_file::open_zstd_reader(
                    &zst_path,
                    MAX_DECOMPRESSED_RECYCLED_LOG_BYTES,
                )
                .map_err(|io_err| {
                    if io_err.kind() == ErrorKind::InvalidData {
                        corrupt_log(&zst_path, 1, io_err.to_string())
                    } else {
                        StorageError::Io(std::io::Error::new(
                            io_err.kind(),
                            enhance_open_error(&zst_path, io_err),
                        ))
                    }
                })?;
                replay_events_from_reader(reader, &zst_path, None, None)
            },
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn replay_read_only_range(
        path: PathBuf,
        after_seq: Option<u64>,
        max_events: Option<usize>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        spawn_blocking_storage("event log", move || {
            match open_and_sync_existing_log(&path) {
                Ok((mut file, confirmed_len)) => replay_events_from_file(
                    &mut file,
                    &path,
                    Some(confirmed_len),
                    after_seq,
                    max_events,
                ),
                Err(StorageError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                    let zst_path = crate::zstd_file::with_zstd_extension(&path);
                    let reader = crate::zstd_file::open_zstd_reader(
                        &zst_path,
                        MAX_DECOMPRESSED_RECYCLED_LOG_BYTES,
                    )
                    .map_err(|io_err| {
                        if io_err.kind() == ErrorKind::InvalidData {
                            corrupt_log(&zst_path, 1, io_err.to_string())
                        } else {
                            StorageError::Io(std::io::Error::new(
                                io_err.kind(),
                                enhance_open_error(&zst_path, io_err),
                            ))
                        }
                    })?;
                    replay_events_from_reader(reader, &zst_path, after_seq, max_events)
                },
                Err(error) => Err(error),
            }
        })
        .await
    }

    fn from_parts(state: WriterState, offsets: SparseOffsetIndex) -> Self {
        let session_id = state.session_id.clone();
        let watermark = PublishedWatermark {
            next_seq: state.next_seq,
            committed_len: state.committed_len,
        };
        let shared = Arc::new(EventLogShared {
            path: state.path.clone(),
            published: RwLock::new(watermark),
            offsets: RwLock::new(offsets),
        });
        Self {
            session_id,
            writer: Arc::new(tokio::sync::Mutex::new(Some(state))),
            shared,
            readers: Arc::new(ReaderGate::new()),
        }
    }

    fn enter_reader(&self) -> Result<ActiveReaderGuard, StorageError> {
        self.readers
            .try_enter()
            .ok_or_else(|| StorageError::NotFound(self.session_id.clone()))
    }

    /// 获取独占写句柄；直到前一个 `WriteHandle` 被 Drop 回收后才会返回。
    pub(crate) async fn acquire_write_handle(&self) -> Result<WriteHandle, StorageError> {
        let guard = Arc::clone(&self.writer).lock_owned().await;
        if guard.is_none() {
            return Err(writer_closed_error(&self.shared.path));
        }
        Ok(WriteHandle {
            guard,
            shared: Arc::clone(&self.shared),
        })
    }

    pub(crate) fn published(&self) -> PublishedWatermark {
        *self.shared.published.read()
    }

    /// 非阻塞判断写端是否空闲且全部写入已确认落盘（无活跃 `WriteHandle`、无脏缓冲、无损坏）。
    pub(crate) fn is_clean_for_eviction(&self) -> bool {
        self.writer.try_lock().ok().is_some_and(|guard| {
            guard
                .as_ref()
                .is_some_and(|writer| !writer.dirty && writer.poisoned.is_none())
        })
    }

    /// 从头重放给定已发布水印内的全部事件。
    pub(crate) async fn replay_all_at(
        &self,
        watermark: PublishedWatermark,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let reader_guard = self.enter_reader()?;
        let path = self.shared.path.clone();
        spawn_blocking_storage("event log", move || {
            let _reader_guard = reader_guard;
            replay_events_at_path(&path, Some(watermark.committed_len), None, None)
        })
        .await
    }

    /// 从头重放给定已发布水印内最多 `max_events` 条事件。
    pub(crate) async fn replay_from_start_limited_at(
        &self,
        watermark: PublishedWatermark,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let reader_guard = self.enter_reader()?;
        if max_events == 0 {
            return Ok(Vec::new());
        }
        let path = self.shared.path.clone();
        spawn_blocking_storage("event log", move || {
            let _reader_guard = reader_guard;
            replay_events_at_path(&path, Some(watermark.committed_len), None, Some(max_events))
        })
        .await
    }

    /// 重放给定已发布水印内、位于可选排他上界之前的最新事件。
    pub(crate) async fn replay_before_limited_at(
        &self,
        watermark: PublishedWatermark,
        before_seq: Option<u64>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let reader_guard = self.enter_reader()?;
        if max_events == 0 || before_seq == Some(0) || watermark.next_seq == 0 {
            return Ok(Vec::new());
        }
        let path = self.shared.path.clone();
        let latest_seq = watermark.next_seq - 1;
        let seek_session = before_seq
            .is_some_and(|before| {
                before <= latest_seq
                    && latest_seq.saturating_sub(before) > max_events.max(64) as u64
            })
            .then(|| self.session_id.clone());
        let indexed_anchor = if seek_session.is_some() {
            before_seq.and_then(|before| self.shared.offsets.read().floor_offset(before))
        } else {
            None
        };
        spawn_blocking_storage("event log", move || {
            let _reader_guard = reader_guard;
            replay_events_before_at_path(
                &path,
                Some(watermark.committed_len),
                before_seq,
                max_events,
                seek_session.as_ref(),
                indexed_anchor,
            )
        })
        .await
    }

    pub(crate) async fn tool_settlements_after_at(
        &self,
        watermark: PublishedWatermark,
        after_seq: u64,
        mut call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let reader_guard = self.enter_reader()?;
        if call_ids.is_empty() || watermark.next_seq == 0 || after_seq >= watermark.next_seq - 1 {
            return Ok(Vec::new());
        }
        let path = self.shared.path.clone();
        let session_id = self.session_id.clone();
        let anchor = self
            .shared
            .offsets
            .read()
            .floor_offset(after_seq.min(watermark.next_seq - 1));
        spawn_blocking_storage("event log", move || {
            let _reader_guard = reader_guard;
            if let Some((anchor_seq, anchor_offset)) = anchor
                && let Some(settlements) = tool_settlements_after_via_index(
                    &path,
                    &session_id,
                    watermark.committed_len,
                    anchor_seq,
                    anchor_offset,
                    after_seq,
                    &mut call_ids,
                )?
            {
                return Ok(settlements);
            }

            let mut settlements = Vec::new();
            let (mut file, committed_end) =
                open_reverse_scan(&path, Some(watermark.committed_len))?;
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

    /// 重放给定已发布水印内 `seq` 之后的所有事件。
    pub(crate) async fn replay_after_at(
        &self,
        watermark: PublishedWatermark,
        seq: u64,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_range_at(watermark, seq, None).await
    }

    /// 重放给定已发布水印内 `seq` 之后最多 `max_events` 条事件。
    pub(crate) async fn replay_after_limited_at(
        &self,
        watermark: PublishedWatermark,
        seq: u64,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_range_at(watermark, seq, Some(max_events))
            .await
    }

    async fn replay_after_range_at(
        &self,
        watermark: PublishedWatermark,
        seq: u64,
        max_events: Option<usize>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let reader_guard = self.enter_reader()?;
        if max_events == Some(0) || watermark.next_seq == 0 || seq >= watermark.next_seq - 1 {
            return Ok(Vec::new());
        }
        let path = self.shared.path.clone();
        let session_id = self.session_id.clone();
        let anchor = self
            .shared
            .offsets
            .read()
            .floor_offset(seq.min(watermark.next_seq - 1));
        spawn_blocking_storage("event log", move || {
            let _reader_guard = reader_guard;
            if let Some((anchor_seq, anchor_offset)) = anchor
                && let Some(events) = replay_range_via_index(
                    &path,
                    &session_id,
                    watermark.committed_len,
                    anchor_seq,
                    anchor_offset,
                    seq,
                    max_events,
                )?
            {
                return Ok(events);
            }
            replay_events_at_path(&path, Some(watermark.committed_len), Some(seq), max_events)
        })
        .await
    }

    /// 停止接纳新读者、刷盘关闭写句柄并排空全部活跃读句柄。
    pub(crate) async fn close(&self) {
        self.readers.begin_close();
        let mut guard = Arc::clone(&self.writer).lock_owned().await;
        let shared = Arc::clone(&self.shared);
        if let Err(error) = spawn_blocking_storage("event log close", move || {
            if let Some(mut writer) = guard.take() {
                let result = writer.flush_and_sync(true);
                drop(writer);
                result?;
            }
            Ok(())
        })
        .await
        {
            tracing::warn!(
                path = %shared.path.display(),
                %error,
                "failed to flush event log on writer close"
            );
        }
        self.readers.close_and_drain().await;
    }

    #[cfg(test)]
    pub(crate) async fn replay_all(&self) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_all_at(self.published()).await
    }

    #[cfg(test)]
    pub(crate) async fn replay_before_limited(
        &self,
        before_seq: Option<u64>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_before_limited_at(self.published(), before_seq, max_events)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn tool_settlements_after(
        &self,
        after_seq: u64,
        call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.tool_settlements_after_at(self.published(), after_seq, call_ids)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn replay_after(&self, seq: u64) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_at(self.published(), seq).await
    }

    #[cfg(test)]
    pub(crate) async fn replay_after_limited(
        &self,
        seq: u64,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_limited_at(self.published(), seq, max_events)
            .await
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> u64 {
        self.published().next_seq
    }

    #[cfg(test)]
    pub(crate) async fn force_sync(&self) -> Result<(), StorageError> {
        let mut handle = self.acquire_write_handle().await?;
        spawn_blocking_storage("event log", move || {
            handle.flush_sync_and_reclaim()?;
            Ok(())
        })
        .await
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn fail_next_sync(&self) -> Result<(), StorageError> {
        let mut handle = self.acquire_write_handle().await?;
        handle.fail_next_sync()
    }

    #[cfg(test)]
    pub(crate) fn fail_next_open_sync_for_testing(path: PathBuf) {
        FAIL_NEXT_OPEN_SYNC_PATHS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path);
    }

    /// 直接从事件日志同步生成会话摘要、可搜索摘录及其同步后的文件印记。
    pub(crate) fn read_summary_with_stamp(
        path: &Path,
        session_id: SessionId,
    ) -> Result<Option<(Option<LogStamp>, SessionSummary, String)>, StorageError> {
        let (mut file, confirmed_len) = match open_and_sync_existing_log(path) {
            Ok(opened) => opened,
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let stamp = LogStamp::from_file(&file, Some(confirmed_len));
        let (summary, search_text) = read_summary_and_search_text_from_file(
            &mut file,
            path,
            session_id,
            Some(confirmed_len),
        )?;
        Ok(Some((stamp, summary, search_text)))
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
