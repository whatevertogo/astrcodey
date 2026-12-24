use std::sync::Arc;

use astrcode_core::{
    compaction::CompactStrategy,
    event::{
        CompactionDetails, DurableEvent, DurableEventPayload, ParentSessionRef, Phase,
        TranscriptRewriteReason, transcript_prefix_fingerprint,
    },
    llm::{LlmMessage, TranscriptMessage},
    types::{SessionId, TurnId},
};
use tempfile::tempdir;

use super::FileSystemSessionRepository;
use crate::{
    CompactSnapshotInput, EventReader, SessionEventJournal, SessionQuery, SessionReader,
    SessionStore, StorageError, ToolResultArtifactInput, ToolResultArtifactStore,
    event_log::EventLog,
    test_support::{started_event, user_event},
};

#[tokio::test]
async fn synced_append_stays_hidden_and_sticky_until_exact_retry_or_reopen() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("uncertain-compact");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();
    repo.append_event(user_event(&session_id, "original"))
        .await
        .unwrap();
    repo.sync_durable_events(&session_id).await.unwrap();

    let before = repo.session_read_model(&session_id).await.unwrap();
    let rewrite = DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::TranscriptRewritten {
            source_seq: before.stats.last_seq,
            source_fingerprint: transcript_prefix_fingerprint(
                &before.system_prompt.text,
                &before
                    .model_context
                    .messages
                    .iter()
                    .map(|message| message.message.clone())
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
            messages: vec![TranscriptMessage::plain(LlmMessage::user("summary"))],
            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                trigger: "manual".into(),
                pre_tokens: 10,
                post_tokens: 2,
                summary: "summary".into(),
                transcript_path: None,
                strategy: CompactStrategy::Manual {
                    keep_recent_turns: None,
                },
            }),
        },
    );
    let meta = repo.get_or_open_meta(&session_id).await.unwrap();
    meta.log.fail_next_sync().await.unwrap();

    let error = repo
        .append_events_and_sync(vec![rewrite])
        .await
        .unwrap_err();
    let pending_seq = error.uncertain_through_seq().unwrap();
    assert_eq!(pending_seq, 2);
    assert!(!error.is_retryable());
    let still_confirmed = repo.session_read_model(&session_id).await.unwrap();
    assert_eq!(still_confirmed.stats.last_seq, 1);
    assert_eq!(still_confirmed.first_user_message(), Some("original"));
    assert!(matches!(
        repo.ensure_no_uncertain_durability(&session_id).await,
        Err(StorageError::DurabilityUncertain { through_seq: 2, .. })
    ));
    assert!(matches!(
        repo.replay_events(&session_id).await,
        Err(StorageError::DurabilityUncertain { through_seq: 2, .. })
    ));
    let cursor = "1".to_owned();
    assert!(matches!(
        repo.replay_from_limited(&session_id, &cursor, 1).await,
        Err(StorageError::DurabilityUncertain { through_seq: 2, .. })
    ));
    assert!(matches!(
        repo.append_event(user_event(&session_id, "must be blocked"))
            .await,
        Err(StorageError::DurabilityUncertain { through_seq: 2, .. })
    ));
    assert!(matches!(
        repo.retry_uncertain_sync(&session_id, pending_seq + 1)
            .await,
        Err(StorageError::InvalidEvent(_))
    ));

    let confirmed = repo
        .retry_uncertain_sync(&session_id, pending_seq)
        .await
        .unwrap();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(
        repo.replay_from_limited(&session_id, &cursor, 1)
            .await
            .unwrap(),
        confirmed
    );
    assert!(
        repo.retry_uncertain_sync(&session_id, pending_seq)
            .await
            .unwrap()
            .is_empty()
    );
    let compacted = repo.session_read_model(&session_id).await.unwrap();
    assert_eq!(compacted.stats.last_seq, 2);
    assert_eq!(compacted.model_context.messages.len(), 1);
    assert_eq!(
        compacted.model_context.messages[0]
            .message
            .joined_display_text("\n"),
        "summary"
    );

    meta.log.fail_next_sync().await.unwrap();
    let reopen_error = repo
        .append_events_and_sync(vec![user_event(&session_id, "survives reopen")])
        .await
        .unwrap_err();
    assert_eq!(reopen_error.uncertain_through_seq(), Some(3));
    let event_log_path = FileSystemSessionRepository::event_log_path(&meta.dir, &session_id);
    drop(meta);
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    EventLog::fail_next_open_sync_for_testing(event_log_path.clone());
    assert!(matches!(
        reopened.list_session_summaries().await,
        Err(StorageError::Io(error)) if error.to_string().contains("injected fsync failure")
    ));
    EventLog::fail_next_open_sync_for_testing(event_log_path);
    assert!(matches!(
        reopened.session_read_model(&session_id).await,
        Err(StorageError::Io(error)) if error.to_string().contains("injected fsync failure")
    ));
    let recovered = reopened.session_read_model(&session_id).await.unwrap();
    assert_eq!(recovered.stats.last_seq, 3);
    assert_eq!(recovered.first_user_message(), Some("original"));
    assert_eq!(recovered.model_context.messages.len(), 2);
}

#[tokio::test]
async fn recycled_read_model_is_read_only_and_preserves_child_identity() {
    let dir = tempdir().unwrap();
    let parent_id = SessionId::new("session-parent");
    let child_id = SessionId::new("session-child");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());

    repo.create_session(started_event(&parent_id))
        .await
        .unwrap();
    let mut child_started = started_event(&child_id);
    let DurableEventPayload::SessionStarted(started) = &mut child_started.payload else {
        unreachable!("test fixture must contain SessionStarted");
    };
    started.parent = Some(ParentSessionRef {
        session_id: parent_id.clone(),
    });
    started.source_extension = Some("test".into());
    repo.create_session(child_started).await.unwrap();
    repo.append_event(user_event(&child_id, "preserved"))
        .await
        .unwrap();
    repo.sync_durable_events(&child_id).await.unwrap();

    repo.recycle_session(&child_id).await.unwrap();
    assert!(matches!(
        repo.session_read_model(&child_id).await,
        Err(StorageError::NotFound(_))
    ));
    let recycled_dir = repo.find_recycled_session_dir(&child_id).await.unwrap();
    let recycled_plain = FileSystemSessionRepository::event_log_path(&recycled_dir, &child_id);
    let recycled_zst = crate::zstd_file::with_zstd_extension(&recycled_plain);
    assert!(
        !recycled_plain.exists() && recycled_zst.is_file(),
        "recycled cold session log must be stored compressed as .jsonl.zst"
    );

    let recycled = repo.recycled_session_read_model(&child_id).await.unwrap();
    assert_eq!(
        recycled
            .identity
            .parent
            .as_ref()
            .map(|parent| &parent.session_id),
        Some(&parent_id)
    );
    assert_eq!(recycled.first_user_message(), Some("preserved"));
    let recycled_events = repo
        .replay_events_active_or_recycled(&child_id)
        .await
        .unwrap();
    assert_eq!(recycled_events.len(), 2);
    let after_start = repo
        .replay_from_active_or_recycled_limited(&child_id, &recycled_events[0].seq.to_string(), 1)
        .await
        .unwrap();
    assert_eq!(after_start, recycled_events[1..]);
    assert!(matches!(
        repo.session_read_model(&child_id).await,
        Err(StorageError::NotFound(_))
    ));

    repo.restore_session(&child_id).await.unwrap();
    let restored_dir = repo.find_session_dir(&child_id).await.unwrap();
    let restored_plain = FileSystemSessionRepository::event_log_path(&restored_dir, &child_id);
    let restored_zst = crate::zstd_file::with_zstd_extension(&restored_plain);
    assert!(
        restored_plain.is_file() && !restored_zst.exists(),
        "restored active session log must be plaintext .jsonl for SparseOffsetIndex"
    );
    assert_eq!(
        repo.session_read_model(&child_id)
            .await
            .unwrap()
            .identity
            .session_id,
        child_id
    );
    repo.append_event(user_event(&child_id, "after restore"))
        .await
        .unwrap();
}

#[tokio::test]
async fn tool_result_artifacts_stay_inside_the_session_directory() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("session-artifacts");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();

    let artifact = repo
        .write_tool_result_artifact(
            &session_id,
            ToolResultArtifactInput {
                call_id: "call-1".into(),
                tool_name: "shell".into(),
                content: "artifact content".into(),
            },
        )
        .await
        .unwrap();
    let artifact_id = artifact.artifact_id;
    let slice = repo
        .read_tool_result_artifact(&session_id, &artifact_id, 0, 100)
        .await
        .unwrap();
    assert_eq!(slice.content, "artifact content");

    let error = repo
        .read_tool_result_artifact(&session_id, "../outside.txt", 0, 100)
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::InvalidId(_)));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        use crate::SessionPathResolver;

        let artifact_dir = repo
            .session_store_dir(&session_id)
            .await
            .unwrap()
            .unwrap()
            .join("tool-results");
        let artifact_path = artifact_dir.join(&artifact_id);
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        std::fs::remove_file(&artifact_path).unwrap();
        symlink(&outside, &artifact_path).unwrap();

        let error = repo
            .read_tool_result_artifact(&session_id, &artifact_id, 0, 100)
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::InvalidId(_)));
    }
}

#[tokio::test]
async fn filesystem_repository_enforces_owner_validation_and_append_order() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("session-ordered");
    let projects_base = dir.path().to_path_buf();
    let repo = Arc::new(FileSystemSessionRepository::with_projects_base(
        projects_base.clone(),
    ));
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();
    let initial_model = repo.session_read_model(&session_id).await.unwrap();
    assert!(Arc::ptr_eq(
        &initial_model,
        &repo.session_read_model(&session_id).await.unwrap()
    ));

    let competing = FileSystemSessionRepository::with_projects_base(projects_base);
    assert!(matches!(
        competing.session_read_model(&session_id).await,
        Err(StorageError::LockError(_))
    ));

    let invalid = started_event(&session_id);
    assert!(matches!(
        repo.append_event(invalid).await,
        Err(StorageError::InvalidEvent(_))
    ));
    assert_eq!(repo.replay_events(&session_id).await.unwrap().len(), 1);

    let mut appends = Vec::new();
    for index in 0..32 {
        let repo = Arc::clone(&repo);
        let session_id = session_id.clone();
        appends.push(tokio::spawn(async move {
            repo.append_event(user_event(&session_id, &format!("message-{index}")))
                .await
        }));
    }

    let mut sequences = Vec::new();
    for append in appends {
        sequences.push(append.await.unwrap().unwrap().seq);
    }
    sequences.sort_unstable();

    assert_eq!(sequences, (1..=32).collect::<Vec<_>>());
    let model = repo.session_read_model(&session_id).await.unwrap();
    assert!(!Arc::ptr_eq(&initial_model, &model));
    assert_eq!(initial_model.stats.last_seq, 0);
    assert!(Arc::ptr_eq(
        &model,
        &repo.session_read_model(&session_id).await.unwrap()
    ));
    assert_eq!(model.stats.last_seq, 32);
    assert_eq!(model.stats.event_count, 33);
    assert_eq!(model.model_context.messages.len(), 32);
    assert_eq!(repo.replay_events(&session_id).await.unwrap().len(), 33);
}

#[tokio::test]
async fn filesystem_repository_cold_and_hot_summaries_are_equivalent() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("session-summary");
    let turn_id = TurnId::new("turn-summary");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());

    repo.create_session(started_event(&session_id))
        .await
        .unwrap();
    repo.append_event(user_event(&session_id, "summary title"))
        .await
        .unwrap();
    repo.append_event(DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::ModelIdChanged {
            model_id: "model-b".into(),
        },
    ))
    .await
    .unwrap();
    repo.append_event(DurableEvent::turn(
        session_id.clone(),
        turn_id,
        DurableEventPayload::TurnStarted,
    ))
    .await
    .unwrap();
    repo.sync_durable_events(&session_id).await.unwrap();

    let hot = repo.list_session_summaries().await.unwrap();
    assert_eq!(hot.len(), 1);
    assert_eq!(hot[0].model_id, "model-b");
    assert_eq!(hot[0].phase, Phase::Thinking);
    assert_eq!(hot[0].first_user_message.as_deref(), Some("summary title"));
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let cold = reopened.list_session_summaries().await.unwrap();
    assert_eq!(cold, hot);
}

#[cfg(any(unix, windows))]
fn rewrite_preserving_len_and_mtime(path: &std::path::Path, from: &str, to: &str) {
    let metadata = std::fs::metadata(path).unwrap();
    let original_modified = metadata.modified().unwrap();
    let before_stamp = super::log_stamp::LogStamp::read(path);
    let rewritten = std::fs::read_to_string(path).unwrap().replace(from, to);
    assert_eq!(rewritten.len() as u64, metadata.len());

    // Windows NTFS `ChangeTime` 跟随约 15.625ms 的内核时钟节拍推进，
    // 若测试在同一节拍内完成改写则需等到下一个节拍再复写。
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    loop {
        std::fs::write(path, &rewritten).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(original_modified)
            .unwrap();
        if super::log_stamp::LogStamp::read(path) != before_stamp
            || std::time::Instant::now() >= deadline
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn settled_history_skips_startup_replay_until_its_cache_or_log_changes() {
    let dir = tempdir().unwrap();
    let settled = SessionId::new("settled");
    let unfinished = SessionId::new("unfinished");
    let new_repo = || FileSystemSessionRepository::with_projects_base(dir.path().into());
    let repo = new_repo();
    for id in [&settled, &unfinished] {
        repo.create_session(started_event(id)).await.unwrap();
    }
    repo.append_events_and_sync(vec![DurableEvent::session(
        settled.clone(),
        DurableEventPayload::ModelIdChanged {
            model_id: "old-model".into(),
        },
    )])
    .await
    .unwrap();
    repo.append_events_and_sync(vec![DurableEvent::turn(
        unfinished.clone(),
        TurnId::new("interrupted-turn"),
        DurableEventPayload::TurnStarted,
    )])
    .await
    .unwrap();
    let session_dir = repo.find_session_dir(&settled).await.unwrap();
    let log_path = FileSystemSessionRepository::event_log_path(&session_dir, &settled);
    let index_path = repo.index.db_path().to_path_buf();
    let expected = repo.list_session_summaries().await.unwrap();
    drop(repo);

    let reopened = new_repo();
    assert_eq!(
        reopened.sessions_to_inspect_on_startup().await.unwrap(),
        vec![unfinished.clone()]
    );
    let both = vec![settled.clone(), unfinished.clone()];
    for id in &both {
        reopened.session_read_model(id).await.unwrap();
    }
    drop(reopened);

    let reopened = new_repo();
    assert_eq!(
        reopened.sessions_to_inspect_on_startup().await.unwrap(),
        vec![unfinished.clone()]
    );
    EventLog::fail_next_open_sync_for_testing(log_path.clone());
    assert_eq!(reopened.list_session_summaries().await.unwrap(), expected);
    assert!(matches!(
        reopened.session_read_model(&settled).await,
        Err(StorageError::Io(_))
    ));

    // 破坏 SQLite 索引后，启动检查应自动重建并要求重检全部会话；重新打开会话后自动修复索引。
    reopened.index.close_connection();
    std::fs::write(&index_path, b"corrupted sqlite index payload").unwrap();
    assert_eq!(
        reopened.sessions_to_inspect_on_startup().await.unwrap(),
        both
    );
    assert_eq!(reopened.list_session_summaries().await.unwrap(), expected);
    reopened.session_read_model(&settled).await.unwrap();
    assert_eq!(
        reopened.sessions_to_inspect_on_startup().await.unwrap(),
        vec![unfinished.clone()]
    );
    drop(reopened);

    // Restoring the original mtime and length cannot make rewritten bytes match the cache.
    rewrite_preserving_len_and_mtime(&log_path, "old-model", "new-model");
    let reopened = new_repo();
    assert_eq!(
        reopened.sessions_to_inspect_on_startup().await.unwrap(),
        both
    );
    assert_eq!(
        reopened.list_session_summaries().await.unwrap()[0].model_id,
        "new-model"
    );
}

#[tokio::test]
async fn all_session_summaries_include_nested_lineage_while_catalog_stays_root_only() {
    let dir = tempdir().unwrap();
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let root_id = SessionId::new("summary-root");
    let child_id = SessionId::new("summary-child");
    let grandchild_id = SessionId::new("summary-grandchild");
    let sibling_id = SessionId::new("summary-sibling");

    repo.create_session(started_event(&root_id)).await.unwrap();
    for (session_id, parent_id, extension) in [
        (&child_id, &root_id, "agent-a"),
        (&grandchild_id, &child_id, "agent-b"),
        (&sibling_id, &root_id, "agent-c"),
    ] {
        let mut event = started_event(session_id);
        let DurableEventPayload::SessionStarted(started) = &mut event.payload else {
            unreachable!("fixture must be SessionStarted");
        };
        started.parent = Some(ParentSessionRef {
            session_id: parent_id.clone(),
        });
        started.source_extension = Some(extension.into());
        repo.create_session(event).await.unwrap();
    }

    let catalog = repo.list_session_summaries().await.unwrap();
    assert_eq!(
        catalog
            .iter()
            .map(|summary| &summary.session_id)
            .collect::<Vec<_>>(),
        vec![&root_id]
    );
    let all = repo.list_all_session_summaries().await.unwrap();
    assert_eq!(
        all.iter()
            .map(|summary| summary.session_id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "summary-child",
            "summary-grandchild",
            "summary-root",
            "summary-sibling",
        ]
    );

    drop(repo);
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    assert_eq!(reopened.list_all_session_summaries().await.unwrap(), all);

    let invalid_base = dir.path().join("not-a-directory");
    let invalid_repo = FileSystemSessionRepository::with_projects_base(invalid_base.clone());
    std::fs::remove_dir(&invalid_base).unwrap();
    std::fs::write(&invalid_base, "occupied").unwrap();
    assert!(matches!(
        invalid_repo.list_all_sessions().await,
        Err(StorageError::Io(_))
    ));
}

#[tokio::test]
async fn session_listing_skips_unreadable_event_logs() {
    let dir = tempdir().unwrap();
    let good_id = SessionId::new("summary-good");
    let corrupt_id = SessionId::new("summary-corrupt");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&good_id)).await.unwrap();
    repo.append_event(user_event(&good_id, "visible"))
        .await
        .unwrap();
    repo.sync_durable_events(&good_id).await.unwrap();
    repo.create_session(started_event(&corrupt_id))
        .await
        .unwrap();
    repo.sync_durable_events(&corrupt_id).await.unwrap();

    let corrupt_dir = repo.find_session_dir(&corrupt_id).await.unwrap();
    drop(repo);

    // 缺少事件信封字段的记录应被归类为损坏。
    std::fs::write(
        corrupt_dir.join(format!("session-{corrupt_id}.jsonl")),
        "{\"seq\":0,\"id\":\"e01e3057-faa3-4cc0-9a05-fddbd136b8e9\"}\n",
    )
    .unwrap();

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let catalog = reopened.list_session_catalog().await.unwrap();
    assert_eq!(catalog.corrupt_log_count, 1);
    assert_eq!(catalog.unsupported_log_count, 0);
    assert_eq!(
        catalog
            .summaries
            .iter()
            .map(|summary| &summary.session_id)
            .collect::<Vec<_>>(),
        vec![&good_id]
    );
    let all = reopened.list_all_session_summaries().await.unwrap();
    assert_eq!(
        all.iter()
            .map(|summary| &summary.session_id)
            .collect::<Vec<_>>(),
        vec![&good_id]
    );
    // 直接打开该会话仍按严格解码失败，不被列表的跳过掩盖。
    assert!(matches!(
        reopened.session_read_model(&corrupt_id).await,
        Err(StorageError::CorruptLog(_))
    ));
}

#[tokio::test]
async fn delete_session_closes_open_writer_before_removing_tree() {
    let dir = tempdir().unwrap();
    let parent_id = SessionId::new("delete-parent");
    let child_id = SessionId::new("delete-child");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());

    repo.create_session(started_event(&parent_id))
        .await
        .unwrap();
    let mut child_started = started_event(&child_id);
    let DurableEventPayload::SessionStarted(started) = &mut child_started.payload else {
        unreachable!("fixture must contain SessionStarted");
    };
    started.parent = Some(ParentSessionRef {
        session_id: parent_id.clone(),
    });
    started.source_extension = Some("test".into());
    repo.create_session(child_started).await.unwrap();
    repo.append_event(user_event(&child_id, "dirty write"))
        .await
        .unwrap();

    let parent_dir = repo.find_session_dir(&parent_id).await.unwrap();
    repo.delete_session(&parent_id).await.unwrap();
    assert!(!parent_dir.exists());
    assert!(matches!(
        repo.session_read_model(&child_id).await,
        Err(StorageError::NotFound(_))
    ));
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn cold_summary_cache_serves_hits_and_invalidates_after_rewrite_or_eviction() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("cold-cache");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();
    repo.append_events_and_sync(vec![DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::ModelIdChanged {
            model_id: "old-model".into(),
        },
    )])
    .await
    .unwrap();
    let session_dir = repo.find_session_dir(&session_id).await.unwrap();
    let log_path = FileSystemSessionRepository::event_log_path(&session_dir, &session_id);
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let first = reopened.list_session_summaries().await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].model_id, "old-model");

    // Remove the on-disk SQLite index and fail raw log opens: the summary list must still hit the
    // in-memory stamp cache without touching SQLite or the JSONL log.
    let index_path = reopened.index.db_path().to_path_buf();
    reopened.index.close_connection();
    std::fs::remove_file(&index_path).unwrap();
    EventLog::fail_next_open_sync_for_testing(log_path.clone());
    assert_eq!(reopened.list_session_summaries().await.unwrap(), first);
    assert!(matches!(
        reopened.session_read_model(&session_id).await,
        Err(StorageError::Io(_))
    ));

    // Rewriting the log with identical length and mtime must still invalidate cold_summaries via
    // ChangeTime/ctime.
    rewrite_preserving_len_and_mtime(&log_path, "old-model", "new-model");

    let updated = reopened.list_session_summaries().await.unwrap();
    assert_eq!(updated[0].model_id, "new-model");

    let model = reopened.session_read_model(&session_id).await.unwrap();
    assert_eq!(model.identity.model_id, "new-model");
    assert!(reopened.cold_summaries.read().is_empty());

    reopened.delete_session(&session_id).await.unwrap();
    assert!(reopened.list_session_summaries().await.unwrap().is_empty());
}

#[tokio::test]
async fn write_compact_snapshot_streams_valid_metadata_and_message_jsonl() {
    let dir = tempdir().unwrap();
    let session_id = SessionId::new("compact-stream");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();

    let snapshot_path = repo
        .write_compact_snapshot(
            &session_id,
            CompactSnapshotInput {
                trigger: "manual".into(),
                model_id: "model-x".into(),
                working_dir: "/workspace".into(),
                system_prompt: Some("sys-prompt".into()),
                provider_messages: vec![LlmMessage::user("first"), LlmMessage::assistant("second")],
            },
        )
        .await
        .unwrap()
        .unwrap();

    assert!(
        snapshot_path.ends_with(".jsonl.zst"),
        "compact snapshots must be stored zstd-compressed: {snapshot_path}"
    );
    let compressed = std::fs::File::open(&snapshot_path).unwrap();
    let content = String::from_utf8(zstd::stream::decode_all(compressed).unwrap()).unwrap();
    assert!(content.ends_with('\n'));
    let lines: Vec<serde_json::Value> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["type"], "metadata");
    assert_eq!(lines[0]["session_id"], session_id.as_str());
    assert_eq!(lines[0]["trigger"], "manual");
    assert_eq!(lines[0]["model_id"], "model-x");
    assert_eq!(lines[0]["working_dir"], "/workspace");
    assert_eq!(lines[0]["system_prompt"], "sys-prompt");
    assert_eq!(lines[0]["message_count"], 2);
    assert!(lines[0]["created_at"].is_string());

    assert_eq!(lines[1]["type"], "message");
    assert_eq!(lines[1]["index"], 0);
    assert_eq!(
        lines[1]["message"],
        serde_json::json!(LlmMessage::user("first"))
    );
    assert_eq!(lines[2]["type"], "message");
    assert_eq!(lines[2]["index"], 1);
    assert_eq!(
        lines[2]["message"],
        serde_json::json!(LlmMessage::assistant("second"))
    );
}

#[tokio::test]
async fn concurrent_swmr_reads_writes_and_delete_stay_consistent() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempdir().unwrap();
    let session_id = SessionId::new("swmr-concurrent");
    let repo = Arc::new(FileSystemSessionRepository::with_projects_base(
        dir.path().into(),
    ));
    repo.create_session(started_event(&session_id))
        .await
        .unwrap();

    // 验证 fsync 失败期间保留 OS 写句柄供 retry_uncertain_sync 复用，确认后立刻回收。
    let meta = repo.get_or_open_meta(&session_id).await.unwrap();
    repo.sync_durable_events(&session_id).await.unwrap();
    assert!(
        !meta
            .log
            .acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );
    meta.log.fail_next_sync().await.unwrap();
    let err = repo
        .append_events_and_sync(vec![user_event(&session_id, "uncertain")])
        .await
        .unwrap_err();
    let pending_seq = err.uncertain_through_seq().unwrap();
    assert!(
        meta.log
            .acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );
    repo.retry_uncertain_sync(&session_id, pending_seq)
        .await
        .unwrap();
    assert!(
        !meta
            .log
            .acquire_write_handle()
            .await
            .unwrap()
            .has_open_writer_file()
    );
    drop(meta);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let repo = Arc::clone(&repo);
        let session_id = session_id.clone();
        let stop = Arc::clone(&stop);
        readers.push(tokio::spawn(async move {
            let mut last_seen = 0usize;
            while !stop.load(Ordering::Acquire) {
                match repo.replay_events(&session_id).await {
                    Ok(events) => {
                        assert!(events.len() >= last_seen);
                        for (index, event) in events.iter().enumerate() {
                            assert_eq!(event.seq, index as u64);
                        }
                        last_seen = events.len();
                    },
                    Err(StorageError::NotFound(_)) => break,
                    Err(error) => panic!("unexpected concurrent replay error: {error}"),
                }
                match repo.replay_before_limited(&session_id, None, 8).await {
                    Ok(page) => {
                        for pair in page.windows(2) {
                            assert_eq!(pair[0].seq + 1, pair[1].seq);
                        }
                    },
                    Err(StorageError::NotFound(_)) => break,
                    Err(error) => panic!("unexpected concurrent reverse replay error: {error}"),
                }
            }
        }));
    }

    for index in 0..32 {
        let event = user_event(&session_id, &format!("msg-{index}"));
        if index % 8 == 7 {
            repo.append_events_and_sync(vec![event]).await.unwrap();
        } else {
            repo.append_event(event).await.unwrap();
        }
    }
    repo.sync_durable_events(&session_id).await.unwrap();

    // 在读者仍在并发扫盘时删除会话：close_for_removal 必须安全排空活跃读句柄与 lease。
    let session_dir = repo.find_session_dir(&session_id).await.unwrap();
    repo.delete_session(&session_id).await.unwrap();
    assert!(!session_dir.exists());

    stop.store(true, Ordering::Release);
    for reader in readers {
        reader.await.unwrap();
    }
}

fn started_event_with(
    session_id: &SessionId,
    working_dir: &str,
    model_id: &str,
    parent: Option<&SessionId>,
    source_extension: Option<&str>,
) -> DurableEvent {
    let mut event = started_event(session_id);
    let DurableEventPayload::SessionStarted(started) = &mut event.payload else {
        unreachable!("fixture must be SessionStarted");
    };
    started.working_dir = working_dir.into();
    started.model_id = model_id.into();
    started.parent = parent.map(|parent_id| ParentSessionRef {
        session_id: parent_id.clone(),
    });
    started.source_extension = source_extension.map(str::to_owned);
    event
}

#[tokio::test]
async fn sqlite_index_queries_by_fts_chinese_english_filters_and_pagination() {
    let dir = tempdir().unwrap();
    let root_a = SessionId::new("query-root-a");
    let root_b = SessionId::new("query-root-b");
    let child_a = SessionId::new("query-child-a");
    let hot_live = SessionId::new("query-hot-live");

    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event_with(
        &root_a,
        "/repo-alpha",
        "claude-opus",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.append_events_and_sync(vec![
        user_event(&root_a, "设计 SQLite 索引方案"),
        user_event(
            &root_a,
            "后续补充：支持 FTS5 trigram 中文检索与 foo:bar (baz) 语法安全",
        ),
    ])
    .await
    .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    repo.create_session(started_event_with(
        &root_b,
        "/repo-beta",
        "gpt-5",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.append_events_and_sync(vec![
        user_event(&root_b, "修复 windows 句柄释放问题"),
        DurableEvent::turn(
            root_b.clone(),
            TurnId::new("turn-b"),
            DurableEventPayload::TurnStarted,
        ),
    ])
    .await
    .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    repo.create_session(started_event_with(
        &child_a,
        "/repo-alpha",
        "claude-opus",
        Some(&root_a),
        Some("subagent"),
    ))
    .await
    .unwrap();
    repo.append_events_and_sync(vec![user_event(&child_a, "子任务验证 SQLite 全文检索")])
        .await
        .unwrap();
    drop(repo);

    // 重开后 root_a / root_b / child_a 处于冷状态（由 SQLite 提供索引查询），
    // 再新建 hot_live 并只做未刷盘缓冲追加，验证热会话内存叠加。
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    reopened
        .create_session(started_event_with(
            &hot_live,
            "/repo-alpha",
            "claude-opus",
            None,
            None,
        ))
        .await
        .unwrap();
    reopened
        .append_event(user_event(
            &hot_live,
            "尚未刷盘的热会话关键字 hotkeyword 索引",
        ))
        .await
        .unwrap();
    // 超过 8 KiB 冷索引上限的尾部热消息，验证热会话直接匹配完整内存读模型。
    reopened
        .append_event(user_event(&hot_live, &"padding ".repeat(1_200)))
        .await
        .unwrap();
    reopened
        .append_event(user_event(
            &hot_live,
            "尾部深处关键词 deep_tail_live_marker",
        ))
        .await
        .unwrap();

    let ids = |catalog: crate::SessionCatalog| -> Vec<SessionId> {
        catalog
            .summaries
            .into_iter()
            .map(|summary| summary.session_id)
            .collect()
    };

    // 1. 中文 >=3 字符 trigram FTS5 命中非首条消息正文（search_text）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("中文检索".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![root_a.clone()]
    );

    // 2. 2 字符中文短词回退（<3 字符不走 trigram，仍准确匹配）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("句柄".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![root_b.clone()]
    );

    // 3. 中英文大小写不敏感 + 多词 AND + 默认排除子会话
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("SQLITE 索引".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![root_a.clone()]
    );

    // 4. include_subagents = true 包含子会话
    let with_subagents = ids(reopened
        .query_session_catalog(&SessionQuery {
            text: Some("sqlite".into()),
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap());
    assert_eq!(with_subagents, vec![child_a.clone(), root_a.clone()]);

    // 5. 按 parent_session_id 筛选子会话（即使未显式置 include_subagents）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                parent_session_id: Some(Some(root_a.clone())),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![child_a.clone()]
    );

    // 6. 结构化过滤（working_dir / model_id / phase / root-only）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                working_dir: Some("/repo-alpha".into()),
                parent_session_id: Some(None),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![hot_live.clone(), root_a.clone()]
    );
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                model_id: Some("gpt-5".into()),
                phase: Some(Phase::Thinking),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![root_b.clone()]
    );

    // 7. FTS5 特殊符号输入安全（不触发 syntax error）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("foo:bar (baz)".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![root_a.clone()]
    );
    assert!(
        reopened
            .query_session_catalog(&SessionQuery {
                text: Some("OR * NOT \"unclosed".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()
            .summaries
            .is_empty()
    );

    // 8. 未刷盘热会话内存叠加命中（含超过 8 KiB 的尾部深处关键词）
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("hotkeyword 索引".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![hot_live.clone()]
    );
    assert_eq!(
        ids(reopened
            .query_session_catalog(&SessionQuery {
                text: Some("deep_tail_live_marker".into()),
                ..SessionQuery::default()
            })
            .await
            .unwrap()),
        vec![hot_live.clone()]
    );

    // 9. updated_at DESC, session_id ASC 排序、total_count、has_more 与 offset/limit 分页
    let all_catalog = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(all_catalog.total_count, 3);
    assert!(!all_catalog.has_more);
    let all_roots = ids(all_catalog);
    assert_eq!(
        all_roots,
        vec![hot_live.clone(), root_b.clone(), root_a.clone()]
    );
    for (offset, expected_id) in all_roots.iter().enumerate() {
        let page = reopened
            .query_session_catalog(&SessionQuery {
                offset,
                limit: Some(1),
                ..SessionQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(page.total_count, 3);
        assert_eq!(page.has_more, offset + 1 < 3);
        assert_eq!(ids(page), vec![expected_id.clone()]);
    }
    let count_only = reopened
        .query_session_catalog(&SessionQuery {
            limit: Some(0),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert!(count_only.summaries.is_empty());
    assert_eq!(count_only.total_count, 3);
    assert!(count_only.has_more);
}

#[tokio::test]
async fn sqlite_index_rebuilds_from_jsonl_after_corruption_or_schema_bump() {
    let dir = tempdir().unwrap();
    let root_id = SessionId::new("rebuild-root");
    let child_id = SessionId::new("rebuild-child");
    let corrupt_id = SessionId::new("rebuild-corrupt");

    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event_with(
        &root_id,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.append_events_and_sync(vec![
        user_event(&root_id, "根会话索引重建测试"),
        user_event(&root_id, &"压缩前填充文本 ".repeat(800)),
    ])
    .await
    .unwrap();
    // 压缩重写后验证冷扫描重建也能收录新的压缩摘要，与热读模型一致。
    let before_compact = repo.session_read_model(&root_id).await.unwrap();
    let rewrite = DurableEvent::session(
        root_id.clone(),
        DurableEventPayload::TranscriptRewritten {
            source_seq: before_compact.stats.last_seq,
            source_fingerprint: transcript_prefix_fingerprint(
                &before_compact.system_prompt.text,
                &before_compact
                    .model_context
                    .messages
                    .iter()
                    .map(|message| message.message.clone())
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
            messages: vec![TranscriptMessage::plain(LlmMessage::user(
                "压缩后的新摘要关键词 重建测试",
            ))],
            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                trigger: "manual".into(),
                pre_tokens: 100,
                post_tokens: 10,
                summary: "压缩后的新摘要关键词".into(),
                transcript_path: None,
                strategy: CompactStrategy::Manual {
                    keep_recent_turns: None,
                },
            }),
        },
    );
    repo.append_events_and_sync(vec![rewrite]).await.unwrap();

    repo.create_session(started_event_with(
        &child_id,
        "/workspace",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();
    repo.append_events_and_sync(vec![user_event(&child_id, "子会话索引重建测试")])
        .await
        .unwrap();
    repo.create_session(started_event_with(
        &corrupt_id,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    let corrupt_dir = repo.find_session_dir(&corrupt_id).await.unwrap();
    let index_path = repo.index.db_path().to_path_buf();
    drop(repo);

    std::fs::write(
        FileSystemSessionRepository::event_log_path(&corrupt_dir, &corrupt_id),
        "not json\n",
    )
    .unwrap();

    // 场景 A：schema user_version 不匹配时自动重建，从 JSONL 补齐压缩摘要并保留坏日志诊断计数。
    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 999;").unwrap();
    }
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let hits = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("重建测试".into()),
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.summaries.len(), 2);
    assert_eq!(hits.total_count, 2);
    assert_eq!(hits.corrupt_log_count, 1);

    let compacted_hit = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("压缩后的新摘要关键词".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(compacted_hit.summaries.len(), 1);
    assert_eq!(compacted_hit.summaries[0].session_id, root_id);
    assert_eq!(compacted_hit.corrupt_log_count, 1);

    // 场景 B：cold_summaries 已预热时外部删除 SQLite 文件，查询仍应检测缺失并从 JSONL 自愈。
    let _ = reopened.list_all_session_summaries().await.unwrap();
    reopened.index.close_connection();
    std::fs::remove_file(&index_path).unwrap();
    let healed = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("压缩后的新摘要关键词".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(healed.summaries.len(), 1);
    assert_eq!(healed.summaries[0].session_id, root_id);

    // 场景 C：recycle / restore / delete 同步维护索引状态。
    reopened.recycle_session(&child_id).await.unwrap();
    let after_recycle = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("重建测试".into()),
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(
        after_recycle
            .summaries
            .iter()
            .map(|summary| &summary.session_id)
            .collect::<Vec<_>>(),
        vec![&root_id]
    );
    assert_eq!(
        reopened
            .recycled_session_read_model(&child_id)
            .await
            .unwrap()
            .identity
            .session_id,
        child_id
    );

    reopened.restore_session(&child_id).await.unwrap();
    let after_restore = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("重建测试".into()),
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(after_restore.summaries.len(), 2);

    reopened.delete_session(&root_id).await.unwrap();
    assert!(
        reopened
            .query_session_catalog(&SessionQuery {
                include_subagents: true,
                ..SessionQuery::default()
            })
            .await
            .unwrap()
            .summaries
            .is_empty()
    );
}

#[tokio::test]
async fn session_blobs_round_trip_survive_recycle_and_are_ignored_by_dir_scan() {
    use crate::SessionBlobStore;

    let dir = tempdir().unwrap();
    let root_id = SessionId::new("blob-root");
    let child_id = SessionId::new("blob-child");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&root_id)).await.unwrap();
    repo.create_session(started_event_with(
        &child_id,
        "/workspace",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();

    let root_payload = b"\x89PNG\r\n\x1a\nfake-root-png-payload".to_vec();
    let child_payload = b"\x89PNG\r\n\x1a\nfake-child-png-payload".to_vec();
    let first_ref = repo
        .write_session_blob(&root_id, root_payload.clone())
        .await
        .unwrap();
    let second_ref = repo
        .write_session_blob(&root_id, root_payload.clone())
        .await
        .unwrap();
    assert_eq!(first_ref, second_ref);
    assert_eq!(first_ref.byte_len, root_payload.len() as u64);

    let child_ref = repo
        .write_session_blob(&child_id, child_payload.clone())
        .await
        .unwrap();

    assert_eq!(
        repo.read_session_blob(&root_id, &first_ref.blob_id)
            .await
            .unwrap(),
        root_payload
    );
    assert!(matches!(
        repo.read_session_blob(&root_id, "../session-blob-root.jsonl")
            .await,
        Err(StorageError::InvalidId(_))
    ));
    drop(repo);

    // Reopen and verify dir_scan skips `<session>/blobs/` without flagging corruption.
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let listing = reopened
        .query_session_catalog(&SessionQuery {
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(listing.summaries.len(), 2);
    assert_eq!(listing.corrupt_log_count, 0);
    assert_eq!(listing.unsupported_log_count, 0);

    // Recycled child sessions still serve their content-addressed blobs for inspection.
    reopened.recycle_session(&child_id).await.unwrap();
    assert_eq!(
        reopened
            .read_session_blob(&child_id, &child_ref.blob_id)
            .await
            .unwrap(),
        child_payload
    );

    // Hard delete removes the root session directory and its blobs together.
    reopened.restore_session(&child_id).await.unwrap();
    reopened.delete_session(&root_id).await.unwrap();
    assert!(matches!(
        reopened
            .read_session_blob(&root_id, &first_ref.blob_id)
            .await,
        Err(StorageError::NotFound(_))
    ));
}

#[tokio::test]
async fn session_meta_evicts_idle_lru_sessions_and_protects_dirty_active_and_uncertain_sessions() {
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let s1 = SessionId::new("evict-s1");
    let s2 = SessionId::new("evict-s2");
    let s3 = SessionId::new("evict-s3");
    let s_dirty = SessionId::new("evict-dirty");
    let s_running = SessionId::new("evict-running");
    let s_uncertain = SessionId::new("evict-uncertain");

    let repo = FileSystemSessionRepository::with_projects_base_and_eviction(
        dir.path().into(),
        2,
        Duration::from_secs(300),
    );
    repo.create_session(started_event(&s1)).await.unwrap();
    repo.create_session(started_event(&s2)).await.unwrap();
    assert_eq!(repo.sessions.read().len(), 2);

    // Touch s1 so s2 becomes the LRU victim when s3 opens.
    let _ = repo.session_read_model(&s1).await.unwrap();
    repo.create_session(started_event(&s3)).await.unwrap();
    assert_eq!(repo.diagnostics().hot_sessions, 2);
    assert_eq!(repo.diagnostics().hot_session_evictions, 1);
    assert!(repo.sessions.read().contains_key(&s1));
    assert!(!repo.sessions.read().contains_key(&s2));
    assert!(repo.sessions.read().contains_key(&s3));

    // Evicted s2 reopens seamlessly from disk and evicts s1.
    assert_eq!(
        repo.session_read_model(&s2)
            .await
            .unwrap()
            .identity
            .session_id,
        s2
    );
    assert_eq!(repo.sessions.read().len(), 2);
    assert!(!repo.sessions.read().contains_key(&s1));

    // Dirty (unsynced), Running, and UncertainDurability sessions must NEVER be evicted.
    repo.create_session(started_event(&s_dirty)).await.unwrap();
    repo.append_event(DurableEvent::session(
        s_dirty.clone(),
        DurableEventPayload::ModelIdChanged {
            model_id: "unsynced-model".into(),
        },
    ))
    .await
    .unwrap();

    repo.create_session(started_event(&s_running))
        .await
        .unwrap();
    repo.append_events_and_sync(vec![DurableEvent::turn(
        s_running.clone(),
        TurnId::from("turn-active"),
        DurableEventPayload::TurnStarted,
    )])
    .await
    .unwrap();

    repo.create_session(started_event(&s_uncertain))
        .await
        .unwrap();
    {
        let meta = repo.get_or_open_meta(&s_uncertain).await.unwrap();
        meta.log.fail_next_sync().await.unwrap();
    }
    assert!(
        repo.append_events_and_sync(vec![user_event(&s_uncertain, "uncertain")])
            .await
            .is_err()
    );

    repo.evict_cold_sessions(None).await;
    assert!(repo.sessions.read().contains_key(&s_dirty));
    assert!(repo.sessions.read().contains_key(&s_running));
    assert!(repo.sessions.read().contains_key(&s_uncertain));

    // Syncing s_dirty makes it evictable again.
    repo.sync_durable_events(&s_dirty).await.unwrap();
    repo.evict_cold_sessions(None).await;
    assert!(!repo.sessions.read().contains_key(&s_dirty));
    assert!(repo.sessions.read().contains_key(&s_running));
    assert!(repo.sessions.read().contains_key(&s_uncertain));
    drop(repo);

    // Idle TTL eviction releases `.astrcode-session-owner.lock` so another repository can open it.
    let ttl_repo = FileSystemSessionRepository::with_projects_base_and_eviction(
        dir.path().into(),
        64,
        Duration::ZERO,
    );
    let _ = ttl_repo.session_read_model(&s1).await.unwrap();
    assert_eq!(ttl_repo.diagnostics().hot_sessions, 1);
    ttl_repo.evict_cold_sessions(None).await;
    let ttl_diag = ttl_repo.diagnostics();
    assert_eq!(ttl_diag.hot_sessions, 0);
    assert_eq!(ttl_diag.hot_session_evictions, 1);
    assert_eq!(ttl_diag.active_lifecycle_lanes, 0);

    let second_repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    assert_eq!(
        second_repo
            .session_read_model(&s1)
            .await
            .unwrap()
            .identity
            .session_id,
        s1
    );
}

#[tokio::test]
async fn query_session_catalog_steady_state_skips_disk_scans_and_heals_after_index_removal() {
    let dir = tempdir().unwrap();
    let s1 = SessionId::new("fast-cat-1");
    let s2 = SessionId::new("fast-cat-2");
    let s3 = SessionId::new("fast-cat-3");
    let child = SessionId::new("fast-cat-child");

    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    for (id, keyword) in [
        (&s1, "alpha-needle"),
        (&s2, "beta-needle"),
        (&s3, "gamma-needle"),
    ] {
        repo.create_session(started_event_with(id, "/workspace", "model-a", None, None))
            .await
            .unwrap();
        repo.append_events_and_sync(vec![user_event(id, keyword)])
            .await
            .unwrap();
    }
    repo.create_session(started_event_with(
        &child,
        "/workspace",
        "model-a",
        Some(&s1),
        Some("subagent"),
    ))
    .await
    .unwrap();
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    assert_eq!(reopened.diagnostics().catalog_reconcile_runs, 0);
    assert_eq!(reopened.diagnostics().catalog_fast_path_hits, 0);

    // First query reconciles disk -> SQLite once.
    let initial = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(initial.total_count, 3);
    assert_eq!(reopened.diagnostics().catalog_reconcile_runs, 1);
    assert_eq!(reopened.diagnostics().catalog_fast_path_hits, 0);

    // Subsequent filtered, searched, and paginated queries stay on the SQLite fast path
    // with zero extra directory scans or cold `.jsonl` LogStamp opens.
    let search = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("beta-needle".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(search.summaries.len(), 1);
    assert_eq!(search.summaries[0].session_id, s2);

    let page = reopened
        .query_session_catalog(&SessionQuery {
            limit: Some(2),
            offset: 0,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(page.summaries.len(), 2);
    assert_eq!(page.total_count, 3);
    assert!(page.has_more);

    // In-process create + delete stay consistent on the fast path without full rescan.
    let s4 = SessionId::new("fast-cat-4");
    reopened
        .create_session(started_event_with(&s4, "/workspace", "model-b", None, None))
        .await
        .unwrap();
    reopened
        .append_events_and_sync(vec![user_event(&s4, "delta-needle")])
        .await
        .unwrap();
    let delta = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("delta-needle".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(delta.summaries.len(), 1);
    assert_eq!(delta.summaries[0].session_id, s4);

    reopened.delete_session(&s3).await.unwrap();
    let after_delete = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(after_delete.total_count, 3);
    let steady_diag = reopened.diagnostics();
    assert_eq!(
        steady_diag.catalog_reconcile_runs, 1,
        "steady-state queries must not re-run full disk scans"
    );
    assert_eq!(
        steady_diag.catalog_fast_path_hits, 4,
        "steady-state queries must hit the SQLite fast path"
    );

    // External deletion of the SQLite index triggers automatic self-healing rebuild.
    let index_path = reopened.index.db_path().to_path_buf();
    reopened.index.close_connection();
    std::fs::remove_file(&index_path).unwrap();
    let healed = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("alpha-needle".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(healed.summaries.len(), 1);
    assert_eq!(healed.summaries[0].session_id, s1);
    assert_eq!(reopened.diagnostics().catalog_reconcile_runs, 2);
    assert_eq!(reopened.diagnostics().catalog_fast_path_hits, 4);
}

#[tokio::test]
async fn open_lanes_self_prune_and_duplicate_create_preserves_existing_session() {
    let dir = tempfile::tempdir().unwrap();
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let sid = SessionId::new("dup-session");

    repo.create_session(started_event_with(
        &sid,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    assert!(repo.open_lanes.lock().is_empty());

    let err = repo
        .create_session(started_event_with(
            &sid,
            "/workspace",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::AlreadyExists(ref id) if id == &sid));
    assert!(repo.open_lanes.lock().is_empty());

    let replayed = repo.replay_events(&sid).await.unwrap();
    assert_eq!(replayed.len(), 1);
}

#[test]
fn session_index_rejects_invalid_latest_cursor_instead_of_coercing_to_zero() {
    let dir = tempfile::tempdir().unwrap();
    let index = super::session_index::SessionIndex::new(dir.path());
    let mut summary = astrcode_session_projection::SessionSummary {
        session_id: SessionId::new("bad-cursor"),
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        working_dir: "/workspace".into(),
        model_id: "model-a".into(),
        model_override: None,
        parent_session_id: None,
        phase: Phase::Idle,
        latest_cursor: "not-a-number".into(),
        first_user_message: None,
        source_extension: None,
    };
    let stamp_file = dir.path().join("stamp.jsonl");
    std::fs::write(&stamp_file, b"{}\n").unwrap();
    let stamp = super::log_stamp::LogStamp::read(&stamp_file).unwrap();
    let bad_entry = super::session_index::IndexedSessionUpsert {
        summary: summary.clone(),
        session_dir: dir.path().join("bad-cursor"),
        settled: true,
        stamp: stamp.clone(),
        search_text: String::new(),
    };
    assert!(!index.upsert_session(&bad_entry));

    summary.latest_cursor = "42".into();
    let good_entry = super::session_index::IndexedSessionUpsert {
        summary,
        session_dir: dir.path().join("good-cursor"),
        settled: true,
        stamp,
        search_text: String::new(),
    };
    index.upsert_batch(&[bad_entry, good_entry]);
    let loaded = index.load_active_entries(false);
    assert_eq!(loaded.len(), 1);
    assert_eq!(
        loaded[&SessionId::new("bad-cursor")].summary.latest_cursor,
        "42"
    );
}

#[tokio::test]
async fn malicious_sqlite_path_hints_are_rejected_and_fall_back_to_disk_scan() {
    let outer = tempdir().unwrap();
    let projects_base = outer.path().join("projects");
    let root_id = SessionId::new("hint-root");
    let child_id = SessionId::new("hint-child");
    let outside_dir = outer.path().join("outside-sibling").join(root_id.as_str());
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_sentinel = outside_dir.join("keep.txt");
    std::fs::write(&outside_sentinel, b"do not delete").unwrap();
    let invalid_structure_dir = projects_base.join("decoy").join(root_id.as_str());
    std::fs::create_dir_all(&invalid_structure_dir).unwrap();

    let repo = FileSystemSessionRepository::with_projects_base(projects_base.clone());
    repo.create_session(started_event_with(
        &root_id,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.create_session(started_event_with(
        &child_id,
        "/workspace",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();
    let real_root_dir = repo.find_session_dir(&root_id).await.unwrap();
    repo.recycle_session(&child_id).await.unwrap();
    let real_recycled_dir = repo.find_recycled_session_dir(&child_id).await.unwrap();
    let index_path = repo.index.db_path().to_path_buf();
    drop(repo);

    let traversal_hint = real_root_dir
        .parent()
        .unwrap()
        .join("..")
        .join("sessions")
        .join(root_id.as_str());

    let reopened = FileSystemSessionRepository::with_projects_base(projects_base.clone());
    for malicious_hint in [
        projects_base.clone(),
        outside_dir.clone(),
        invalid_structure_dir,
        traversal_hint,
        real_recycled_dir.clone(),
    ] {
        reopened.index.close_connection();
        {
            let conn = rusqlite::Connection::open(&index_path).unwrap();
            conn.execute(
                "UPDATE sessions SET session_dir = ?1 WHERE session_id = ?2",
                rusqlite::params![malicious_hint.to_string_lossy().as_ref(), root_id.as_str()],
            )
            .unwrap();
        }
        assert_eq!(
            reopened.find_session_dir(&root_id).await.as_deref(),
            Some(real_root_dir.as_path()),
            "malicious hint {} must fall back to real session dir",
            malicious_hint.display()
        );
    }

    // Tamper recycled child hint to point at projects_base; lookup and restore must ignore it.
    reopened.index.close_connection();
    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute(
            "UPDATE sessions SET session_dir = ?1 WHERE session_id = ?2",
            rusqlite::params![projects_base.to_string_lossy().as_ref(), child_id.as_str()],
        )
        .unwrap();
    }
    assert_eq!(
        reopened
            .find_recycled_session_dir(&child_id)
            .await
            .as_deref(),
        Some(real_recycled_dir.as_path())
    );
    reopened.restore_session(&child_id).await.unwrap();
    assert!(reopened.find_session_dir(&child_id).await.is_some());

    // Tamper root hint to outside_dir before delete_session; delete must NEVER touch outside_dir.
    reopened.index.close_connection();
    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute(
            "UPDATE sessions SET session_dir = ?1 WHERE session_id = ?2",
            rusqlite::params![outside_dir.to_string_lossy().as_ref(), root_id.as_str()],
        )
        .unwrap();
    }
    reopened.delete_session(&root_id).await.unwrap();
    assert!(!real_root_dir.exists());
    assert!(
        outside_sentinel.exists(),
        "sibling directory outside projects_base must never be deleted"
    );
}

#[tokio::test]
async fn projects_base_under_subagents_ancestor_does_not_misclassify_root_sessions() {
    let outer = tempdir().unwrap();
    let projects_base = outer.path().join("subagents").join("projects");
    let repo = FileSystemSessionRepository::with_projects_base(projects_base.clone());
    let root_id = SessionId::new("nested-root");
    let child_id = SessionId::new("nested-child");

    repo.create_session(started_event_with(
        &root_id,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.create_session(started_event_with(
        &child_id,
        "/workspace",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();
    // Create a legacy event-consumers metadata dir to ensure dir_scan still skips it cleanly.
    let root_dir = repo.find_session_dir(&root_id).await.unwrap();
    std::fs::create_dir_all(root_dir.join("event-consumers")).unwrap();

    assert_eq!(repo.list_sessions().await.unwrap(), vec![root_id.clone()]);
    let root_catalog = repo
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(root_catalog.total_count, 1);
    assert_eq!(root_catalog.summaries[0].session_id, root_id);
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(projects_base);
    let cold_root = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(cold_root.total_count, 1);
    assert_eq!(cold_root.summaries[0].session_id, root_id);

    // Repeat on steady-state SQLite fast path.
    let fast_root = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(fast_root.total_count, 1);
    assert_eq!(fast_root.summaries[0].session_id, root_id);

    let all_catalog = reopened
        .query_session_catalog(&SessionQuery {
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(all_catalog.total_count, 2);
}

#[tokio::test]
async fn settled_error_phase_session_is_evictable() {
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let repo = FileSystemSessionRepository::with_projects_base_and_eviction(
        dir.path().into(),
        1,
        Duration::from_secs(300),
    );
    let s_err = SessionId::new("evict-error");
    let s_next = SessionId::new("evict-next");

    repo.create_session(started_event(&s_err)).await.unwrap();
    repo.append_events_and_sync(vec![DurableEvent::session(
        s_err.clone(),
        DurableEventPayload::ErrorOccurred {
            code: 500,
            message: "terminal failure".into(),
            recoverable: false,
        },
    )])
    .await
    .unwrap();
    repo.sync_durable_events(&s_err).await.unwrap();
    let model = repo.session_read_model(&s_err).await.unwrap();
    assert_eq!(model.execution.phase, Phase::Error);
    assert!(!model.needs_startup_repair());

    repo.create_session(started_event(&s_next)).await.unwrap();
    assert!(
        !repo.sessions.read().contains_key(&s_err),
        "settled Phase::Error session should be evicted when over capacity"
    );
    assert!(repo.sessions.read().contains_key(&s_next));
}

#[tokio::test]
async fn corrupt_sqlite_index_row_triggers_self_healing_rebuild() {
    let dir = tempdir().unwrap();
    let s1 = SessionId::new("heal-row-1");
    let s2 = SessionId::new("heal-row-2");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&s1)).await.unwrap();
    repo.create_session(started_event(&s2)).await.unwrap();
    let index_path = repo.index.db_path().to_path_buf();
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let initial = reopened
        .query_session_catalog(&SessionQuery::default())
        .await
        .unwrap();
    assert_eq!(initial.total_count, 2);

    for corrupt_sql in [
        "UPDATE sessions SET phase = 'bogus_phase' WHERE session_id = 'heal-row-1'",
        "UPDATE sessions SET latest_cursor = -7 WHERE session_id = 'heal-row-1'",
        "UPDATE sessions SET model_override_profile = 'p1', model_override_id = NULL WHERE \
         session_id = 'heal-row-1'",
    ] {
        reopened.index.close_connection();
        {
            let conn = rusqlite::Connection::open(&index_path).unwrap();
            conn.execute(corrupt_sql, []).unwrap();
        }
        let healed = reopened
            .query_session_catalog(&SessionQuery::default())
            .await
            .unwrap();
        assert_eq!(
            healed.summaries.len(),
            2,
            "corruption ({corrupt_sql}) must trigger rebuild rather than dropping rows"
        );
        assert_eq!(healed.total_count, 2);
    }
}

#[tokio::test]
async fn recycle_session_invalidates_catalog_sync_when_index_move_affects_zero_rows() {
    let dir = tempdir().unwrap();
    let root_id = SessionId::new("recycle-sync-root");
    let child_id = SessionId::new("recycle-sync-child");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event_with(
        &root_id,
        "/workspace",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.create_session(started_event_with(
        &child_id,
        "/workspace",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();
    let index_path = repo.index.db_path().to_path_buf();
    drop(repo);

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let query = SessionQuery {
        include_subagents: true,
        ..SessionQuery::default()
    };
    let initial = reopened.query_session_catalog(&query).await.unwrap();
    assert_eq!(initial.total_count, 2);
    assert_eq!(reopened.diagnostics().catalog_reconcile_runs, 1);

    // Delete child's row from SQLite so recycle_session's move_subtree returns 0 rows.
    reopened.index.close_connection();
    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute(
            "DELETE FROM sessions WHERE session_id = ?1",
            rusqlite::params![child_id.as_str()],
        )
        .unwrap();
    }

    reopened.recycle_session(&child_id).await.unwrap();
    let after = reopened.query_session_catalog(&query).await.unwrap();
    assert_eq!(after.total_count, 1);
    assert_eq!(after.summaries[0].session_id, root_id);
    assert_eq!(
        reopened.diagnostics().catalog_reconcile_runs,
        2,
        "zero-row recycle must invalidate catalog_sync and trigger reconcile"
    );
}

#[tokio::test]
async fn create_session_rejects_duplicates_across_projects_and_unreconciled_subagents() {
    let dir = tempfile::tempdir().unwrap();
    let root_id = SessionId::new("dup-root");
    let child_id = SessionId::new("dup-child");
    let other_id = SessionId::new("unrelated-session");

    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event_with(
        &root_id,
        "/workspace/project-a",
        "model-a",
        None,
        None,
    ))
    .await
    .unwrap();
    repo.create_session(started_event_with(
        &child_id,
        "/workspace/project-a",
        "model-a",
        Some(&root_id),
        Some("subagent"),
    ))
    .await
    .unwrap();

    // Same session_id in another project must still be rejected.
    let cross_project = repo
        .create_session(started_event_with(
            &root_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(cross_project, StorageError::AlreadyExists(ref id) if id == &root_id));

    // Colliding with an indexed subagent must be rejected.
    let indexed_subagent = repo
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(indexed_subagent, StorageError::AlreadyExists(ref id) if id == &child_id));

    let index_path = repo.index.db_path().to_path_buf();
    drop(repo);

    // Delete SQLite index on a populated disk, then open one repo that creates an unrelated
    // session WITHOUT reconciling, then open a second repo. The unreconciled state must persist
    // across restarts so colliding with the existing unindexed subagent is still rejected.
    crate::sqlite_wal::remove_db_files(&index_path);
    {
        let writer = FileSystemSessionRepository::with_projects_base(dir.path().into());
        writer
            .create_session(started_event_with(
                &other_id,
                "/workspace/project-c",
                "model-a",
                None,
                None,
            ))
            .await
            .unwrap();
    }

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let unindexed_subagent = reopened
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(unindexed_subagent, StorageError::AlreadyExists(ref id) if id == &child_id),
        "reopened repo with unreconciled SQLite index must still detect existing subagent"
    );

    // Full catalog reconcile heals the index and persists disk_reconciled = 1.
    let all = reopened.list_all_session_summaries().await.unwrap();
    assert_eq!(all.len(), 3);
    let after_reconcile = reopened
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(after_reconcile, StorageError::AlreadyExists(ref id) if id == &child_id));
}

#[tokio::test]
async fn reconcile_with_warm_cold_summaries_backfills_rebuilt_index() {
    let dir = tempfile::tempdir().unwrap();
    let root_id = SessionId::new("warm-reconcile-root");
    let child_id = SessionId::new("warm-reconcile-child");

    {
        let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
        repo.create_session(started_event_with(
            &root_id,
            "/workspace/project-a",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap();
        repo.create_session(started_event_with(
            &child_id,
            "/workspace/project-a",
            "model-a",
            Some(&root_id),
            Some("subagent"),
        ))
        .await
        .unwrap();
    }

    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    // Warm `cold_summaries` in memory while keeping sessions closed.
    let initial = reopened.list_all_session_summaries().await.unwrap();
    assert_eq!(initial.len(), 2);

    // Delete SQLite externally while `cold_summaries` stays warm; reopen DB on next lookup.
    let index_path = reopened.index.db_path().to_path_buf();
    reopened.index.close_connection();
    crate::sqlite_wal::remove_db_files(&index_path);
    assert!(reopened.index.lookup_dir(&child_id, false).is_none());
    assert!(reopened.index.needs_disk_reconcile());

    // Reconcile must backfill SQLite despite `cold_summaries` hits before marking reconciled.
    let healed = reopened.list_all_session_summaries().await.unwrap();
    assert_eq!(healed.len(), 2);
    assert!(!reopened.index.needs_disk_reconcile());
    assert!(reopened.index.lookup_dir(&child_id, false).is_some());

    let duplicate = reopened
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(duplicate, StorageError::AlreadyExists(ref id) if id == &child_id));
}

#[tokio::test]
async fn reconcile_with_corrupt_subagent_keeps_disk_unreconciled() {
    let dir = tempfile::tempdir().unwrap();
    let root_id = SessionId::new("corrupt-rec-root");
    let child_id = SessionId::new("corrupt-rec-child");

    let (child_log_path, index_path) = {
        let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
        repo.create_session(started_event_with(
            &root_id,
            "/workspace/project-a",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap();
        repo.create_session(started_event_with(
            &child_id,
            "/workspace/project-a",
            "model-a",
            Some(&root_id),
            Some("subagent"),
        ))
        .await
        .unwrap();
        let child_dir = repo.index.lookup_dir(&child_id, false).unwrap();
        (
            FileSystemSessionRepository::event_log_path(&child_dir, &child_id),
            repo.index.db_path().to_path_buf(),
        )
    };

    // Corrupt subagent log while SQLite already had `disk_reconciled = 1`: pruning the
    // corrupt row must invalidate `disk_reconciled` so duplicate create still sees the dir.
    std::fs::write(&child_log_path, "{corrupt json\n").unwrap();
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let listed = reopened.list_all_session_summaries().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(reopened.index.needs_disk_reconcile());
    let duplicate = reopened
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(duplicate, StorageError::AlreadyExists(ref id) if id == &child_id));
    drop(reopened);

    // Deleting SQLite and running full reconcile must likewise keep `disk_reconciled = 0`.
    crate::sqlite_wal::remove_db_files(&index_path);
    let rebuilt = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let listed = rebuilt.list_all_session_summaries().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(rebuilt.index.needs_disk_reconcile());

    let duplicate = rebuilt
        .create_session(started_event_with(
            &child_id,
            "/workspace/project-b",
            "model-a",
            None,
            None,
        ))
        .await
        .unwrap_err();
    assert!(matches!(duplicate, StorageError::AlreadyExists(ref id) if id == &child_id));
}

#[tokio::test]
async fn narrow_progress_update_preserves_index_accuracy_and_heals_missing_row() {
    use astrcode_core::{
        event::{TurnCompletionReason, TurnEndReason},
        types::new_turn_id,
    };

    let dir = tempdir().unwrap();
    let sid = SessionId::new("narrow-update");
    let repo = FileSystemSessionRepository::with_projects_base(dir.path().into());
    repo.create_session(started_event(&sid)).await.unwrap();

    // Saturate search_text beyond 8 KiB with a unique needle at the start.
    let big_user = format!("needle-alpha {}", "z".repeat(9 * 1024));
    let turn_id = new_turn_id();
    repo.append_events_and_sync(vec![
        DurableEvent::turn(
            sid.clone(),
            turn_id.clone(),
            DurableEventPayload::TurnStarted,
        ),
        user_event(&sid, &big_user),
    ])
    .await
    .unwrap();

    // Follow-up events after saturation take the narrow UPDATE path (no FTS trigger rebuild).
    repo.append_events_and_sync(vec![user_event(&sid, "after-saturation")])
        .await
        .unwrap();
    repo.append_events_and_sync(vec![DurableEvent::turn(
        sid.clone(),
        turn_id,
        DurableEventPayload::TurnEnded {
            reason: TurnEndReason::Completed {
                finish_reason: TurnCompletionReason::Stop,
            },
        },
    )])
    .await
    .unwrap();

    let entries = repo.index.load_active_entries(true);
    let indexed = entries.get(&sid).expect("session must be indexed");
    assert_eq!(indexed.summary.phase, Phase::Idle);
    assert_eq!(indexed.summary.latest_cursor, "4");
    assert!(indexed.settled);

    // Externally delete the row, then run another narrow-eligible append: it must heal via
    // fallback.
    let index_path = repo.index.db_path().to_path_buf();
    repo.index.close_connection();
    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute(
            "DELETE FROM sessions WHERE session_id = ?1",
            rusqlite::params![sid.as_str()],
        )
        .unwrap();
    }
    let turn_id_2 = new_turn_id();
    repo.append_events_and_sync(vec![
        DurableEvent::turn(
            sid.clone(),
            turn_id_2.clone(),
            DurableEventPayload::TurnStarted,
        ),
        DurableEvent::turn(
            sid.clone(),
            turn_id_2,
            DurableEventPayload::TurnEnded {
                reason: TurnEndReason::Completed {
                    finish_reason: TurnCompletionReason::Stop,
                },
            },
        ),
    ])
    .await
    .unwrap();
    drop(repo);

    // Reopen and verify FTS5 search finds the healed row, and offset past end still reports exact
    // total_count.
    let reopened = FileSystemSessionRepository::with_projects_base(dir.path().into());
    let hit = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("needle-alpha".into()),
            limit: Some(10),
            offset: 0,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(hit.total_count, 1);
    assert_eq!(hit.summaries.len(), 1);
    assert_eq!(hit.summaries[0].latest_cursor, "6");

    let past_end = reopened
        .query_session_catalog(&SessionQuery {
            text: Some("needle-alpha".into()),
            limit: Some(10),
            offset: 5,
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(past_end.total_count, 1);
    assert!(past_end.summaries.is_empty());
    assert!(!past_end.has_more);
}
