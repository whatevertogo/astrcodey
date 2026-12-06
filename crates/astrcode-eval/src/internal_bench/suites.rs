//! Four DSH-adapted backend user-path benchmark suites.
//!
//! Workloads and calibration methodology adapted from DeepSeek Harness
//! (`deepseek-ai/deepseek-harness`, `benchmarks/{session-open,session-corpus,
//! agent-continuation,terminal-io}`), licensed under the MIT License
//! (Copyright (c) 2026 DeepSeek).

use std::{
    future::Future,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use astrcode_context::{
    CompactSummaryRenderOptions, ContextSnapshot,
    compaction::{can_compact_messages, compact_messages_deterministic},
};
use astrcode_core::{
    config::{
        AgentSettings, ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings,
        ProviderAuthScheme, ProviderWireFormat,
    },
    event::{
        AssistantAttemptOutcome, DurableEvent, DurableEventPayload, ParentSessionRef,
        PersistedSystemPrompt, SessionStarted, StepEndReason, SystemPromptSource, ToolCallOutcome,
        TurnCompletionReason, TurnEndReason, system_prompt_fingerprint,
        transcript_prefix_fingerprint,
    },
    llm::{
        LlmContent, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest, LlmRole,
        LlmTokenUsage, ModelLimits, SharedTranscriptMessage,
    },
    permission::ApprovalMode,
    runtime_ports::{
        NoopRuntimePorts, RuntimePortError, ToolCatalogProvider, ToolCatalogScope,
        ToolCatalogSnapshot,
    },
    tool::{
        HOST_TOOL_RESULT_MAX_BYTES, SessionToolSelection, Tool, ToolDefinition, ToolError,
        ToolExecutionContext, ToolExecutionPolicy, ToolExecutionResult, ToolOrigin,
        ToolPlanningContext, ToolResult, access::ToolPlan,
    },
    types::{SessionId, new_message_id, new_tool_call_id, new_turn_id},
    user_input::UserInput,
};
use astrcode_session::{
    Session, SessionCreateParams, SessionExtensionPorts, SessionRuntimeServices,
    SessionRuntimeState,
};
use astrcode_storage::{
    SessionEventJournal, SessionQuery, SessionReader, SessionStore, ToolResultArtifactInput,
    ToolResultArtifactStore,
    session_repo::{FileSystemSessionRepository, replay_session_events_read_only},
};
use tokio::sync::mpsc;

use super::{
    BenchScale,
    corpus_shape::{SessionShape, session_shape},
    machine_profiles::ci_time_budget,
    report::{
        BenchRecorder, BenchmarkCase, TimingSample, median_f64, process_cpu_ms, process_peak_rss_mb,
    },
};
use crate::EvalError;

const BENCH_MODEL_ID: &str = "bench-mock-model";
const BENCH_SYSTEM_PROMPT: &str = "You are AstrCode executing a deterministic internal benchmark.";
const CORPUS_NEEDLE: &str = "astrcode_bench_needle";
const CORPUS_PROJECT_COUNT: usize = 4;

// ── Shared timing harness ────────────────────────────────────────────────

fn build_timing_sample(
    wall_samples: &[f64],
    cpu_samples: &[f64],
    fallback_io_share: f64,
) -> TimingSample {
    let ms = median_f64(wall_samples);
    // On Windows, `GetProcessTimes` advances in 15.625 ms ticks; shorter samples quantize to
    // 0.0 or 15.625 ms and distort the HTML report's CPU/storage-share scaling model.
    let min_wall_for_cpu_ms = if cfg!(windows) { 25.0 } else { 1.0 };
    if cpu_samples.len() == wall_samples.len() && ms >= min_wall_for_cpu_ms {
        let cpu_ms = median_f64(cpu_samples);
        if cpu_ms > 0.0 {
            return TimingSample::WithCpu { ms, cpu_ms };
        }
    }
    TimingSample::WithIoShare {
        ms,
        io_share: fallback_io_share,
    }
}

async fn measure_async<F, Fut>(
    attempts: usize,
    fallback_io_share: f64,
    mut run: F,
) -> Result<TimingSample, EvalError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<(), EvalError>>,
{
    let count = attempts.max(1);
    let mut wall_samples = Vec::with_capacity(count);
    let mut cpu_samples = Vec::with_capacity(count);
    for attempt in 0..count {
        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        run(attempt).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        let cpu_after = process_cpu_ms();
        wall_samples.push(elapsed_ms);
        if let (Some(before), Some(after)) = (cpu_before, cpu_after) {
            cpu_samples.push((after - before).max(0.0));
        }
    }
    Ok(build_timing_sample(
        &wall_samples,
        &cpu_samples,
        fallback_io_share,
    ))
}

fn measure_sync<F>(
    attempts: usize,
    fallback_io_share: f64,
    mut run: F,
) -> Result<TimingSample, EvalError>
where
    F: FnMut(usize) -> Result<(), EvalError>,
{
    let count = attempts.max(1);
    let mut wall_samples = Vec::with_capacity(count);
    let mut cpu_samples = Vec::with_capacity(count);
    for attempt in 0..count {
        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        run(attempt)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        let cpu_after = process_cpu_ms();
        wall_samples.push(elapsed_ms);
        if let (Some(before), Some(after)) = (cpu_before, cpu_after) {
            cpu_samples.push((after - before).max(0.0));
        }
    }
    Ok(build_timing_sample(
        &wall_samples,
        &cpu_samples,
        fallback_io_share,
    ))
}

fn record_suite_peak_rss(recorder: &mut BenchRecorder, case: BenchmarkCase) {
    if let Some(rss_mb) = process_peak_rss_mb() {
        recorder.record_peak_memory(case, "peak_rss", rss_mb);
    }
}

fn storage_err(context: &str, error: astrcode_storage::StorageError) -> EvalError {
    EvalError::Other(format!("{context}: {error}"))
}

// ── Durable event fixture builders ───────────────────────────────────────

fn session_started_event(
    session_id: &SessionId,
    working_dir: &str,
    parent: Option<SessionId>,
) -> DurableEvent {
    let source_extension = parent.as_ref().map(|_| "astrcode-agent-tools".to_owned());
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: working_dir.to_owned(),
            model_id: BENCH_MODEL_ID.to_owned(),
            model_override: None,
            parent: parent.map(|parent_id| ParentSessionRef {
                session_id: parent_id,
            }),
            tool_selection: SessionToolSelection::default(),
            source_extension,
            initial_system_prompt: PersistedSystemPrompt {
                text: BENCH_SYSTEM_PROMPT.to_owned(),
                fingerprint: system_prompt_fingerprint(BENCH_SYSTEM_PROMPT),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    )
}

fn build_turn_events(
    session_id: &SessionId,
    turn_index: usize,
    tool_calls_per_turn: usize,
    tool_payload: &str,
    extra_user_tag: Option<&str>,
) -> Vec<DurableEvent> {
    let turn_id = new_turn_id();
    let mut events = Vec::with_capacity(5 + tool_calls_per_turn * 2);
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id.clone()),
        DurableEventPayload::TurnStarted,
    ));
    let user_text = match extra_user_tag {
        Some(tag) => format!("Turn {turn_index} task ({tag}): inspect workspace and verify state."),
        None => format!("Turn {turn_index} task: inspect workspace and verify state."),
    };
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id.clone()),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: user_text,
            attachments: Vec::new(),
            accepted_seq: None,
        },
    ));
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id.clone()),
        DurableEventPayload::StepStarted {
            step_index: 0,
            attempt: 1,
        },
    ));
    for tool_idx in 0..tool_calls_per_turn {
        let call_id = new_tool_call_id();
        events.push(DurableEvent::new(
            session_id.clone(),
            Some(turn_id.clone()),
            DurableEventPayload::ToolCallRequested {
                call_id: call_id.clone(),
                provider_call_id: format!("prov_{turn_index}_{tool_idx}"),
                tool_name: "bench_echo".to_owned(),
                arguments: format!(r#"{{"turn":{turn_index},"slot":{tool_idx}}}"#),
            },
        ));
        events.push(DurableEvent::new(
            session_id.clone(),
            Some(turn_id.clone()),
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success(tool_payload.to_owned()),
            },
        ));
    }
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id.clone()),
        DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: format!("Completed turn {turn_index} with {tool_calls_per_turn} tool calls."),
            reasoning_content: None,
            thinking_blocks: Vec::new(),
            outcome: AssistantAttemptOutcome::Completed,
        },
    ));
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id.clone()),
        DurableEventPayload::StepEnded {
            step_index: 0,
            attempt: 1,
            reason: StepEndReason::Completed {
                finish_reason: TurnCompletionReason::Stop,
            },
        },
    ));
    events.push(DurableEvent::new(
        session_id.clone(),
        Some(turn_id),
        DurableEventPayload::TurnEnded {
            reason: TurnEndReason::Completed {
                finish_reason: TurnCompletionReason::Stop,
            },
        },
    ));
    events
}

fn synthetic_text_payload(target_bytes: usize, seed: &str) -> String {
    if target_bytes == 0 {
        return String::new();
    }
    let unit = format!("[{seed}] status=ok line=0123456789abcdef payload=deterministic-bench\n");
    let repeats = target_bytes.div_ceil(unit.len());
    let mut out = String::with_capacity(repeats * unit.len());
    for _ in 0..repeats {
        out.push_str(&unit);
    }
    out.truncate(target_bytes);
    out
}

fn remove_sqlite_index_files(storage_root: &Path) -> Result<(), EvalError> {
    let projects_base = storage_root.join("projects");
    for suffix in ["", "-wal", "-shm"] {
        let candidate = projects_base.join(format!(".astrcode-session-index.sqlite3{suffix}"));
        if candidate.exists() {
            std::fs::remove_file(&candidate)?;
        }
    }
    Ok(())
}

// ── Suite 1: session-open ────────────────────────────────────────────────

const SESSION_OPEN_HEAVY_CASE: BenchmarkCase = BenchmarkCase {
    id: "session-open/heavy-200-turns",
    measures: "Open and replay a 200-turn session with 2 KiB tool payloads (~1,400 events, ~1.5 \
               MiB).",
    affects: "Resuming a long coding session from disk or inspecting it read-only.",
};

const SESSION_OPEN_RETRY_CASE: BenchmarkCase = BenchmarkCase {
    id: "session-open/retry-heavy",
    measures: "Cold open a retry-heavy session (20 turns x 100 failed attempts, ~6,100 events).",
    affects: "Replaying sessions with dense transient API retry error chains.",
};

pub async fn run_session_open(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const HEAVY_TURNS: usize = 200;
    const RETRY_TURNS: usize = 20;
    const FAILED_ATTEMPTS_PER_TURN: u32 = 100;

    let tempdir = tempfile::tempdir()?;
    let storage_root = tempdir.path().to_path_buf();

    // Seed fixtures using an initial repo, then drop so cold opens start with empty memory caches.
    let heavy_sid = SessionId::new("bench-open-heavy-200");
    let retry_sid = SessionId::new("bench-open-retry-heavy");
    {
        let repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
        let tool_payload = synthetic_text_payload(2_048, "open-heavy");

        repo.create_session(session_started_event(&heavy_sid, "/bench/open", None))
            .await
            .map_err(|e| storage_err("create heavy session", e))?;
        let mut heavy_events = Vec::with_capacity(HEAVY_TURNS * 7);
        for turn_index in 0..HEAVY_TURNS {
            heavy_events.extend(build_turn_events(
                &heavy_sid,
                turn_index,
                1,
                &tool_payload,
                None,
            ));
        }
        repo.append_events(heavy_events)
            .await
            .map_err(|e| storage_err("append heavy session events", e))?;
        repo.sync_durable_events(&heavy_sid)
            .await
            .map_err(|e| storage_err("sync heavy session", e))?;

        repo.create_session(session_started_event(&retry_sid, "/bench/open", None))
            .await
            .map_err(|e| storage_err("create retry session", e))?;
        let mut retry_events =
            Vec::with_capacity(RETRY_TURNS * (FAILED_ATTEMPTS_PER_TURN as usize * 3 + 5));
        for turn_index in 0..RETRY_TURNS {
            let turn_id = new_turn_id();
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id.clone()),
                DurableEventPayload::TurnStarted,
            ));
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id.clone()),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("Retry-heavy turn {turn_index}"),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ));
            for attempt in 1..=FAILED_ATTEMPTS_PER_TURN {
                retry_events.push(DurableEvent::new(
                    retry_sid.clone(),
                    Some(turn_id.clone()),
                    DurableEventPayload::StepStarted {
                        step_index: 0,
                        attempt,
                    },
                ));
                retry_events.push(DurableEvent::new(
                    retry_sid.clone(),
                    Some(turn_id.clone()),
                    DurableEventPayload::ErrorOccurred {
                        code: -32000,
                        message: format!("transient provider 503 on attempt {attempt}"),
                        recoverable: true,
                    },
                ));
                retry_events.push(DurableEvent::new(
                    retry_sid.clone(),
                    Some(turn_id.clone()),
                    DurableEventPayload::StepEnded {
                        step_index: 0,
                        attempt,
                        reason: StepEndReason::Failed {
                            error: "transient 503".to_owned(),
                        },
                    },
                ));
            }
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id.clone()),
                DurableEventPayload::StepStarted {
                    step_index: 0,
                    attempt: FAILED_ATTEMPTS_PER_TURN + 1,
                },
            ));
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id.clone()),
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("Recovered after {FAILED_ATTEMPTS_PER_TURN} retries."),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: AssistantAttemptOutcome::Completed,
                },
            ));
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id.clone()),
                DurableEventPayload::StepEnded {
                    step_index: 0,
                    attempt: FAILED_ATTEMPTS_PER_TURN + 1,
                    reason: StepEndReason::Completed {
                        finish_reason: TurnCompletionReason::Stop,
                    },
                },
            ));
            retry_events.push(DurableEvent::new(
                retry_sid.clone(),
                Some(turn_id),
                DurableEventPayload::TurnEnded {
                    reason: TurnEndReason::Completed {
                        finish_reason: TurnCompletionReason::Stop,
                    },
                },
            ));
        }
        repo.append_events(retry_events)
            .await
            .map_err(|e| storage_err("append retry session events", e))?;
        repo.sync_durable_events(&retry_sid)
            .await
            .map_err(|e| storage_err("sync retry session", e))?;
    }

    let cold_open_heavy = measure_async(ATTEMPTS, 0.35, |_| {
        let root = storage_root.clone();
        let sid = heavy_sid.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err("cold open heavy", e))?;
            if model.stats.last_seq < (HEAVY_TURNS as u64) * 5 {
                return Err(EvalError::Other("unexpectedly short heavy replay".into()));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_HEAVY_CASE,
        "cold_open_read_model",
        cold_open_heavy,
        Some(ci_time_budget(25.0)),
    );

    let warm_repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
    warm_repo
        .session_read_model(&heavy_sid)
        .await
        .map_err(|e| storage_err("warm prime heavy", e))?;
    let warm_open_heavy = measure_async(ATTEMPTS, 0.05, |_| {
        let repo = &warm_repo;
        let sid = heavy_sid.clone();
        async move {
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err("warm open heavy", e))?;
            std::hint::black_box(model.stats.last_seq);
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_HEAVY_CASE,
        "warm_open_cached",
        warm_open_heavy,
        Some(ci_time_budget(2.0)),
    );
    drop(warm_repo);

    let cold_replay_ro = measure_async(ATTEMPTS, 0.35, |_| {
        let root = storage_root.clone();
        let sid = heavy_sid.clone();
        async move {
            let events = replay_session_events_read_only(&root, &sid)
                .await
                .map_err(|e| storage_err("read-only replay heavy", e))?;
            if events.len() < HEAVY_TURNS * 5 {
                return Err(EvalError::Other("short read-only replay".into()));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_HEAVY_CASE,
        "cold_replay_read_only",
        cold_replay_ro,
        Some(ci_time_budget(20.0)),
    );

    let cold_open_retry = measure_async(ATTEMPTS, 0.30, |_| {
        let root = storage_root.clone();
        let sid = retry_sid.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err("cold open retry", e))?;
            if model.stats.last_seq < 5_000 {
                return Err(EvalError::Other("unexpectedly short retry replay".into()));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_RETRY_CASE,
        "cold_open_read_model",
        cold_open_retry,
        Some(ci_time_budget(40.0)),
    );

    record_suite_peak_rss(recorder, SESSION_OPEN_HEAVY_CASE);
    Ok(())
}

// ── Suite 2: session-corpus ──────────────────────────────────────────────

fn corpus_list_case(scale: BenchScale) -> BenchmarkCase {
    match scale {
        BenchScale::Standard => BenchmarkCase {
            id: "session-corpus/list",
            measures: "Catalog 120 sessions across 4 projects shaped by DSH's 22-quantile \
                       distribution (capped at 1,200 events/session for fast local/CI runs).",
            affects: "Cold startup reconciliation and steady-state session list responsiveness.",
        },
        BenchScale::Full => BenchmarkCase {
            id: "session-corpus/list",
            measures: "Catalog 1,000 sessions across 4 projects following DSH's unscaled \
                       22-quantile distribution.",
            affects: "Cold startup reconciliation and steady-state session list responsiveness at \
                      large local history scale.",
        },
    }
}

const CORPUS_SEARCH_CASE: BenchmarkCase = BenchmarkCase {
    id: "session-corpus/search",
    measures: "SQLite FTS5 full-text search across indexed multi-project sessions.",
    affects: "Interactive session search latency in CLI/Desktop/Web history pickers.",
};

const CORPUS_FORK_CASE: BenchmarkCase = BenchmarkCase {
    id: "session-corpus/fork",
    measures: "Cold replay + ContextSnapshot + transcript_prefix_fingerprint at p50 and p99 \
               session sizes.",
    affects: "Forking or branching from an existing session at median and tail lengths.",
};

fn effective_corpus_shape(rank: usize, total: usize, scale: BenchScale) -> SessionShape {
    let raw = session_shape(rank, total).unwrap_or(SessionShape {
        anchor: 0,
        events: 22,
        logical_bytes: 37_233,
        turns: 1,
    });
    match scale {
        BenchScale::Standard => SessionShape {
            anchor: raw.anchor,
            events: raw.events.min(1_200),
            logical_bytes: raw.logical_bytes.min(262_144),
            turns: raw.turns.clamp(1, 60),
        },
        BenchScale::Full => raw,
    }
}

pub async fn run_session_corpus(
    recorder: &mut BenchRecorder,
    scale: BenchScale,
) -> Result<(), EvalError> {
    let (session_count, cold_attempts) = match scale {
        BenchScale::Standard => (120usize, 3usize),
        BenchScale::Full => (1_000usize, 1usize),
    };
    const WARM_ATTEMPTS: usize = 5;

    let tempdir = tempfile::tempdir()?;
    let storage_root = tempdir.path().to_path_buf();

    let mut session_ids = Vec::with_capacity(session_count);
    let mut expected_needle_matches = 0usize;
    {
        let repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
        for rank in 0..session_count {
            let shape = effective_corpus_shape(rank, session_count, scale);
            let sid = SessionId::new(format!("bench-corpus-{rank:04}"));
            let project = format!("/bench/corpus-project-{}", rank % CORPUS_PROJECT_COUNT);
            repo.create_session(session_started_event(&sid, &project, None))
                .await
                .map_err(|e| storage_err("create corpus session", e))?;

            let has_needle = rank % 10 == 0;
            if has_needle {
                expected_needle_matches += 1;
            }
            let turns = shape.turns.max(1);
            // Approximate target event budget (~6-8 events per turn, with at least 1 tool call
            // when `events` exceeds basic turn overhead).
            let approx_events_per_turn = (shape.events / turns).max(5);
            let tools_per_turn = approx_events_per_turn.saturating_sub(5) / 2;
            let total_tool_calls = (turns * tools_per_turn).max(1);
            let payload_bytes = (shape.logical_bytes / total_tool_calls).clamp(128, 8_192);
            let payload = synthetic_text_payload(payload_bytes, "corpus");

            let mut events = Vec::with_capacity(turns * (5 + tools_per_turn * 2));
            for turn_idx in 0..turns {
                let tag = (has_needle && turn_idx == 0).then_some(CORPUS_NEEDLE);
                events.extend(build_turn_events(
                    &sid,
                    turn_idx,
                    tools_per_turn,
                    &payload,
                    tag,
                ));
            }
            repo.append_events(events)
                .await
                .map_err(|e| storage_err("append corpus events", e))?;
            session_ids.push(sid);
        }
    }

    let list_case = corpus_list_case(scale);

    // 1. Cold catalog reconcile from JSONL with no pre-built SQLite index.
    let cold_budget_ms = match scale {
        BenchScale::Standard => ci_time_budget(120.0),
        BenchScale::Full => ci_time_budget(6_000.0),
    };
    let cold_reconcile = measure_async(cold_attempts, 0.55, |_| {
        let root = storage_root.clone();
        async move {
            remove_sqlite_index_files(&root)?;
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let catalog = repo
                .query_session_catalog(&SessionQuery::default())
                .await
                .map_err(|e| storage_err("cold catalog reconcile", e))?;
            if catalog.total_count != session_count {
                return Err(EvalError::Other(format!(
                    "expected {session_count} corpus sessions, got {}",
                    catalog.total_count
                )));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        list_case,
        "cold_catalog_reconcile",
        cold_reconcile,
        Some(cold_budget_ms),
    );

    // 2. Steady-state warm catalog query (SQLite index already synced).
    let warm_repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
    warm_repo
        .query_session_catalog(&SessionQuery::default())
        .await
        .map_err(|e| storage_err("warm prime catalog", e))?;
    let steady_catalog = measure_async(WARM_ATTEMPTS, 0.15, |_| {
        let repo = &warm_repo;
        async move {
            let catalog = repo
                .query_session_catalog(&SessionQuery::default())
                .await
                .map_err(|e| storage_err("steady catalog query", e))?;
            if catalog.total_count != session_count {
                return Err(EvalError::Other("steady catalog count mismatch".into()));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        list_case,
        "steady_state_catalog",
        steady_catalog,
        Some(ci_time_budget(5.0)),
    );

    // 3. FTS5 full-text search across corpus.
    let fts_query = SessionQuery {
        text: Some(CORPUS_NEEDLE.to_owned()),
        limit: Some(50),
        ..SessionQuery::default()
    };
    let search_sample = measure_async(WARM_ATTEMPTS, 0.15, |_| {
        let repo = &warm_repo;
        let query = fts_query.clone();
        async move {
            let catalog = repo
                .query_session_catalog(&query)
                .await
                .map_err(|e| storage_err("fts5 query", e))?;
            if catalog.total_count != expected_needle_matches {
                return Err(EvalError::Other(format!(
                    "expected {expected_needle_matches} FTS5 matches, got {}",
                    catalog.total_count
                )));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        CORPUS_SEARCH_CASE,
        "fts5_query",
        search_sample,
        Some(ci_time_budget(5.0)),
    );
    drop(warm_repo);

    // 4. Cold fork prep (replay + ContextSnapshot + transcript_prefix_fingerprint) at p50 & p99.
    let p50_sid = session_ids[session_count / 2].clone();
    let p99_sid = session_ids[(session_count * 99 / 100).min(session_count - 1)].clone();

    let fork_p50 = measure_async(WARM_ATTEMPTS, 0.30, |_| {
        let root = storage_root.clone();
        let sid = p50_sid.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err("fork p50 open", e))?;
            let shared: Vec<SharedTranscriptMessage> = model
                .model_context
                .messages
                .iter()
                .map(|m| SharedTranscriptMessage {
                    message: Arc::clone(&m.message),
                    origin: m.origin,
                })
                .collect();
            let snapshot = ContextSnapshot::from_shared_transcript(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                shared,
            );
            let fp = transcript_prefix_fingerprint(&snapshot.system_prompt, &snapshot.messages)
                .map_err(|e| EvalError::Other(format!("p50 fingerprint: {e}")))?;
            std::hint::black_box(fp);
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        CORPUS_FORK_CASE,
        "replay_and_snapshot_p50",
        fork_p50,
        Some(ci_time_budget(20.0)),
    );

    let fork_p99_budget = match scale {
        BenchScale::Standard => ci_time_budget(30.0),
        BenchScale::Full => ci_time_budget(600.0),
    };
    let fork_p99 = measure_async(WARM_ATTEMPTS, 0.30, |_| {
        let root = storage_root.clone();
        let sid = p99_sid.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err("fork p99 open", e))?;
            let shared: Vec<SharedTranscriptMessage> = model
                .model_context
                .messages
                .iter()
                .map(|m| SharedTranscriptMessage {
                    message: Arc::clone(&m.message),
                    origin: m.origin,
                })
                .collect();
            let snapshot = ContextSnapshot::from_shared_transcript(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                shared,
            );
            let fp = transcript_prefix_fingerprint(&snapshot.system_prompt, &snapshot.messages)
                .map_err(|e| EvalError::Other(format!("p99 fingerprint: {e}")))?;
            std::hint::black_box(fp);
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        CORPUS_FORK_CASE,
        "replay_and_snapshot_p99",
        fork_p99,
        Some(fork_p99_budget),
    );

    record_suite_peak_rss(recorder, list_case);
    Ok(())
}

// ── Suite 3: agent-continuation ──────────────────────────────────────────

const AGENT_REQUEST_HISTORY_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/request-history",
    measures: "Prepare 40 provider requests over an 800-turn x 4-tool x 2 KiB transcript (5,600 \
               messages).",
    affects: "Per-step CPU overhead assembling LLM context on long coding sessions.",
};

const AGENT_LIVE_CONTINUATION_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/tool-heavy-live",
    measures: "Run 20 live continuation turns x 8 parallel tool calls (160 tool executions) \
               through Session + TurnLoop + FileSystemSessionRepository.",
    affects: "End-to-end local harness overhead per agent turn under heavy tool calling.",
};

const AGENT_SINGLE_TURN_COMPACT_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/single-turn-compact",
    measures: "Deterministic step-boundary compaction over an 800-step single-turn autonomous \
               trajectory.",
    affects: "Compaction split speed and zero-deadlock recovery in long autonomous runs.",
};

const AGENT_CHILD_CATALOG_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/child-catalog",
    measures: "Discover and filter 16 nested subagent child sessions (each 80 turns) under a \
               parent session.",
    affects: "Subagent tree listing and lineage queries when orchestrating parallel child agents.",
};

struct BenchEchoTool;

#[async_trait::async_trait]
impl Tool for BenchEchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bench_echo".to_owned(),
            description: "Deterministic zero-I/O echo tool for internal benchmarks.".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "turn": { "type": "integer" },
                    "slot": { "type": "integer" }
                }
            }),
            strict: false,
            origin: ToolOrigin::Bundled,
        }
    }

    fn execution_policy(&self) -> ToolExecutionPolicy {
        ToolExecutionPolicy::PARALLEL
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        Ok(ToolPlan::default())
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        let turn = arguments.get("turn").and_then(|v| v.as_u64()).unwrap_or(0);
        let slot = arguments.get("slot").and_then(|v| v.as_u64()).unwrap_or(0);
        let body = format!(
            "echo turn={turn} slot={slot} {}",
            "ok-payload-segment-".repeat(24)
        );
        Ok(ToolExecutionResult::completed(ToolResult::success(body)))
    }
}

struct BenchToolCatalog {
    tools: Vec<Arc<dyn Tool>>,
}

#[async_trait::async_trait]
impl ToolCatalogProvider for BenchToolCatalog {
    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(
            self.revision(),
            self.tools.clone(),
        ))
    }
}

struct BenchContinuationLlm {
    tools_per_turn: usize,
    turn_counter: AtomicUsize,
}

impl BenchContinuationLlm {
    fn new(tools_per_turn: usize) -> Self {
        Self {
            tools_per_turn,
            turn_counter: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for BenchContinuationLlm {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let last_role = request.messages.last().map(|m| m.role);
        if matches!(last_role, Some(LlmRole::Tool)) {
            let _ = tx.send(LlmEvent::ContentDelta {
                delta: "All tool results verified; turn complete.".to_owned(),
            });
            let _ = tx.send(LlmEvent::Usage {
                usage: LlmTokenUsage {
                    input_tokens: Some(request.messages.len() as u64 * 64),
                    output_tokens: Some(24),
                    total_tokens: Some(request.messages.len() as u64 * 64 + 24),
                    ..LlmTokenUsage::default()
                },
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".to_owned(),
            });
        } else {
            let turn = self.turn_counter.fetch_add(1, Ordering::Relaxed);
            for slot in 0..self.tools_per_turn {
                let call_id = format!("bench_call_{turn}_{slot}");
                let args = format!(r#"{{"turn":{turn},"slot":{slot}}}"#);
                let _ = tx.send(LlmEvent::ToolCallStart {
                    call_id: call_id.clone(),
                    name: "bench_echo".to_owned(),
                    arguments: args,
                });
                let _ = tx.send(LlmEvent::ToolCallArgumentsCompleted { call_id });
            }
            let _ = tx.send(LlmEvent::Usage {
                usage: LlmTokenUsage {
                    input_tokens: Some(request.messages.len() as u64 * 64),
                    output_tokens: Some(64),
                    total_tokens: Some(request.messages.len() as u64 * 64 + 64),
                    ..LlmTokenUsage::default()
                },
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "tool_calls".to_owned(),
            });
        }
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits {
            max_input_tokens: 200_000,
            max_output_tokens: 8_192,
        }
    }
}

fn bench_effective_config(tools_per_turn: usize) -> EffectiveConfig {
    EffectiveConfig {
        llm: LlmSettings {
            provider_kind: "bench-mock".to_owned(),
            wire_format: ProviderWireFormat::OpenAiChatCompletions,
            auth_scheme: ProviderAuthScheme::Bearer,
            base_url: String::new(),
            api_key: String::new(),
            model_id: BENCH_MODEL_ID.to_owned(),
            max_tokens: 8_192,
            context_limit: 200_000,
            connect_timeout_secs: 5,
            read_timeout_secs: 5,
            max_retries: 0,
            retry_base_delay_ms: 0,
            supports_prompt_cache_key: false,
            supports_stream_usage: false,
            supports_strict_tool_use: false,
            prompt_cache_retention: None,
            thinking: Default::default(),
            thinking_capability: None,
            thinking_configured: false,
        },
        context: ContextSettings {
            auto_compact_enabled: false,
            ..ContextSettings::default()
        },
        agent: AgentSettings {
            tool_max_parallel_calls: tools_per_turn.max(1),
            approval_mode: ApprovalMode::Yolo,
            ..AgentSettings::default()
        },
        permissions: Default::default(),
        extensions: ExtensionSettings::default(),
    }
}

fn build_historical_shared_transcript(
    turns: usize,
    tools_per_turn: usize,
    tool_result_bytes: usize,
) -> Vec<SharedTranscriptMessage> {
    let tool_body = synthetic_text_payload(tool_result_bytes, "hist-tool");
    let mut messages = Vec::with_capacity(turns * (3 + tools_per_turn));
    for turn in 0..turns {
        messages.push(SharedTranscriptMessage {
            message: Arc::new(LlmMessage::user(format!(
                "Historical turn {turn}: analyze module dependencies and tests."
            ))),
            origin: None,
        });
        let tool_calls: Vec<LlmContent> = (0..tools_per_turn)
            .map(|slot| LlmContent::ToolCall {
                call_id: format!("hcall_{turn}_{slot}"),
                provider_call_id: Some(format!("p_{turn}_{slot}")),
                name: "bench_echo".to_owned(),
                arguments: serde_json::json!({ "turn": turn, "slot": slot }),
                raw_arguments: None,
            })
            .collect();
        messages.push(SharedTranscriptMessage {
            message: Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: tool_calls,
                name: None,
                reasoning_content: None,
            }),
            origin: None,
        });
        for slot in 0..tools_per_turn {
            messages.push(SharedTranscriptMessage {
                message: Arc::new(LlmMessage::tool(
                    "bench_echo",
                    format!("hcall_{turn}_{slot}"),
                    tool_body.clone(),
                    false,
                )),
                origin: None,
            });
        }
        messages.push(SharedTranscriptMessage {
            message: Arc::new(LlmMessage::assistant(format!(
                "Turn {turn} analysis complete."
            ))),
            origin: None,
        });
    }
    messages
}

fn build_single_turn_autonomous_messages(steps: usize) -> Vec<LlmMessage> {
    let mut messages = Vec::with_capacity(1 + steps * 2);
    messages.push(LlmMessage::user(
        "Refactor and verify the entire workspace autonomously.",
    ));
    for step in 0..steps {
        let call_id = format!("step_call_{step}");
        messages.push(LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                call_id: call_id.clone(),
                provider_call_id: None,
                name: "bench_echo".to_owned(),
                arguments: serde_json::json!({ "step": step }),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        });
        messages.push(LlmMessage::tool(
            "bench_echo",
            call_id,
            format!("step {step} output: verified crate invariants and tests"),
            false,
        ));
    }
    messages
}

pub async fn run_agent_continuation(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    // DSH exact workload dimensions (`benchmarks/agent-continuation`).
    const HISTORY_TURNS: usize = 800;
    const TOOLS_PER_HISTORICAL_TURN: usize = 4;
    const TOOL_RESULT_CHARS: usize = 2_048;
    const REQUEST_TURNS: usize = 40;
    const CONTINUATION_TURNS: usize = 20;
    const TOOLS_PER_LIVE_TURN: usize = 8;
    const SINGLE_TURN_STEPS: usize = 800;
    const CHILDREN: usize = 16;
    const CHILD_HISTORY_TURNS: usize = 80;

    // 1. Request preparation over 800-turn x 4-tool history across 40 rounds.
    let shared_history = build_historical_shared_transcript(
        HISTORY_TURNS,
        TOOLS_PER_HISTORICAL_TURN,
        TOOL_RESULT_CHARS,
    );
    let request_prep = measure_sync(3, 0.0, |_| {
        for round in 0..REQUEST_TURNS {
            let snapshot = ContextSnapshot::from_shared_transcript(
                round as u64,
                BENCH_SYSTEM_PROMPT.to_owned(),
                shared_history.clone(),
            );
            let request = snapshot.request_messages(snapshot.messages.clone());
            let tokens = snapshot.estimate_own_input_tokens(1_200, 200_000);
            let compactable = can_compact_messages(&snapshot.messages, Some(2));
            if !compactable || tokens == 0 || request.is_empty() {
                return Err(EvalError::Other(
                    "invalid request preparation output".into(),
                ));
            }
            std::hint::black_box((request.len(), tokens));
        }
        Ok(())
    })?;
    recorder.record_timing(
        AGENT_REQUEST_HISTORY_CASE,
        "prepare_40_turns",
        request_prep,
        Some(ci_time_budget(250.0)),
    );

    // 2. Live 20-turn x 8-parallel-tool continuation through real Session + TurnLoop + Storage.
    let live_sample = measure_async(3, 0.20, |attempt| async move {
        let tempdir = tempfile::tempdir()?;
        let store: Arc<dyn SessionStore> = Arc::new(
            FileSystemSessionRepository::with_storage_root(tempdir.path().to_path_buf()),
        );
        let session_id = SessionId::new(format!("bench-live-cont-{attempt}"));
        let runtime = Arc::new(SessionRuntimeState::new(
            session_id.clone(),
            Arc::clone(&store),
        ));
        let llm: Arc<dyn LlmProvider> = Arc::new(BenchContinuationLlm::new(TOOLS_PER_LIVE_TURN));
        let tool_catalog: Arc<dyn ToolCatalogProvider> = Arc::new(BenchToolCatalog {
            tools: vec![Arc::new(BenchEchoTool)],
        });
        let noop = Arc::new(NoopRuntimePorts);
        let services = Arc::new(SessionRuntimeServices::new(
            llm,
            bench_effective_config(TOOLS_PER_LIVE_TURN),
            SessionExtensionPorts::from_immutable_ports(
                tool_catalog,
                noop.clone(),
                noop.clone(),
                noop,
            ),
        ));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: tempdir.path().to_string_lossy().into_owned(),
            model_id: BENCH_MODEL_ID.to_owned(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: services,
        })
        .await
        .map_err(|e| EvalError::Other(format!("create live bench session: {e}")))?;

        for turn in 0..CONTINUATION_TURNS {
            let handle = session
                .submit(
                    UserInput::text_only(format!("Continue step batch {turn}")),
                    new_turn_id(),
                    None,
                )
                .await
                .map_err(|e| EvalError::Other(format!("submit live turn {turn}: {e}")))?;
            let result = handle
                .wait()
                .await
                .ok_or_else(|| EvalError::Other(format!("live turn {turn} task panicked")))?;
            if !matches!(result.finalization.reason, TurnEndReason::Completed { .. }) {
                return Err(EvalError::Other(format!(
                    "live turn {turn} did not complete cleanly: {:?}",
                    result.finalization.reason
                )));
            }
        }
        let model = session
            .read_model()
            .await
            .map_err(|e| EvalError::Other(format!("read live model: {e}")))?;
        if model.model_context.messages.len() < CONTINUATION_TURNS * (2 + TOOLS_PER_LIVE_TURN) {
            return Err(EvalError::Other(format!(
                "live session recorded too few messages: {}",
                model.model_context.messages.len()
            )));
        }
        Ok(())
    })
    .await?;
    recorder.record_timing(
        AGENT_LIVE_CONTINUATION_CASE,
        "continue_20_turns",
        live_sample,
        Some(ci_time_budget(120.0)),
    );

    // 3. Single-turn 800-step deterministic compaction split.
    let autonomous_messages = build_single_turn_autonomous_messages(SINGLE_TURN_STEPS);
    let autonomous_snapshot = ContextSnapshot::new(
        SINGLE_TURN_STEPS as u64,
        BENCH_SYSTEM_PROMPT.to_owned(),
        autonomous_messages.clone(),
    );
    let compact_sample = measure_sync(5, 0.0, |_| {
        let exec = compact_messages_deterministic(
            &autonomous_messages,
            Some(BENCH_SYSTEM_PROMPT),
            &CompactSummaryRenderOptions::default(),
            Some(2),
        )
        .map_err(|reason| EvalError::Other(format!("single-turn compact skipped: {reason:?}")))?;
        let retained = autonomous_snapshot
            .retained_transcript_messages(&exec.result.retained_messages)
            .ok_or_else(|| EvalError::Other("retained tail mismatch".into()))?;
        if exec.result.messages_removed == 0 || retained.is_empty() {
            return Err(EvalError::Other(
                "invalid single-turn compact output".into(),
            ));
        }
        std::hint::black_box((exec.result.messages_removed, retained.len()));
        Ok(())
    })?;
    recorder.record_timing(
        AGENT_SINGLE_TURN_COMPACT_CASE,
        "compact_800_step_split",
        compact_sample,
        Some(ci_time_budget(10.0)),
    );

    // 4. Nested subagent child catalog discovery (1 parent + 16 children x 80 turns).
    let child_tempdir = tempfile::tempdir()?;
    let child_root = child_tempdir.path().to_path_buf();
    let parent_sid = SessionId::new("bench-agent-parent");
    {
        let repo = FileSystemSessionRepository::with_storage_root(child_root.clone());
        let payload = synthetic_text_payload(512, "child");
        repo.create_session(session_started_event(&parent_sid, "/bench/agent", None))
            .await
            .map_err(|e| storage_err("create parent session", e))?;
        repo.append_events(build_turn_events(&parent_sid, 0, 1, &payload, None))
            .await
            .map_err(|e| storage_err("append parent events", e))?;
        for child_idx in 0..CHILDREN {
            let child_sid = SessionId::new(format!("bench-agent-child-{child_idx:02}"));
            repo.create_session(session_started_event(
                &child_sid,
                "/bench/agent",
                Some(parent_sid.clone()),
            ))
            .await
            .map_err(|e| storage_err("create child session", e))?;
            let mut events = Vec::with_capacity(CHILD_HISTORY_TURNS * 7);
            for turn_idx in 0..CHILD_HISTORY_TURNS {
                events.extend(build_turn_events(&child_sid, turn_idx, 1, &payload, None));
            }
            repo.append_events(events)
                .await
                .map_err(|e| storage_err("append child events", e))?;
        }
        // Prime SQLite index once before measuring cold repo restart + filtered child query.
        repo.list_all_session_summaries()
            .await
            .map_err(|e| storage_err("prime child catalog", e))?;
    }

    let child_query = SessionQuery {
        parent_session_id: Some(Some(parent_sid.clone())),
        include_subagents: true,
        ..SessionQuery::default()
    };
    let child_catalog_sample = measure_async(5, 0.25, |_| {
        let root = child_root.clone();
        let query = child_query.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let all = repo
                .list_all_session_summaries()
                .await
                .map_err(|e| storage_err("list all summaries", e))?;
            let children = repo
                .query_session_catalog(&query)
                .await
                .map_err(|e| storage_err("query child catalog", e))?;
            if all.len() != CHILDREN + 1 || children.total_count != CHILDREN {
                return Err(EvalError::Other(format!(
                    "expected {} total / {CHILDREN} children, got {} / {}",
                    CHILDREN + 1,
                    all.len(),
                    children.total_count
                )));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        AGENT_CHILD_CATALOG_CASE,
        "list_16_children",
        child_catalog_sample,
        Some(ci_time_budget(25.0)),
    );

    record_suite_peak_rss(recorder, AGENT_LIVE_CONTINUATION_CASE);
    Ok(())
}

// ── Suite 4: terminal-io ─────────────────────────────────────────────────

const TERMINAL_IO_1MIB_CASE: BenchmarkCase = BenchmarkCase {
    id: "terminal-io/spill-1mib",
    measures: "Write a 1 MiB synthetic terminal log through ToolResultArtifactStore (zstd spill) \
               and read head/mid/tail 20 KiB slices.",
    affects: "Latency when large command outputs spill out of inline context into compressed \
              session artifacts.",
};

const TERMINAL_IO_5MIB_CASE: BenchmarkCase = BenchmarkCase {
    id: "terminal-io/spill-5mib",
    measures: "Write a 5 MiB synthetic terminal log through ToolResultArtifactStore (zstd spill) \
               and read head/mid/tail 20 KiB slices.",
    affects: "Latency and peak memory during bursty compiler/test output capture.",
};

fn synthetic_terminal_output(target_bytes: usize) -> String {
    let mut out = String::with_capacity(target_bytes + 128);
    let mut line = 0usize;
    while out.len() < target_bytes {
        out.push_str(&format!(
            "line={line:06} target=crates/astrcode-session/src/turn_runner.rs:412 status=ok \
             elapsed_us={}\n",
            (line * 17) % 9_973
        ));
        line += 1;
    }
    out.truncate(target_bytes);
    out
}

pub async fn run_terminal_io(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const ONE_MIB: usize = 1_048_576;
    const FIVE_MIB: usize = 5 * ONE_MIB;

    let tempdir = tempfile::tempdir()?;
    let repo = FileSystemSessionRepository::with_storage_root(tempdir.path().to_path_buf());
    let sid = SessionId::new("bench-terminal-io");
    repo.create_session(session_started_event(&sid, "/bench/terminal", None))
        .await
        .map_err(|e| storage_err("create terminal-io session", e))?;

    let payload_1mib = synthetic_terminal_output(ONE_MIB);
    let sample_1mib = measure_async(ATTEMPTS, 0.30, |attempt| {
        let repo = &repo;
        let sid = sid.clone();
        let content = payload_1mib.clone();
        async move {
            let written = repo
                .write_tool_result_artifact(
                    &sid,
                    ToolResultArtifactInput {
                        call_id: format!("term_1m_{attempt}"),
                        tool_name: "shell".to_owned(),
                        content,
                    },
                )
                .await
                .map_err(|e| storage_err("write 1 MiB artifact", e))?;
            for offset in [
                0,
                written.bytes / 2,
                written.bytes.saturating_sub(HOST_TOOL_RESULT_MAX_BYTES),
            ] {
                let slice = repo
                    .read_tool_result_artifact(
                        &sid,
                        &written.artifact_id,
                        offset,
                        HOST_TOOL_RESULT_MAX_BYTES,
                    )
                    .await
                    .map_err(|e| storage_err("read 1 MiB slice", e))?;
                if slice.content.is_empty() {
                    return Err(EvalError::Other("empty 1 MiB artifact slice".into()));
                }
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        TERMINAL_IO_1MIB_CASE,
        "write_and_slice",
        sample_1mib,
        Some(ci_time_budget(30.0)),
    );

    let payload_5mib = synthetic_terminal_output(FIVE_MIB);
    let sample_5mib = measure_async(ATTEMPTS, 0.30, |attempt| {
        let repo = &repo;
        let sid = sid.clone();
        let content = payload_5mib.clone();
        async move {
            let written = repo
                .write_tool_result_artifact(
                    &sid,
                    ToolResultArtifactInput {
                        call_id: format!("term_5m_{attempt}"),
                        tool_name: "shell".to_owned(),
                        content,
                    },
                )
                .await
                .map_err(|e| storage_err("write 5 MiB artifact", e))?;
            for offset in [
                0,
                written.bytes / 2,
                written.bytes.saturating_sub(HOST_TOOL_RESULT_MAX_BYTES),
            ] {
                let slice = repo
                    .read_tool_result_artifact(
                        &sid,
                        &written.artifact_id,
                        offset,
                        HOST_TOOL_RESULT_MAX_BYTES,
                    )
                    .await
                    .map_err(|e| storage_err("read 5 MiB slice", e))?;
                if slice.content.is_empty() {
                    return Err(EvalError::Other("empty 5 MiB artifact slice".into()));
                }
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        TERMINAL_IO_5MIB_CASE,
        "write_and_slice",
        sample_5mib,
        Some(ci_time_budget(60.0)),
    );

    record_suite_peak_rss(recorder, TERMINAL_IO_5MIB_CASE);
    Ok(())
}
