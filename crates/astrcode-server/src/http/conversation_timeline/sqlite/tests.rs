use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use astrcode_core::{
    blob::SessionBlobRef,
    compaction::CompactStrategy,
    event::{
        AssistantAttemptOutcome, CompactionDetails, DurableEvent, DurableEventPayload, StoredEvent,
        ToolCallOutcome, TranscriptRewriteReason,
    },
    llm::{LlmContent, LlmMessage, LlmRole, TranscriptMessage},
    message_attachment::MessageAttachment,
    tool::{ToolResult, ToolResultArtifactSlice},
    types::{Cursor, SessionId, ToolCallId, new_message_id},
};
use astrcode_protocol::http::ConversationBlockDto;
use astrcode_session_projection::{SessionReadModel, SessionSummary};
use astrcode_storage::{
    EventReader, SessionBlobStore, SessionEventJournal, SessionPathResolver, SessionReader,
    SessionStore, StorageError, ToolResultArtifactStore, in_memory::InMemoryEventStore,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rusqlite::{Connection, params};

use super::{
    super::TimelinePosition,
    ConversationTimelineError, ConversationTimelineReader, EventLogConversationTimeline,
    PageBudget, SqliteConversationTimeline, TimelineCursor,
    db::{FILE_NAME, remove_db_files},
};
use crate::http::conversation_timeline::{DEFAULT_PAGE_ITEMS, EVENT_CHUNK, MAX_PAGE_BYTES};

struct CountingStore {
    inner: InMemoryEventStore,
    replay_calls: AtomicUsize,
    uncertain_durability: AtomicBool,
    on_replay_from_limited: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CountingStore {
    fn new() -> Self {
        Self {
            inner: InMemoryEventStore::new(),
            replay_calls: AtomicUsize::new(0),
            uncertain_durability: AtomicBool::new(false),
            on_replay_from_limited: parking_lot::Mutex::new(None),
        }
    }

    fn set_on_replay_from_limited(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_replay_from_limited.lock() = Some(Box::new(hook));
    }

    fn replay_calls(&self) -> usize {
        self.replay_calls.load(Ordering::SeqCst)
    }

    fn reset_replay_calls(&self) {
        self.replay_calls.store(0, Ordering::SeqCst);
    }

    fn check_durability(&self, session_id: &SessionId) -> Result<(), StorageError> {
        if self.uncertain_durability.load(Ordering::SeqCst) {
            return Err(StorageError::DurabilityUncertain {
                session_id: session_id.clone(),
                through_seq: 99,
                reason: "injected uncertain fsync".into(),
            });
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl EventReader for CountingStore {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        self.replay_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.replay_events(session_id).await
    }

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError> {
        self.inner.latest_cursor(session_id).await
    }

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        self.replay_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.replay_from(session_id, cursor).await
    }

    async fn replay_from_limited(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        if let Some(hook) = self.on_replay_from_limited.lock().take() {
            hook();
        }
        self.replay_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .replay_from_limited(session_id, cursor, max_events)
            .await
    }

    async fn replay_from_start_limited(
        &self,
        session_id: &SessionId,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        self.replay_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .replay_from_start_limited(session_id, max_events)
            .await
    }

    async fn replay_before_limited(
        &self,
        session_id: &SessionId,
        before: Option<&Cursor>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        self.replay_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .replay_before_limited(session_id, before, max_events)
            .await
    }

    async fn tool_settlements_after(
        &self,
        session_id: &SessionId,
        after_seq: u64,
        call_ids: HashSet<ToolCallId>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.check_durability(session_id)?;
        self.inner
            .tool_settlements_after(session_id, after_seq, call_ids)
            .await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        self.inner.list_sessions().await
    }
}

#[async_trait::async_trait]
impl SessionReader for CountingStore {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        self.inner.session_read_model(session_id).await
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        self.inner.list_session_summaries().await
    }
}

#[async_trait::async_trait]
impl SessionPathResolver for CountingStore {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError> {
        self.inner.session_store_dir(session_id).await
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError> {
        self.inner
            .planned_session_store_dir(session_id, working_dir, parent_session_id, source_extension)
            .await
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactStore for CountingStore {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, StorageError> {
        self.inner
            .read_tool_result_artifact(session_id, artifact_id, byte_offset, max_bytes)
            .await
    }
}

#[async_trait::async_trait]
impl SessionBlobStore for CountingStore {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<SessionBlobRef, StorageError> {
        self.inner.write_session_blob(session_id, bytes).await
    }

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError> {
        self.inner.read_session_blob(session_id, blob_id).await
    }
}

#[async_trait::async_trait]
impl SessionEventJournal for CountingStore {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.inner.create_session(event).await
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.append_events(events).await
    }

    async fn ensure_no_uncertain_durability(
        &self,
        session_id: &SessionId,
    ) -> Result<(), StorageError> {
        self.check_durability(session_id)
    }
}

#[async_trait::async_trait]
impl SessionStore for CountingStore {
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.inner.delete_session(session_id).await
    }
}

async fn append_compaction(
    store: &Arc<CountingStore>,
    session_id: &SessionId,
    summary: &'static str,
) {
    let model = store.session_read_model(session_id).await.unwrap();
    let messages: Vec<LlmMessage> = model
        .model_context
        .messages
        .iter()
        .map(|entry| (*entry.message).clone())
        .collect();
    let fingerprint =
        astrcode_core::event::transcript_prefix_fingerprint(&model.system_prompt.text, &messages)
            .unwrap();
    store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::TranscriptRewritten {
                source_seq: model.stats.last_seq,
                source_fingerprint: fingerprint,
                messages: vec![TranscriptMessage::plain(LlmMessage::user(summary))],
                reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                    trigger: "manual".into(),
                    pre_tokens: 200,
                    post_tokens: 40,
                    summary: summary.into(),
                    transcript_path: None,
                    strategy: CompactStrategy::Manual {
                        keep_recent_turns: None,
                    },
                }),
            },
        ))
        .await
        .unwrap();
}

async fn seed_user_session(store: &Arc<CountingStore>, session_id: &SessionId, prompt: &str) {
    store
        .create_session(crate::test_support::session_started_event_for_test(
            session_id.clone(),
            ".",
            "test-model",
        ))
        .await
        .unwrap();
    store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: prompt.into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
}

async fn build_rich_session(
    store: &Arc<CountingStore>,
    session_id: &SessionId,
) -> (u64, Vec<u8>, Vec<u8>) {
    store
        .create_session(crate::test_support::session_started_event_for_test(
            session_id.clone(),
            ".",
            "test-model",
        ))
        .await
        .unwrap();

    let fork_img_bytes = b"\x89PNG\r\n\x1a\nfork-image-bytes".to_vec();
    let fork_blob = store
        .write_session_blob(session_id, fork_img_bytes.clone())
        .await
        .unwrap();
    let user_img_bytes = b"\x89PNG\r\n\x1a\nlive-user-image-bytes".to_vec();
    let user_blob = store
        .write_session_blob(session_id, user_img_bytes.clone())
        .await
        .unwrap();

    let fork_user = LlmMessage::user_with_attachments(
        "forked prompt",
        &[MessageAttachment::from_blob(
            "fork.png",
            "image/png",
            fork_blob,
        )],
    );
    let fork_assistant_call = LlmMessage {
        role: LlmRole::Assistant,
        content: vec![LlmContent::ToolCall {
            call_id: "fork-call".into(),
            provider_call_id: Some("p-fork".into()),
            name: "read".into(),
            arguments: serde_json::json!({"path": "fork.rs"}),
            raw_arguments: None,
        }],
        name: None,
        reasoning_content: None,
    };
    let forked = store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::SessionForked {
                input_token_anchor: None,
                source_session_id: "origin".into(),
                source_cursor: "5".into(),
                first_user_message: Some("forked prompt".into()),
                messages: vec![
                    TranscriptMessage::plain(fork_user),
                    TranscriptMessage::plain(fork_assistant_call),
                ],
            },
        ))
        .await
        .unwrap();

    let mut events = vec![
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: "fork-call".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success("fork tool output"),
            },
        ),
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "turn 1 with image".into(),
                attachments: vec![MessageAttachment::from_blob(
                    "screen.png",
                    "image/png",
                    user_blob,
                )],
                accepted_seq: None,
            },
        ),
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallRequested {
                call_id: "live-call-1".into(),
                provider_call_id: "p1".into(),
                tool_name: "grep".into(),
                arguments: r#"{"pattern":"hello"}"#.into(),
            },
        ),
    ];
    // Insert > EVENT_CHUNK non-visible events between declaration and settlement.
    events.extend((0..EVENT_CHUNK + 5).map(|_| {
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ModelIdChanged {
                model_id: "test-model".into(),
            },
        )
    }));
    events.push(DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::ToolCallSettled {
            call_id: "live-call-1".into(),
            outcome: ToolCallOutcome::Completed,
            result: ToolResult::success("matched line 42"),
        },
    ));
    events.push(DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: "turn 1 answer".into(),
            reasoning_content: None,
            thinking_blocks: Vec::new(),
            outcome: AssistantAttemptOutcome::Completed,
        },
    ));
    store.append_events(events).await.unwrap();

    append_compaction(store, session_id, "compaction summary").await;
    store
        .append_events(vec![
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "turn 2 question".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::RecapGenerated {
                    text: "session recap".into(),
                    source: "test".into(),
                },
            ),
        ])
        .await
        .unwrap();
    (forked.seq, fork_img_bytes, user_img_bytes)
}

async fn collect_all_pages(
    reader: &dyn ConversationTimelineReader,
    session_id: &SessionId,
    budget: PageBudget,
) -> Vec<(Vec<ConversationBlockDto>, Option<TimelineCursor>, bool)> {
    let mut pages = Vec::new();
    let mut before = None;
    for _ in 0..64 {
        let page = reader
            .page_before(session_id, before.as_ref(), budget)
            .await
            .unwrap();
        let next = page.older_cursor.clone();
        let has_older = page.has_older;
        pages.push((page.items, page.older_cursor, has_older));
        if !has_older {
            break;
        }
        before = next;
    }
    pages
}

#[tokio::test]
async fn sqlite_timeline_matches_jsonl_reader_across_turns_tools_compaction_fork_and_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new("shadow-parity");
    let store = Arc::new(CountingStore::new());
    let (fork_seq, fork_img_bytes, user_img_bytes) = build_rich_session(&store, &session_id).await;

    let jsonl = EventLogConversationTimeline::new(store.clone());
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());

    for budget in [
        PageBudget {
            max_items: 1,
            max_bytes: MAX_PAGE_BYTES,
        },
        PageBudget {
            max_items: 2,
            max_bytes: MAX_PAGE_BYTES,
        },
        PageBudget {
            max_items: 5,
            max_bytes: 280,
        },
        PageBudget {
            max_items: DEFAULT_PAGE_ITEMS,
            max_bytes: MAX_PAGE_BYTES,
        },
    ] {
        let sqlite_pages = collect_all_pages(&sqlite, &session_id, budget).await;
        let jsonl_pages = collect_all_pages(&jsonl, &session_id, budget).await;
        assert_eq!(sqlite_pages.len(), jsonl_pages.len(), "budget={budget:?}");
        for (idx, ((s_items, s_cur, s_more), (j_items, j_cur, j_more))) in
            sqlite_pages.iter().zip(jsonl_pages.iter()).enumerate()
        {
            assert_eq!(
                serde_json::to_value(s_items).unwrap(),
                serde_json::to_value(j_items).unwrap(),
                "items mismatch on page {idx} for budget {budget:?}"
            );
            assert_eq!(s_cur, j_cur, "cursor mismatch on page {idx}");
            assert_eq!(s_more, j_more, "has_older mismatch on page {idx}");
        }
    }

    let full_budget = PageBudget {
        max_items: DEFAULT_PAGE_ITEMS,
        max_bytes: MAX_PAGE_BYTES,
    };
    let full_page = sqlite
        .page_before(&session_id, None, full_budget)
        .await
        .unwrap();
    let hydrated_images: Vec<Vec<u8>> = full_page
        .items
        .iter()
        .filter_map(|block| match block {
            ConversationBlockDto::User { attachments, .. } if !attachments.is_empty() => {
                Some(BASE64_STANDARD.decode(&attachments[0].content).unwrap())
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        hydrated_images,
        vec![fork_img_bytes.clone(), user_img_bytes.clone()]
    );

    // Raw base64 must stay outside SQLite `block_json`.
    let conn = Connection::open(dir.path().join(FILE_NAME)).unwrap();
    let stored_blob_jsons: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT block_json FROM timeline_items WHERE session_id = ?1")
            .unwrap();
        stmt.query_map(params![session_id.as_str()], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let encoded_user_img = BASE64_STANDARD.encode(&user_img_bytes);
    assert!(
        stored_blob_jsons
            .iter()
            .all(|json| !json.contains(&encoded_user_img)),
        "SQLite timeline must store compact blob references, never raw base64"
    );

    // Second compaction replaces older `compact-current` globally across all page sizes.
    append_compaction(&store, &session_id, "newest compaction summary").await;
    let full_after = sqlite
        .page_before(&session_id, None, full_budget)
        .await
        .unwrap();
    let jsonl_after = jsonl
        .page_before(&session_id, None, full_budget)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&full_after.items).unwrap(),
        serde_json::to_value(&jsonl_after.items).unwrap()
    );
    let paged_one_by_one: Vec<ConversationBlockDto> = collect_all_pages(
        &sqlite,
        &session_id,
        PageBudget {
            max_items: 1,
            max_bytes: MAX_PAGE_BYTES,
        },
    )
    .await
    .into_iter()
    .rev()
    .flat_map(|(items, _, _)| items)
    .collect();
    assert_eq!(
        serde_json::to_value(&paged_one_by_one).unwrap(),
        serde_json::to_value(&full_after.items).unwrap(),
        "SQLite pagination must stay deduplicated and page-size invariant across compactions"
    );

    for bad_cursor in [
        TimelineCursor::from_position(TimelinePosition::ForkItem {
            event_seq: fork_seq,
            item_index: 99,
        }),
        TimelineCursor::from_position(TimelinePosition::ForkItem {
            event_seq: fork_seq + 1,
            item_index: 0,
        }),
    ] {
        assert!(matches!(
            sqlite
                .page_before(
                    &session_id,
                    Some(&bad_cursor),
                    PageBudget {
                        max_items: 10,
                        max_bytes: MAX_PAGE_BYTES,
                    },
                )
                .await,
            Err(ConversationTimelineError::InvalidCursor)
        ));
    }
}

#[tokio::test]
async fn sqlite_timeline_avoids_jsonl_rescan_and_supports_concurrent_wal_reads() {
    let dir = tempfile::tempdir().unwrap();
    let session_id = SessionId::new("zero-rescan");
    let store = Arc::new(CountingStore::new());
    let (fork_seq, _, _) = build_rich_session(&store, &session_id).await;

    let sqlite = Arc::new(SqliteConversationTimeline::open_in_projects_dir(
        dir.path(),
        store.clone(),
    ));
    let budget = PageBudget {
        max_items: 2,
        max_bytes: MAX_PAGE_BYTES,
    };

    let first_pages = collect_all_pages(sqlite.as_ref(), &session_id, budget).await;
    assert!(store.replay_calls() > 0);
    store.reset_replay_calls();

    // Steady-state deep pagination and ForkItem queries must NOT rescan JSONL.
    let second_pages = collect_all_pages(sqlite.as_ref(), &session_id, budget).await;
    assert_eq!(second_pages.len(), first_pages.len());
    let fork_cursor = TimelineCursor::from_position(TimelinePosition::ForkItem {
        event_seq: fork_seq,
        item_index: 2,
    });
    let fork_page = sqlite
        .page_before(&session_id, Some(&fork_cursor), budget)
        .await
        .unwrap();
    assert_eq!(fork_page.items.len(), 2);
    assert_eq!(store.replay_calls(), 0);
    assert!(
        sqlite
            .sync_lanes
            .lock()
            .get(&session_id)
            .and_then(Weak::upgrade)
            .is_none(),
        "idle sync lane must drop its strong reference after sync completes"
    );

    // Concurrent WAL readers + concurrent writer on another session run cleanly in parallel.
    let writer_session = SessionId::new("concurrent-writer");
    seed_user_session(&store, &writer_session, "writer seed").await;
    let expected_pages = first_pages.len();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let reader = Arc::clone(&sqlite);
        let sid = session_id.clone();
        handles.push(tokio::spawn(async move {
            let pages = collect_all_pages(reader.as_ref(), &sid, budget).await;
            assert_eq!(pages.len(), expected_pages);
        }));
    }
    let writer_timeline = Arc::clone(&sqlite);
    let writer_store = Arc::clone(&store);
    let writer_sid = writer_session.clone();
    handles.push(tokio::spawn(async move {
        for idx in 0..4 {
            writer_store
                .append_event(DurableEvent::session(
                    writer_sid.clone(),
                    DurableEventPayload::RecapGenerated {
                        text: format!("recap-{idx}"),
                        source: "test".into(),
                    },
                ))
                .await
                .unwrap();
            let page = writer_timeline
                .page_before(&writer_sid, None, budget)
                .await
                .unwrap();
            assert!(!page.items.is_empty());
        }
    }));
    for handle in handles {
        handle.await.unwrap();
    }
    assert!(
        sqlite.db.idle_reader_count() >= 1,
        "file-backed WAL reads must reuse the dedicated read-only connection pool"
    );
    drop(sqlite);

    // Reopening SQLite serves pages with zero JSONL reads and zero sync_lane allocation.
    let reopened = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    store.reset_replay_calls();
    let reopened_pages = collect_all_pages(&reopened, &session_id, budget).await;
    assert_eq!(reopened_pages.len(), first_pages.len());
    assert_eq!(store.replay_calls(), 0);
    assert!(reopened.sync_lanes.lock().is_empty());

    // Appending 1 new event performs only 1 incremental chunk read.
    store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::RecapGenerated {
                text: "incremental tail".into(),
                source: "test".into(),
            },
        ))
        .await
        .unwrap();
    let updated = reopened
        .page_before(&session_id, None, budget)
        .await
        .unwrap();
    assert!(matches!(
        updated.items.last(),
        Some(ConversationBlockDto::Recap { text, .. }) if text == "incremental tail"
    ));
    assert_eq!(store.replay_calls(), 1);
}

#[tokio::test]
async fn sqlite_timeline_self_heals_after_corruption_schema_bump_db_deletion_and_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(FILE_NAME);
    let session_id = SessionId::new("self-heal-timeline");
    let store = Arc::new(CountingStore::new());
    seed_user_session(&store, &session_id, "original prompt").await;

    let budget = PageBudget {
        max_items: DEFAULT_PAGE_ITEMS,
        max_bytes: MAX_PAGE_BYTES,
    };
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    let initial = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(initial.items.len(), 1);
    let initial_json = serde_json::to_value(&initial.items).unwrap();

    // Case A: Corrupt DB file on disk -> self-heals on next query.
    sqlite.db.close_connections();
    std::fs::write(&db_path, b"corrupted sqlite bytes").unwrap();
    let after_corrupt = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(
        serde_json::to_value(&after_corrupt.items).unwrap(),
        initial_json
    );

    // Case B: Schema user_version mismatch -> recreates DB and rebuilds.
    sqlite.db.close_connections();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 999;").unwrap();
    }
    let after_bump = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(
        serde_json::to_value(&after_bump.items).unwrap(),
        initial_json
    );

    // Case C: External DB deletion -> rebuilds from JSONL.
    sqlite.db.close_connections();
    remove_db_files(&db_path);
    let after_delete = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(
        serde_json::to_value(&after_delete.items).unwrap(),
        initial_json
    );

    // Case D: Full explicit rebuild_all() (drains active WAL reader pool cleanly on Windows too).
    sqlite.rebuild_all().await;
    let after_rebuild = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(
        serde_json::to_value(&after_rebuild.items).unwrap(),
        initial_json
    );

    // Case E: Session deleted and recreated with the SAME SessionId -> rebuilds without stale rows.
    store.delete_session(&session_id).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    seed_user_session(&store, &session_id, "recreated prompt").await;
    let recreated = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert!(matches!(
        recreated.items.as_slice(),
        [ConversationBlockDto::User { text, .. }] if text == "recreated prompt"
    ));
}

#[tokio::test]
async fn sqlite_timeline_respects_confirmed_watermark_and_blocks_uncertain_durability() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(FILE_NAME);
    let session_id = SessionId::new("watermark-strict");
    let store = Arc::new(CountingStore::new());
    seed_user_session(&store, &session_id, "confirmed message").await;

    let budget = PageBudget {
        max_items: DEFAULT_PAGE_ITEMS,
        max_bytes: MAX_PAGE_BYTES,
    };
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    let confirmed = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(confirmed.items.len(), 1);

    store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "unconfirmed message".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
    store.uncertain_durability.store(true, Ordering::SeqCst);

    assert!(matches!(
        sqlite.page_before(&session_id, None, budget).await,
        Err(ConversationTimelineError::Storage(
            StorageError::DurabilityUncertain { .. }
        ))
    ));

    let conn = Connection::open(&db_path).unwrap();
    let projected_seq: i64 = conn
        .query_row(
            "SELECT projected_seq FROM timeline_sessions WHERE session_id = ?1",
            params![session_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(projected_seq, 1);
    drop(conn);

    store.uncertain_durability.store(false, Ordering::SeqCst);
    let caught_up = sqlite.page_before(&session_id, None, budget).await.unwrap();
    assert_eq!(caught_up.items.len(), 2);
    assert!(matches!(
        caught_up.items.last(),
        Some(ConversationBlockDto::User { text, .. }) if text == "unconfirmed message"
    ));
}

fn assert_pages_equal(
    actual: &[(Vec<ConversationBlockDto>, Option<TimelineCursor>, bool)],
    expected: &[(Vec<ConversationBlockDto>, Option<TimelineCursor>, bool)],
    context: &str,
) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{context}: page count mismatch"
    );
    for (idx, ((a_items, a_cur, a_more), (e_items, e_cur, e_more))) in
        actual.iter().zip(expected.iter()).enumerate()
    {
        assert_eq!(
            serde_json::to_value(a_items).unwrap(),
            serde_json::to_value(e_items).unwrap(),
            "{context}: items mismatch on page {idx}"
        );
        assert_eq!(a_cur, e_cur, "{context}: cursor mismatch on page {idx}");
        assert_eq!(
            a_more, e_more,
            "{context}: has_older mismatch on page {idx}"
        );
    }
}

#[tokio::test]
async fn incremental_chunk_corruption_rebuild_resyncs_from_start_without_dropping_history() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(FILE_NAME);
    let session_id = SessionId::new("incremental-corrupt-resync");
    let store = Arc::new(CountingStore::new());
    seed_user_session(&store, &session_id, "user-1").await;
    let call_id = ToolCallId::from("call-1".to_owned());
    store
        .append_events(vec![
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "user-2".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallRequested {
                    call_id: call_id.clone(),
                    provider_call_id: "provider-call-1".into(),
                    tool_name: "read".into(),
                    arguments: r#"{"path":"README.md"}"#.into(),
                },
            ),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallSettled {
                    call_id,
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success("ok"),
                },
            ),
        ])
        .await
        .unwrap();

    let budget = PageBudget {
        max_items: 2,
        max_bytes: MAX_PAGE_BYTES,
    };
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    let jsonl = EventLogConversationTimeline::new(store.clone());

    let initial_sqlite = collect_all_pages(&sqlite, &session_id, budget).await;
    let initial_jsonl = collect_all_pages(&jsonl, &session_id, budget).await;
    assert_pages_equal(&initial_sqlite, &initial_jsonl, "initial sync");

    // Append one incremental tail event, then drop `timeline_items` while leaving
    // `timeline_sessions` intact so `sync_session` enters incremental `apply_event_chunk` and
    // triggers a recoverable SQLite error + `rebuild_after_corruption` on attempt 0.
    store
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "user-3".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE timeline_items;").unwrap();
    }

    let expected = collect_all_pages(&jsonl, &session_id, budget).await;
    let recovered = collect_all_pages(&sqlite, &session_id, budget).await;
    assert_pages_equal(
        &recovered,
        &expected,
        "incremental corruption rebuild must resync full history from seq 0",
    );

    // Steady-state reads must now be served directly from the healed SQLite DB with 0 JSONL reads.
    store.reset_replay_calls();
    let steady = collect_all_pages(&sqlite, &session_id, budget).await;
    assert_pages_equal(&steady, &expected, "steady-state after incremental resync");
    assert_eq!(store.replay_calls(), 0);
}

#[tokio::test]
async fn multi_chunk_initial_sync_corruption_on_second_chunk_resyncs_completely() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(FILE_NAME);
    let session_id = SessionId::new("multi-chunk-corrupt-resync");
    let store = Arc::new(CountingStore::new());
    seed_user_session(&store, &session_id, "msg-0").await;

    let extra_events: Vec<DurableEvent> = (1..(EVENT_CHUNK + 20))
        .map(|idx| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("msg-{idx}"),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            )
        })
        .collect();
    store.append_events(extra_events).await.unwrap();

    // Trigger SQLite schema corruption right before chunk #2 (`replay_from_limited`) is applied.
    let db_path_for_hook = db_path.clone();
    store.set_on_replay_from_limited(move || {
        let conn = Connection::open(&db_path_for_hook).unwrap();
        conn.execute_batch("DROP TABLE timeline_items;").unwrap();
    });

    let budget = PageBudget {
        max_items: DEFAULT_PAGE_ITEMS,
        max_bytes: MAX_PAGE_BYTES,
    };
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    let jsonl = EventLogConversationTimeline::new(store.clone());

    let expected = collect_all_pages(&jsonl, &session_id, budget).await;
    let recovered = collect_all_pages(&sqlite, &session_id, budget).await;
    assert_pages_equal(
        &recovered,
        &expected,
        "corruption on chunk #2 must trigger full resync instead of losing chunk #1",
    );

    store.reset_replay_calls();
    let steady = collect_all_pages(&sqlite, &session_id, budget).await;
    assert_pages_equal(&steady, &expected, "steady-state after multi-chunk resync");
    assert_eq!(store.replay_calls(), 0);
}

#[tokio::test]
#[ignore = "release performance benchmark; run with --release -- --ignored --nocapture"]
async fn bench_timeline_sync_and_latest_page() {
    use std::{collections::BTreeMap, hint::black_box, time::Instant};

    use crate::http::{
        conversation_timeline::ConfirmedSessionHead,
        projection::snapshot::decorate_latest_raw_timeline_items,
    };

    let session_id = SessionId::new("bench-timeline-session");
    let store = Arc::new(CountingStore::new());
    seed_user_session(&store, &session_id, "Analyze repository performance").await;

    let payload_2k = "x".repeat(2048);
    let mut events = Vec::with_capacity(500);
    for i in 0..125 {
        let call_id = ToolCallId::new(format!("call-{i:04}"));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: format!("Turn {i} user prompt"),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallRequested {
                provider_call_id: format!("prov-{i:04}"),
                call_id: call_id.clone(),
                tool_name: "read".into(),
                arguments: format!(r#"{{"path":"src/mod_{i:03}.rs"}}"#),
            },
        ));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
                result: astrcode_core::tool::ToolResult::success(payload_2k.clone()),
            },
        ));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::AssistantMessage {
                message_id: new_message_id(),
                text: format!("Turn {i} assistant summary with findings."),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ));
    }
    store.append_events(events).await.unwrap();

    let model = store.session_read_model(&session_id).await.unwrap();
    let head = ConfirmedSessionHead {
        confirmed_seq: model.stats.last_seq,
        session_created_ns: model.stats.created_at.as_nanosecond().to_string(),
    };
    let budget = PageBudget {
        max_items: DEFAULT_PAGE_ITEMS,
        max_bytes: MAX_PAGE_BYTES,
    };

    // 1. Cold sync of 500 events into SQLite.
    let mut sync_samples = Vec::with_capacity(7);
    for _ in 0..7 {
        let dir = tempfile::tempdir().unwrap();
        let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
        let start = Instant::now();
        let page = sqlite
            .page_before_at_head(&session_id, Some(&head), None, budget)
            .await
            .unwrap();
        black_box(page.items.len());
        sync_samples.push(start.elapsed().as_secs_f64() * 1e3);
    }
    sync_samples.sort_by(f64::total_cmp);

    // 2. 100 latest-page fetches + decoration + JSON response encoding (steady state).
    let dir = tempfile::tempdir().unwrap();
    let sqlite = SqliteConversationTimeline::open_in_projects_dir(dir.path(), store.clone());
    let _ = sqlite
        .page_before_at_head(&session_id, Some(&head), None, budget)
        .await
        .unwrap();
    let approvals = BTreeMap::new();
    let mut page_samples = Vec::with_capacity(11);
    for _ in 0..11 {
        let start = Instant::now();
        for _ in 0..100 {
            let mut page = sqlite
                .page_before_raw_at_head(&session_id, Some(&head), None, budget)
                .await
                .unwrap();
            decorate_latest_raw_timeline_items(&mut page.items, true, &approvals);
            let encoded = serde_json::to_vec(&page.items).unwrap();
            black_box(encoded.len());
        }
        page_samples.push(start.elapsed().as_secs_f64() * 1e3);
    }
    page_samples.sort_by(f64::total_cmp);

    println!(
        "BENCH server/timeline_sync_500_events: median={:.2} ms",
        sync_samples[sync_samples.len() / 2]
    );
    println!(
        "BENCH server/timeline_latest_page_100x_json: median={:.2} ms",
        page_samples[page_samples.len() / 2]
    );
}
