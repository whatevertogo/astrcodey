use std::{collections::HashSet, path::PathBuf};

use astrcode_core::{
    event::{
        DurableEvent, DurableEventPayload, EVENT_FORMAT_VERSION, StoredEvent, ToolCallOutcome,
    },
    tool::ToolResult,
    types::{SessionId, ToolCallId},
};
use astrcode_session_projection::SessionReadModel;
use tempfile::tempdir;
use tokio::time::{Duration, timeout};

use super::{
    EventLog, find_event_end, open_and_sync_existing_log, open_reverse_scan, parse_event_line,
    read_summary_and_search_text_from_file, replay_events_at_path,
};
use crate::{
    StorageError,
    durable_write::spawn_blocking_storage,
    test_support::{started_event, user_event},
};

impl EventLog {
    async fn open_with_projection(
        path: PathBuf,
        expected_session_id: SessionId,
    ) -> Result<(Self, SessionReadModel, bool), StorageError> {
        Self::open_with_projection_and_hook(path, expected_session_id, |_, _| false).await
    }

    async fn replay_all(&self) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_all_at(self.published()).await
    }

    async fn replay_before_limited(
        &self,
        before_seq: Option<u64>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_before_limited_at(self.published(), before_seq, max_events)
            .await
    }

    async fn tool_settlements_after(
        &self,
        after_seq: u64,
        call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.tool_settlements_after_at(self.published(), after_seq, call_ids)
            .await
    }

    async fn replay_after(&self, seq: u64) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_range_at(self.published(), seq, None)
            .await
    }

    async fn replay_after_limited(
        &self,
        seq: u64,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.replay_after_limited_at(self.published(), seq, max_events)
            .await
    }

    fn count(&self) -> u64 {
        self.published().next_seq
    }

    async fn force_sync(&self) -> Result<(), StorageError> {
        let mut handle = self.acquire_write_handle().await?;
        spawn_blocking_storage("event log", move || {
            handle.flush_sync_and_reclaim()?;
            Ok(())
        })
        .await
    }
}

async fn append_batch(
    log: &EventLog,
    events: Vec<DurableEvent>,
) -> Result<Vec<StoredEvent>, StorageError> {
    if events.is_empty() {
        return Err(StorageError::InvalidEvent(
            "event log batch cannot be empty".into(),
        ));
    }
    let mut handle = log.acquire_write_handle().await?;
    spawn_blocking_storage("event log", move || {
        let mut stored_events = Vec::with_capacity(events.len());
        let mut seq = handle.next_seq()?;
        for event in events {
            stored_events.push(StoredEvent::new(seq, event));
            seq = seq.checked_add(1).ok_or_else(|| {
                StorageError::CorruptLog("session event sequence overflow".into())
            })?;
        }
        let pending_offsets = handle.append_stored_batch(&stored_events)?;
        let watermark = handle.current_watermark()?;
        handle.record_offsets(&pending_offsets);
        handle.publish_watermark(watermark);
        Ok(stored_events)
    })
    .await
}

async fn append_one(log: &EventLog, event: DurableEvent) -> Result<StoredEvent, StorageError> {
    append_batch(log, vec![event])
        .await?
        .pop()
        .ok_or_else(crate::error::short_batch_result)
}

#[tokio::test]
async fn event_log_round_trip_reopen_and_append_guards_share_one_sequence_contract() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let session_id = SessionId::new("session-1");

    let (log, started, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    let user = append_one(&log, user_event(&session_id, "hello"))
        .await
        .unwrap();
    log.force_sync().await.unwrap();
    assert_eq!((started.seq, user.seq), (0, 1));
    assert_eq!(log.replay_all().await.unwrap().len(), 2);
    drop(log);

    let (log, model, _) = EventLog::open_with_projection(path.clone(), session_id.clone())
        .await
        .unwrap();
    assert_eq!(model.stats.event_count, 2);
    assert_eq!(log.replay_all().await.unwrap().len(), 2);
    let assistant = append_one(
        &log,
        astrcode_core::event::DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::AssistantMessage {
                message_id: "message-1".into(),
                text: "done".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(assistant.seq, 2);

    let wrong_session = append_one(&log, user_event(&SessionId::new("session-2"), "wrong"))
        .await
        .unwrap_err();
    assert!(matches!(wrong_session, StorageError::InvalidEvent(_)));
    let duplicate_start = append_one(&log, started_event(&session_id))
        .await
        .unwrap_err();
    assert!(matches!(duplicate_start, StorageError::InvalidEvent(_)));
    assert_eq!(log.count(), 3);
}

#[tokio::test]
async fn event_log_seeks_deep_pages_at_record_boundaries() {
    use std::io::Write;

    let dir = tempdir().unwrap();
    let path = dir.path().join("deep-history.jsonl");
    let session_id = SessionId::new("deep-history");
    let (log, started, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    let mut records = vec![started];
    records.extend(
        append_batch(
            &log,
            (1..=1600)
                .map(|seq| {
                    let text = if seq == 650 {
                        "🌟".repeat(40_000)
                    } else {
                        "variable".repeat(seq % 27)
                    };
                    user_event(&session_id, &text)
                })
                .collect(),
        )
        .await
        .unwrap(),
    );
    log.force_sync().await.unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{")
        .unwrap();

    let cursor_seq = 650;
    let expected_end = std::fs::read(&path)
        .unwrap()
        .split_inclusive(|&byte| byte == b'\n')
        .take(cursor_seq + 1)
        .map(|line| line.len() as u64)
        .sum();
    let (mut file, end) = open_reverse_scan(&path, None).unwrap();
    assert_eq!(
        find_event_end(&mut file, end, &session_id, cursor_seq as u64).unwrap(),
        Some(expected_end)
    );
    drop(file);
    for (cursor, limit, expected) in [
        (None, 7, &records[1594..]),
        (Some(u64::MAX), 7, &records[1594..]),
        (Some(1500), 7, &records[1493..1500]),
        (Some(651), 7, &records[644..651]),
        (Some(650), 1, &records[649..650]),
        (Some(42), 2, &records[40..42]),
        (Some(2), 7, &records[..2]),
        (Some(0), 7, &[]),
        (Some(42), 0, &[]),
    ] {
        assert_eq!(
            log.replay_before_limited(cursor, limit).await.unwrap(),
            expected,
            "cursor {cursor:?}, limit {limit}"
        );
    }

    let write_records = |records: &[StoredEvent]| {
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, &record).unwrap();
            bytes.push(b'\n');
        }
        std::fs::write(&path, bytes).unwrap();
    };
    let large = StoredEvent::new(650, user_event(&session_id, &"x".repeat(1024 * 1024)));
    let original = std::mem::replace(&mut records[650], large);
    write_records(&records);
    let (mut file, end) = open_reverse_scan(&path, None).unwrap();
    assert_eq!(
        find_event_end(&mut file, end, &session_id, 900).unwrap(),
        None
    );
    drop(file);
    let (large_log, _, _) = EventLog::open_with_projection(path.clone(), session_id.clone())
        .await
        .unwrap();
    assert_eq!(
        large_log.replay_before_limited(Some(900), 7).await.unwrap(),
        records[893..900]
    );
    drop(large_log);

    // Preserve the normal validation when the fetched range crosses a replaced record.
    records[650] = original;
    records[649] = StoredEvent::new(649, user_event(&SessionId::new("other"), "x"));
    write_records(&records);
    assert!(matches!(
        log.replay_before_limited(Some(650), 1).await,
        Err(StorageError::CorruptLog(_))
    ));
}

#[tokio::test]
async fn event_log_replays_recent_and_older_cursors_in_forward_order() {
    use std::io::Write;

    let dir = tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let session_id = SessionId::new("resume-session");
    let (log, started, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    let events = append_batch(
        &log,
        [
            "one".to_owned(),
            "🌟".repeat(64 * 1024),
            "three".into(),
            "four".into(),
        ]
        .iter()
        .map(|text| user_event(&session_id, text))
        .collect(),
    )
    .await
    .unwrap();

    // Buffered events are readable, while an incomplete trailing record is ignored.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{")
        .unwrap();
    for (cursor, limit, expected) in [
        (1, 3, &events[1..]),
        (0, 2, &events[..2]),
        (4, 3, &[]),
        (u64::MAX, 3, &[]),
        (1, 0, &[]),
    ] {
        assert_eq!(
            log.replay_after_limited(cursor, limit).await.unwrap(),
            expected,
            "cursor {cursor}, limit {limit}"
        );
    }

    // A tail at the expected sequence must still belong to the open session.
    let wrong = StoredEvent::new(4, user_event(&SessionId::new("other"), "x"));
    let mut bytes = Vec::new();
    for record in std::iter::once(&started)
        .chain(&events[..3])
        .chain([&wrong])
    {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    std::fs::write(&path, bytes).unwrap();
    assert!(matches!(
        log.replay_after_limited(3, 1).await,
        Err(StorageError::CorruptLog(_))
    ));
}

#[tokio::test]
async fn event_log_finds_requested_tool_settlements_after_cursor_across_chunks() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("settlement-history");
    let (log, _, _) = EventLog::create(dir.path().join("events.jsonl"), started_event(&session_id))
        .await
        .unwrap();
    let settlement = |id: &str| {
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: id.into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success(id),
            },
        )
    };
    append_batch(
        &log,
        vec![
            settlement("at-cursor"),
            settlement("first"),
            user_event(&session_id, &"x".repeat(70 * 1024)),
            settlement("unrequested"),
            settlement("last"),
        ],
    )
    .await
    .unwrap();
    log.force_sync().await.unwrap();

    let matches = log
        .tool_settlements_after(
            1,
            ["at-cursor", "first", "last"]
                .into_iter()
                .map(Into::into)
                .collect(),
        )
        .await
        .unwrap();
    let mut sequences: Vec<_> = matches.into_iter().map(|event| event.seq).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, [2, 5]);
}

#[tokio::test]
async fn event_log_batch_is_atomic_and_assigns_consecutive_sequences() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let session_id = SessionId::new("session-1");
    let other_session_id = SessionId::new("session-2");
    let (log, _, _) = EventLog::create(path, started_event(&session_id))
        .await
        .unwrap();

    let error = append_batch(
        &log,
        vec![
            user_event(&session_id, "valid"),
            user_event(&other_session_id, "wrong session"),
        ],
    )
    .await
    .unwrap_err();
    assert!(matches!(error, StorageError::InvalidEvent(_)));
    assert_eq!(log.count(), 1);
    assert_eq!(log.replay_all().await.unwrap().len(), 1);

    let stored = append_batch(
        &log,
        vec![
            user_event(&session_id, "first"),
            user_event(&session_id, "second"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        stored.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn idle_event_logs_do_not_occupy_the_blocking_pool() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        timeout(Duration::from_secs(10), async {
            let dir = tempdir().unwrap();
            let mut logs = Vec::new();
            for index in 0..16 {
                let session_id = SessionId::new(format!("session-{index}"));
                let path = dir.path().join(format!("events-{index}.jsonl"));
                let (log, _, _) = EventLog::create(path, started_event(&session_id))
                    .await
                    .unwrap();
                logs.push((session_id, log));
            }

            for (session_id, log) in &logs {
                append_one(log, user_event(session_id, "message"))
                    .await
                    .unwrap();
                log.force_sync().await.unwrap();
            }
        })
        .await
        .expect("idle logs must not exhaust the shared blocking pool");
    });
}

#[test]
fn event_log_rejects_each_invalid_committed_stream_shape() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("session-1");
    let other_session_id = SessionId::new("session-2");
    let valid_start = StoredEvent::new(0, started_event(&session_id));

    let cases = vec![
        vec![StoredEvent::new(
            0,
            user_event(&session_id, "missing start"),
        )],
        vec![
            valid_start.clone(),
            StoredEvent::new(2, user_event(&session_id, "gap")),
        ],
        vec![
            valid_start.clone(),
            StoredEvent::new(1, user_event(&other_session_id, "mixed")),
        ],
        vec![valid_start, StoredEvent::new(1, started_event(&session_id))],
    ];

    for (index, events) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("invalid-{index}.jsonl"));
        let content = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, content).unwrap();

        assert!(
            matches!(
                replay_events_at_path(&path, None, None, None),
                Err(StorageError::CorruptLog(_))
            ),
            "case {index} unexpectedly passed"
        );
    }
}

#[test]
fn cold_reads_stop_at_the_length_confirmed_before_a_concurrent_append() {
    use std::io::Write;

    let dir = tempdir().unwrap();
    let path = dir.path().join("cold-read-race.jsonl");
    let session_id = SessionId::new("cold-read-race");
    let started = StoredEvent::new(0, started_event(&session_id));
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string(&started).unwrap()),
    )
    .unwrap();

    let (file, confirmed_len) = open_and_sync_existing_log(&path).unwrap();
    drop(file);
    let late = StoredEvent::new(1, user_event(&session_id, "late unconfirmed event"));
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(writer, "{}", serde_json::to_string(&late).unwrap()).unwrap();
    writer.flush().unwrap();

    let replay = replay_events_at_path(&path, Some(confirmed_len), None, None).unwrap();
    let mut summary_file = std::fs::File::open(&path).unwrap();
    let (summary, _) = read_summary_and_search_text_from_file(
        &mut summary_file,
        &path,
        session_id,
        Some(confirmed_len),
    )
    .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(summary.latest_cursor.to_string(), "0");
    assert!(summary.first_user_message.is_none());
    assert_eq!(
        replay_events_at_path(&path, None, None, None)
            .unwrap()
            .len(),
        2,
        "fixture must contain a complete late record"
    );
}

#[test]
fn event_log_rejects_malformed_event_lines() {
    let path = std::path::Path::new("malformed-events.jsonl");

    let cases = vec![
        ("not-json-at-all", "completely invalid JSON"),
        (
            r#"{"seq": 0, "id": "event-0", "session_id": "session-1", "timestamp": "2026-01-01T00:00:00Z", "payload": {}}"#,
            "payload missing required fields",
        ),
        (
            r#"{"seq": "not-a-number", "id": "event-0", "session_id": "session-1", "timestamp": "2026-01-01T00:00:00Z", "payload": {"type": "session_started"}}"#,
            "wrong seq type",
        ),
    ];

    for (index, (line, description)) in cases.into_iter().enumerate() {
        let result = parse_event_line(path, index + 1, line);
        assert!(
            matches!(result, Err(StorageError::CorruptLog(_))),
            "case {index} ({description}) unexpectedly passed: {result:?}"
        );
    }
}

#[tokio::test]
async fn incompatible_logs_are_classified_before_tail_recovery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let session_id = SessionId::new("versioned-session");
    let current = serde_json::to_value(StoredEvent::new(0, started_event(&session_id))).unwrap();
    let incomplete_tail = b"\xf0\x9f";

    for version in [None, Some(1), Some(2), Some(EVENT_FORMAT_VERSION + 1)] {
        let mut record = current.clone();
        match version {
            None => {
                record.as_object_mut().unwrap().remove("format_version");
            },
            Some(version) => record["format_version"] = version.into(),
        }
        let mut bytes = format!("{record}\n").into_bytes();
        bytes.extend_from_slice(incomplete_tail);
        std::fs::write(&path, &bytes).unwrap();

        assert!(matches!(
            EventLog::open_with_projection(path.clone(), session_id.clone()).await,
            Err(StorageError::UnsupportedEventFormat { found, line: 1, .. }) if found == version
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    for invalid_version in [serde_json::Value::Null, serde_json::json!("2")] {
        let mut record = current.clone();
        record["format_version"] = invalid_version;
        assert!(matches!(
            parse_event_line(&path, 1, &record.to_string()),
            Err(StorageError::CorruptLog(_))
        ));
    }

    let mut malformed = current.clone();
    malformed["payload"] = serde_json::json!({ "type": "session_started" });
    assert!(matches!(
        parse_event_line(&path, 1, &malformed.to_string()),
        Err(StorageError::CorruptLog(_))
    ));

    let committed = format!("{current}\n");
    let mut bytes = committed.as_bytes().to_vec();
    bytes.extend_from_slice(incomplete_tail);
    std::fs::write(&path, &bytes).unwrap();
    let (log, model, _) = EventLog::open_with_projection(path.clone(), session_id)
        .await
        .unwrap();
    assert_eq!(model.stats.event_count, 1);
    assert_eq!(log.replay_all().await.unwrap().len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), committed.as_bytes());
}

#[tokio::test]
async fn sparse_index_accelerates_forward_replays_and_falls_back_on_rewritten_log() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("sparse-index.jsonl");
    let session_id = SessionId::new("sparse-index");
    let (log, started, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    let mut records = vec![started];
    let mut batch: Vec<DurableEvent> = (1..=129)
        .map(|seq| user_event(&session_id, &format!("msg-{seq}")))
        .collect();
    batch.push(DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::ToolCallRequested {
            provider_call_id: "call-idx".into(),
            call_id: "call-idx".into(),
            tool_name: "read".into(),
            arguments: "{}".into(),
        },
    ));
    batch.push(DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::ToolCallSettled {
            call_id: "call-idx".into(),
            outcome: ToolCallOutcome::Completed,
            result: ToolResult::success("ok"),
        },
    ));
    batch.push(user_event(&session_id, "tail"));
    records.extend(append_batch(&log, batch).await.unwrap());
    log.force_sync().await.unwrap();

    assert_eq!(log.replay_after(64).await.unwrap(), records[65..]);
    assert_eq!(log.replay_after(128).await.unwrap(), records[129..]);
    assert_eq!(
        log.replay_after_limited(65, 5).await.unwrap(),
        records[66..71]
    );
    assert_eq!(
        log.tool_settlements_after(120, ["call-idx".into()].into_iter().collect())
            .await
            .unwrap(),
        vec![records[131].clone()]
    );

    let write_records = |records: &[StoredEvent]| {
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, record).unwrap();
            bytes.push(b'\n');
        }
        std::fs::write(&path, bytes).unwrap();
    };

    // Shift byte offsets before seq 128 so cached offsets miss and must fall back cleanly.
    let original_10 = std::mem::replace(
        &mut records[10],
        StoredEvent::new(10, user_event(&session_id, "x")),
    );
    write_records(&records);
    assert_eq!(log.replay_after(128).await.unwrap(), records[129..]);
    assert_eq!(
        log.tool_settlements_after(120, ["call-idx".into()].into_iter().collect())
            .await
            .unwrap(),
        vec![records[131].clone()]
    );

    // Restore prior byte offsets and tamper after anchor 128 so indexed validation catches it.
    records[10] = original_10;
    records[129] = StoredEvent::new(129, user_event(&SessionId::new("other"), "x"));
    write_records(&records);
    assert!(matches!(
        log.replay_after(128).await,
        Err(StorageError::CorruptLog(_))
    ));
}

#[tokio::test]
async fn swmr_reads_never_block_on_active_write_handle_and_hide_uncommitted_bytes() {
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let path = dir.path().join("swmr.jsonl");
    let session_id = SessionId::new("swmr-session");
    let (log, _, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    let log = Arc::new(log);

    // 新建会话保持热写句柄供紧随其后的首轮事件复用。
    assert!(
        log.acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );

    append_batch(
        &log,
        vec![
            user_event(&session_id, "committed"),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "call-uncommitted".into(),
                    call_id: "call-uncommitted".into(),
                    tool_name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
        ],
    )
    .await
    .unwrap();
    // 存在未刷盘缓冲写入时保持写句柄打开，刷盘结清后立即回收。
    assert!(
        log.acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );
    log.force_sync().await.unwrap();
    assert!(
        !log.acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );

    // 模拟正在执行写盘/fsync：持有独占 WriteHandle 并写入尚未发布水印的记录。
    let mut write_handle = log.acquire_write_handle().await.unwrap();
    let uncommitted = StoredEvent::new(
        3,
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: "call-uncommitted".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success("pending"),
            },
        ),
    );
    let pending_offsets = write_handle
        .append_stored_batch(std::slice::from_ref(&uncommitted))
        .unwrap();
    let next_watermark = write_handle.current_watermark().unwrap();

    // 下一个写者必须等待当前 WriteHandle Drop 回收后才能进入。
    let next_writer_log = Arc::clone(&log);
    let next_writer = tokio::spawn(async move {
        let handle = next_writer_log.acquire_write_handle().await.unwrap();
        handle.next_seq().unwrap()
    });
    tokio::task::yield_now().await;
    assert!(!next_writer.is_finished());

    // 与此同时，全部读路径无锁直接返回已发布前缀，既不被写句柄阻塞，也看不到未提交字节。
    let all = timeout(Duration::from_secs(2), log.replay_all())
        .await
        .expect("replay_all must not block on active write handle")
        .unwrap();
    assert_eq!(
        all.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let after = timeout(Duration::from_secs(2), log.replay_after(0))
        .await
        .expect("replay_after must not block on active write handle")
        .unwrap();
    assert_eq!(
        after.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![1, 2]
    );
    let before = timeout(Duration::from_secs(2), log.replay_before_limited(None, 10))
        .await
        .expect("replay_before_limited must not block on active write handle")
        .unwrap();
    assert_eq!(
        before.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let settlements = timeout(
        Duration::from_secs(2),
        log.tool_settlements_after(0, ["call-uncommitted".into()].into_iter().collect()),
    )
    .await
    .expect("tool_settlements_after must not block on active write handle")
    .unwrap();
    assert!(settlements.is_empty());

    // 提交水印并 Drop 回收 WriteHandle：下一个写者立刻唤醒，读者也立刻可见 seq=3。
    write_handle.flush_sync_and_reclaim().unwrap();
    assert!(!write_handle.has_open_writer_file());
    write_handle.record_offsets(&pending_offsets);
    write_handle.publish_watermark(next_watermark);
    drop(write_handle);

    let observed_seq = timeout(Duration::from_secs(2), next_writer)
        .await
        .expect("next writer must acquire handle immediately after previous handle drops")
        .unwrap();
    assert_eq!(observed_seq, 4);
    assert_eq!(log.replay_all().await.unwrap().len(), 4);

    // 冷打开后也不应长期占用写句柄。
    let (reopened, _, _) = EventLog::open_with_projection(path, session_id)
        .await
        .unwrap();
    assert!(
        !reopened
            .acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );
}

#[tokio::test]
async fn writes_never_block_on_active_readers_and_close_drains_reader_handles() {
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let path = dir.path().join("reader-drain.jsonl");
    let session_id = SessionId::new("reader-drain");
    let (log, _, _) = EventLog::create(path, started_event(&session_id))
        .await
        .unwrap();
    let log = Arc::new(log);

    let active_reader = log.enter_reader().unwrap();

    // 活跃读者存在期间，写路径与刷盘完全不受阻塞。
    timeout(
        Duration::from_secs(2),
        append_one(&log, user_event(&session_id, "during-read")),
    )
    .await
    .expect("write must not block on active reader")
    .unwrap();
    timeout(Duration::from_secs(2), log.force_sync())
        .await
        .expect("sync must not block on active reader")
        .unwrap();

    // close 立即拒绝新读者，并等待已有活跃读句柄 Drop 回收后才返回。
    let closing_log = Arc::clone(&log);
    let close_task = tokio::spawn(async move {
        closing_log.close().await;
    });
    for _ in 0..32 {
        if matches!(log.replay_all().await, Err(StorageError::NotFound(_))) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(matches!(
        log.replay_all().await,
        Err(StorageError::NotFound(_))
    ));
    assert!(!close_task.is_finished());

    drop(active_reader);
    timeout(Duration::from_secs(2), close_task)
        .await
        .expect("close must complete once active reader handles are reclaimed")
        .unwrap();
}

#[test]
fn enhance_open_error_preserves_underlying_io_message() {
    let err = std::io::Error::other("custom-open-failure");
    let msg = super::enhance_open_error(std::path::Path::new("/tmp/s.jsonl"), err);
    assert!(msg.contains("custom-open-failure"), "{msg}");
}

#[tokio::test]
async fn blank_lines_advance_reported_line_numbers_on_parse_errors() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("blank-lines.jsonl");
    let session_id = SessionId::new("blank-lines");
    let started = serde_json::to_string(&StoredEvent::new(0, started_event(&session_id))).unwrap();
    // Line 1: valid SessionStarted; Line 2: blank; Line 3: corrupt JSON.
    std::fs::write(&path, format!("{started}\n\nnot-json\n")).unwrap();

    let err = EventLog::open_with_projection(path.clone(), session_id)
        .await
        .err()
        .expect("corrupt line after blank line must fail");
    match err {
        StorageError::CorruptLog(message) => {
            assert!(
                message.contains(&format!("{}:3 ", path.display())),
                "expected physical line number 3, got: {message}"
            );
        },
        other => panic!("expected CorruptLog, got {other:?}"),
    }
}

#[tokio::test]
async fn close_releases_writer_handle_even_when_final_sync_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("close-sync-fail.jsonl");
    let session_id = SessionId::new("close-sync-fail");
    let (log, _, _) = EventLog::create(path.clone(), started_event(&session_id))
        .await
        .unwrap();
    append_one(&log, user_event(&session_id, "dirty-before-close"))
        .await
        .unwrap();
    log.fail_next_sync().await.unwrap();

    log.close().await;
    // Writer handle must already be closed synchronously so deleting the file succeeds on Windows.
    std::fs::remove_file(&path).unwrap();
    assert!(!path.exists());
}
