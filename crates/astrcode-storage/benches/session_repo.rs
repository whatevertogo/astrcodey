//! astrcode-storage 热路径基准:append、durable sync、冷打开、摘要列表。
//!
//! 运行:`cargo bench -p astrcode-storage --features testing`
//! 基线存档:`cargo bench ... -- --save-baseline <name>`,对比:`-- --baseline <name>`。

use std::time::Duration;

use astrcode_core::{
    event::{
        AssistantAttemptOutcome, DurableEvent, DurableEventPayload, PersistedSystemPrompt,
        RenderedSystemPrompt, SessionStarted, SystemPromptSource, ToolCallOutcome,
        TurnCompletionReason, TurnEndReason,
    },
    tool::{SessionToolSelection, ToolResult},
    types::{SessionId, ToolCallId, new_message_id, new_turn_id},
};
use astrcode_storage::{
    SessionEventJournal, SessionQuery, SessionReader, SessionStore,
    session_repo::replay_session_events_read_only, sqlite_wal::remove_db_files,
    testing::filesystem_session_repository,
};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};

fn started_event_in(session_id: &SessionId, working_dir: &str) -> DurableEvent {
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: working_dir.into(),
            model_id: "model-a".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::default(),
            source_extension: None,
            initial_system_prompt: PersistedSystemPrompt {
                prompt: RenderedSystemPrompt::dynamic_only("system"),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    )
}

fn started_event(session_id: &SessionId) -> DurableEvent {
    started_event_in(session_id, "/workspace")
}

fn user_event(session_id: &SessionId, text: &str) -> DurableEvent {
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: text.into(),
            attachments: vec![],
            accepted_seq: None,
        },
    )
}

fn user_batch(session_id: &SessionId, batch: usize, base: u64) -> Vec<DurableEvent> {
    (0..batch)
        .map(|index| user_event(session_id, &format!("message-{}", base + index as u64)))
        .collect()
}

fn bench_append(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("append_events");
    for batch in [1usize, 32, 128] {
        group.bench_with_input(BenchmarkId::from_parameter(batch), &batch, |b, &batch| {
            let dir = tempfile::tempdir().unwrap();
            let repo = filesystem_session_repository(dir.path().into());
            let session_id = SessionId::new("bench-append");
            runtime
                .block_on(repo.create_session(started_event(&session_id)))
                .unwrap();
            let mut appended = 0u64;
            b.to_async(&runtime).iter(|| {
                let events = user_batch(&session_id, batch, appended);
                appended += batch as u64;
                let repo = &repo;
                async move { repo.append_events(events).await.unwrap() }
            });
        });
    }
    group.finish();
}

fn bench_append_and_sync(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("append_events_and_sync");
    for batch in [1usize, 32] {
        group.bench_with_input(BenchmarkId::from_parameter(batch), &batch, |b, &batch| {
            let dir = tempfile::tempdir().unwrap();
            let repo = filesystem_session_repository(dir.path().into());
            let session_id = SessionId::new("bench-sync");
            runtime
                .block_on(repo.create_session(started_event(&session_id)))
                .unwrap();
            let mut appended = 0u64;
            b.to_async(&runtime).iter(|| {
                let events = user_batch(&session_id, batch, appended);
                appended += batch as u64;
                let repo = &repo;
                async move { repo.append_events_and_sync(events).await.unwrap() }
            });
        });
    }
    group.finish();
}

/// 预建一个含 `event_count` 条用户消息的 session,返回 (tempdir, session_id, last_seq)。
fn prepare_session(event_count: u64) -> (tempfile::TempDir, SessionId, u64) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = filesystem_session_repository(dir.path().into());
    let session_id = SessionId::new("bench-open");
    runtime
        .block_on(repo.create_session(started_event(&session_id)))
        .unwrap();
    runtime
        .block_on(repo.append_events(user_batch(&session_id, event_count as usize, 0)))
        .unwrap();
    runtime
        .block_on(repo.sync_durable_events(&session_id))
        .unwrap();
    let last_seq = runtime
        .block_on(repo.session_read_model(&session_id))
        .unwrap()
        .stats
        .last_seq;
    (dir, session_id, last_seq)
}

fn bench_cold_open(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("cold_open");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(8));

    for event_count in [1_000u64, 10_000] {
        let (dir, session_id, _last_seq) = prepare_session(event_count);
        let base = dir.path().to_path_buf();
        group.bench_function(format!("{event_count}"), |b| {
            b.to_async(&runtime).iter_batched(
                || filesystem_session_repository(base.clone()),
                |repo| {
                    let session_id = session_id.clone();
                    async move {
                        repo.session_read_model(&session_id).await.unwrap();
                    }
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_list_all_summaries(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("list_all_session_summaries");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(10));

    for session_count in [10usize, 100, 500] {
        let dir = tempfile::tempdir().unwrap();
        let repo = filesystem_session_repository(dir.path().into());
        runtime.block_on(async {
            for index in 0..session_count {
                let session_id = SessionId::new(format!("bench-list-{index}"));
                repo.create_session(started_event(&session_id))
                    .await
                    .unwrap();
                repo.append_events(user_batch(&session_id, 2, 0))
                    .await
                    .unwrap();
                repo.sync_durable_events(&session_id).await.unwrap();
            }
        });
        drop(repo);
        let base = dir.path().to_path_buf();
        group.bench_with_input(
            BenchmarkId::from_parameter(session_count),
            &session_count,
            |b, _| {
                b.to_async(&runtime).iter_batched(
                    || filesystem_session_repository(base.clone()),
                    |repo| async move {
                        repo.list_all_session_summaries().await.unwrap();
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

fn bench_create_and_lookup_populated(c: &mut Criterion) {
    const EXISTING_SESSIONS: usize = 500;
    const PROJECTS: usize = 4;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let storage_root = dir.path().to_path_buf();
    let projects_base = storage_root.join("projects");
    let mut target_sid = SessionId::new("seed-0");

    runtime.block_on(async {
        let repo = filesystem_session_repository(projects_base.clone());
        for index in 0..EXISTING_SESSIONS {
            let sid = SessionId::new(format!("seed-{index:04}"));
            let working_dir = format!("/workspace/project-{}", index % PROJECTS);
            repo.create_session(started_event_in(&sid, &working_dir))
                .await
                .unwrap();
            if index == EXISTING_SESSIONS - 1 {
                target_sid = sid;
            }
        }
    });

    let mut create_group = c.benchmark_group("create_session_populated");
    create_group.sample_size(10);
    create_group.warm_up_time(Duration::from_secs(1));
    create_group.measurement_time(Duration::from_secs(4));
    create_group.bench_function("500_existing", |b| {
        let repo = filesystem_session_repository(projects_base.clone());
        let mut seq = 0u64;
        b.to_async(&runtime).iter_custom(|iters| {
            let repo = &repo;
            let base = seq;
            seq += iters;
            async move {
                let mut total = Duration::ZERO;
                for offset in 0..iters {
                    let sid = SessionId::new(format!("new-{}", base + offset));
                    let event = started_event_in(&sid, "/workspace/project-0");
                    let started = std::time::Instant::now();
                    repo.create_session(event).await.unwrap();
                    total += started.elapsed();
                    repo.delete_session(&sid).await.unwrap();
                }
                total
            }
        });
    });
    create_group.finish();

    let mut lookup_group = c.benchmark_group("cold_read_only_lookup");
    lookup_group.sample_size(20);
    lookup_group.warm_up_time(Duration::from_secs(1));
    lookup_group.measurement_time(Duration::from_secs(4));
    lookup_group.bench_function("500_sessions_4_projects", |b| {
        let root = storage_root.clone();
        let sid = target_sid.clone();
        b.to_async(&runtime).iter(|| {
            let root = root.clone();
            let sid = sid.clone();
            async move {
                let events = replay_session_events_read_only(&root, &sid).await.unwrap();
                std::hint::black_box(events.len());
            }
        });
    });
    lookup_group.finish();
}

fn bench_catalog_reconcile_fts_and_narrow_sync(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();

    // 1. Cold catalog reconcile over 100 realistic tool-heavy sessions (16 KiB system prompts + 16
    //    KiB tool results, SQLite index deleted before each iteration).
    {
        const SESSIONS: usize = 100;
        let dir = tempfile::tempdir().unwrap();
        let projects_base = dir.path().to_path_buf();
        let big_prompt = "system-prompt-rule ".repeat(900);
        let big_tool_output = "stdout-line-payload-1234567890\n".repeat(520);
        runtime.block_on(async {
            let repo = filesystem_session_repository(projects_base.clone());
            for idx in 0..SESSIONS {
                let sid = SessionId::new(format!("heavy-cat-{idx:04}"));
                let mut started = started_event_in(&sid, &format!("/workspace/proj-{}", idx % 4));
                if let DurableEventPayload::SessionStarted(ref mut payload) = started.payload {
                    payload.initial_system_prompt.prompt.dynamic = big_prompt.clone();
                }
                repo.create_session(started).await.unwrap();
                let turn_id = new_turn_id();
                let call_id = ToolCallId::new(format!("call-{idx}"));
                let needle = if idx % 10 == 0 {
                    format!("needle-match-{idx} user request")
                } else {
                    format!("ordinary session {idx} prompt")
                };
                repo.append_events(vec![
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::TurnStarted,
                    ),
                    user_event(&sid, &needle),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::AssistantMessage {
                            message_id: new_message_id(),
                            text: "running diagnostic tool".into(),
                            reasoning_content: None,
                            thinking_blocks: vec![],
                            outcome: AssistantAttemptOutcome::Completed,
                        },
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::ToolCallRequested {
                            call_id: call_id.clone(),
                            provider_call_id: "p1".into(),
                            tool_name: "shell".into(),
                            arguments: "{\"command\":\"cargo test --workspace\"}".into(),
                        },
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::ToolCallSettled {
                            call_id,
                            outcome: ToolCallOutcome::Completed,
                            result: ToolResult::success(big_tool_output.clone()),
                        },
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id,
                        DurableEventPayload::TurnEnded {
                            reason: TurnEndReason::Completed {
                                finish_reason: TurnCompletionReason::Stop,
                            },
                        },
                    ),
                ])
                .await
                .unwrap();
                repo.sync_durable_events(&sid).await.unwrap();
            }
        });

        let index_path = projects_base.join(".astrcode-session-index.sqlite3");
        let mut reconcile_group = c.benchmark_group("cold_catalog_reconcile_heavy");
        reconcile_group.sample_size(10);
        reconcile_group.warm_up_time(Duration::from_secs(1));
        reconcile_group.measurement_time(Duration::from_secs(5));
        reconcile_group.bench_function("100_sessions", |b| {
            let base = &projects_base;
            let index_path = &index_path;
            b.to_async(&runtime).iter_batched(
                || {
                    remove_db_files(index_path);
                    filesystem_session_repository(base.clone())
                },
                |repo| async move {
                    let catalog = repo
                        .query_session_catalog(&SessionQuery {
                            limit: Some(20),
                            ..SessionQuery::default()
                        })
                        .await
                        .unwrap();
                    std::hint::black_box(catalog.total_count);
                },
                BatchSize::SmallInput,
            );
        });
        reconcile_group.finish();

        // 2. Steady-state paginated FTS5 search over the reconciled corpus.
        let warm_repo = filesystem_session_repository(projects_base.clone());
        runtime
            .block_on(warm_repo.query_session_catalog(&SessionQuery::default()))
            .unwrap();
        let fts_query = SessionQuery {
            text: Some("needle-match".into()),
            limit: Some(20),
            offset: 0,
            ..SessionQuery::default()
        };
        let mut fts_group = c.benchmark_group("steady_state_fts5_search");
        fts_group.sample_size(30);
        fts_group.warm_up_time(Duration::from_secs(1));
        fts_group.measurement_time(Duration::from_secs(3));
        fts_group.bench_function("100_sessions", |b| {
            let repo = &warm_repo;
            let query = &fts_query;
            b.to_async(&runtime).iter(|| async move {
                let catalog = repo.query_session_catalog(query).await.unwrap();
                std::hint::black_box(catalog.total_count);
            });
        });
        fts_group.finish();
    }

    // 3. Durable tool-turn sync on a session with saturated search_text (exercises narrow SQL
    //    UPDATE).
    {
        let dir = tempfile::tempdir().unwrap();
        let repo = filesystem_session_repository(dir.path().into());
        let sid = SessionId::new("bench-tool-turn");
        runtime.block_on(async {
            repo.create_session(started_event(&sid)).await.unwrap();
            let filler = format!("initial-needle {}", "a".repeat(9 * 1024));
            repo.append_events_and_sync(vec![user_event(&sid, &filler)])
                .await
                .unwrap();
        });
        let mut turn_group = c.benchmark_group("append_events_and_sync_tool_turn");
        turn_group.sample_size(30);
        turn_group.warm_up_time(Duration::from_secs(1));
        turn_group.measurement_time(Duration::from_secs(3));
        let counter = std::sync::atomic::AtomicU64::new(0);
        turn_group.bench_function("turn_lifecycle", |b| {
            let repo = &repo;
            let sid = &sid;
            let counter = &counter;
            b.to_async(&runtime).iter(|| async move {
                let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let turn_id = new_turn_id();
                let call_id = ToolCallId::new(format!("call-{id}"));
                let events = vec![
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::TurnStarted,
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::ToolCallRequested {
                            call_id: call_id.clone(),
                            provider_call_id: "p1".into(),
                            tool_name: "read".into(),
                            arguments: "{\"path\":\"src/lib.rs\"}".into(),
                        },
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id.clone(),
                        DurableEventPayload::ToolCallSettled {
                            call_id,
                            outcome: ToolCallOutcome::Completed,
                            result: ToolResult::success("ok"),
                        },
                    ),
                    DurableEvent::turn(
                        sid.clone(),
                        turn_id,
                        DurableEventPayload::TurnEnded {
                            reason: TurnEndReason::Completed {
                                finish_reason: TurnCompletionReason::Stop,
                            },
                        },
                    ),
                ];
                let stored = repo.append_events_and_sync(events).await.unwrap();
                std::hint::black_box(stored.len());
            });
        });
        turn_group.finish();
    }
}

criterion_group!(
    benches,
    bench_append,
    bench_append_and_sync,
    bench_cold_open,
    bench_list_all_summaries,
    bench_create_and_lookup_populated,
    bench_catalog_reconcile_fts_and_narrow_sync
);
criterion_main!(benches);
