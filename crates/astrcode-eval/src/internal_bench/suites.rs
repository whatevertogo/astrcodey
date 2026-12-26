//! Six DSH-adapted backend user-path benchmark suites with deterministic invariant gates.
//!
//! Workloads, calibration methodology, and invariant checks adapted from DeepSeek Harness
//! (`deepseek-ai/deepseek-harness`, `benchmarks/`), licensed under the MIT License
//! (Copyright (c) 2026 DeepSeek).

use std::{
    future::Future,
    path::{Path, PathBuf},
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
        PersistedSystemPrompt, Phase, SessionStarted, StepEndReason, StoredEvent,
        SystemPromptSource, ToolCallOutcome, TurnCompletionReason, TurnEndReason,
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
    Session, SessionExtensionPorts, SessionRuntimeServices, SessionRuntimeState,
};
use astrcode_session_projection::{SessionReadModelProjection, SessionSummaryProjection, replay};
use astrcode_storage::{
    SessionBlobStore, SessionEventJournal, SessionPathResolver, SessionQuery, SessionReader,
    SessionStore, ToolResultArtifactInput, ToolResultArtifactStore,
    session_repo::{FileSystemSessionRepository, replay_session_events_read_only},
};
use serde::{Deserialize, Serialize};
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
const CORPUS_SEED_BATCH_EVENTS: usize = 256;
const CORPUS_SEED_REPO_ROTATE_SESSIONS: usize = 32;
const CORPUS_MANIFEST_FILE: &str = "corpus-manifest.json";

/// Calibrated reference-machine expectations (ms) backed by recorded `ubuntu-latest`
/// (AMD EPYC 9V74 / 7763) CI medians. Each budget equals `ci_time_budget(expected_ms)`
/// (`2.0x CI_TIME_SCALE * 1.25x PERFORMANCE_BUDGET_HEADROOM = 2.5x`).
pub(crate) mod budgets {
    use super::ci_time_budget;

    // session-open (ubuntu-latest EPYC 9V74 observed: 3.4 / 0.0 / 2.5 / 7.7 ms)
    pub(crate) const OPEN_HEAVY_COLD: f64 = 15.0;
    pub(crate) const OPEN_HEAVY_WARM: f64 = 2.0;
    pub(crate) const OPEN_HEAVY_READ_ONLY: f64 = 12.0;
    pub(crate) const OPEN_RETRY_COLD: f64 = 25.0;

    // session-corpus standard (EPYC 9V74: 38.6 / 0.2 / 1.6 / 1.4 / 6.5 ms)
    // session-corpus full 1,000 sessions (EPYC 7763: 845.0 / 1.4 / 2.7 / 1.3 / 80.8 ms)
    pub(crate) const CORPUS_COLD_STANDARD: f64 = 80.0;
    pub(crate) const CORPUS_COLD_FULL: f64 = 1_600.0;
    pub(crate) const CORPUS_STEADY: f64 = 5.0;
    pub(crate) const CORPUS_FTS5: f64 = 5.0;
    pub(crate) const CORPUS_FORK_P50: f64 = 10.0;
    pub(crate) const CORPUS_FORK_P99_STANDARD: f64 = 20.0;
    pub(crate) const CORPUS_FORK_P99_FULL: f64 = 200.0;

    // agent-continuation (EPYC 9V74/7763; tool-heavy-live resumes 800 prior turns + 20x8 live)
    pub(crate) const AGENT_REQUEST_PREP: f64 = 180.0;
    pub(crate) const AGENT_LIVE_20_TURNS: f64 = 240.0;
    pub(crate) const AGENT_SINGLE_TURN_COMPACT: f64 = 5.0;
    pub(crate) const AGENT_CHILD_CATALOG: f64 = 15.0;

    // terminal-io (EPYC 9V74: 5.4 / 16.8 ms)
    pub(crate) const TERMINAL_SPILL_1MIB: f64 = 20.0;
    pub(crate) const TERMINAL_SPILL_5MIB: f64 = 40.0;

    // blob-io (EPYC 7763 observed: 3.8 / 14.5 / 22.1 ms)
    pub(crate) const BLOB_ROUNDTRIP_1MIB: f64 = 12.0;
    pub(crate) const BLOB_ROUNDTRIP_4MIB: f64 = 35.0;
    pub(crate) const BLOB_FORK_COPY_8X1MIB: f64 = 60.0;

    // stream-reconnect (EPYC 7763 observed: 25.4 / 14.8 ms)
    pub(crate) const STREAM_REPLAY_50K: f64 = 45.0;
    pub(crate) const STREAM_REDUCE_50K: f64 = 35.0;

    pub(crate) fn limit(expected_ms: f64) -> u64 {
        ci_time_budget(expected_ms)
    }
}

/// Metadata saved outside `storage_root/projects/` so an isolated worker process can measure
/// a pre-seeded corpus without inheriting seeder Peak RSS or caches.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CorpusFixtureManifest {
    pub(crate) session_count: usize,
    pub(crate) expected_needle_matches: usize,
    pub(crate) p50_session_id: String,
    pub(crate) p99_session_id: String,
}

impl CorpusFixtureManifest {
    pub(crate) fn path_in(fixture_root: &Path) -> PathBuf {
        fixture_root.join(CORPUS_MANIFEST_FILE)
    }

    pub(crate) fn storage_root_in(fixture_root: &Path) -> PathBuf {
        fixture_root.join("storage")
    }
}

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

struct TimingAccumulator {
    wall_samples: Vec<f64>,
    cpu_samples: Vec<f64>,
}

impl TimingAccumulator {
    fn with_capacity(count: usize) -> Self {
        Self {
            wall_samples: Vec::with_capacity(count),
            cpu_samples: Vec::with_capacity(count),
        }
    }

    fn record(&mut self, started: Instant, cpu_before: Option<f64>) {
        self.wall_samples
            .push(started.elapsed().as_secs_f64() * 1_000.0);
        if let (Some(before), Some(after)) = (cpu_before, process_cpu_ms()) {
            self.cpu_samples.push((after - before).max(0.0));
        }
    }

    fn finish(self, fallback_io_share: f64) -> TimingSample {
        build_timing_sample(&self.wall_samples, &self.cpu_samples, fallback_io_share)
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
    let mut samples = TimingAccumulator::with_capacity(count);
    for attempt in 0..count {
        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        run(attempt).await?;
        samples.record(started, cpu_before);
    }
    Ok(samples.finish(fallback_io_share))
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
    let mut samples = TimingAccumulator::with_capacity(count);
    for attempt in 0..count {
        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        run(attempt)?;
        samples.record(started, cpu_before);
    }
    Ok(samples.finish(fallback_io_share))
}

fn record_suite_peak_rss(recorder: &mut BenchRecorder, case: BenchmarkCase) {
    if let Some(rss_mb) = process_peak_rss_mb() {
        recorder.record_peak_memory(case, "peak_rss", rss_mb);
    }
}

fn storage_err(context: &str, error: astrcode_storage::StorageError) -> EvalError {
    EvalError::Other(format!("{context}: {error}"))
}

// ── Deterministic fixture builders ───────────────────────────────────────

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
            initial_system_prompt: PersistedSystemPrompt::new(
                astrcode_core::event::RenderedSystemPrompt::dynamic_only(BENCH_SYSTEM_PROMPT),
                None,
                SystemPromptSource::Native,
            ),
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
    let mut events = Vec::with_capacity(6 + tool_calls_per_turn * 2);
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

struct SyntheticSessionSeed<'a> {
    session_id: &'a SessionId,
    working_dir: &'a str,
    parent: Option<SessionId>,
    turns: usize,
    tools_per_turn: usize,
    tool_payload: &'a str,
    first_turn_tag: Option<&'a str>,
    sync: bool,
}

async fn seed_synthetic_session(
    repo: &FileSystemSessionRepository,
    seed: SyntheticSessionSeed<'_>,
) -> Result<(), EvalError> {
    repo.create_session(session_started_event(
        seed.session_id,
        seed.working_dir,
        seed.parent,
    ))
    .await
    .map_err(|e| storage_err("create synthetic session", e))?;

    let mut buffer = Vec::with_capacity(CORPUS_SEED_BATCH_EVENTS);
    for turn_idx in 0..seed.turns {
        let tag = (turn_idx == 0).then_some(seed.first_turn_tag).flatten();
        let turn_events = build_turn_events(
            seed.session_id,
            turn_idx,
            seed.tools_per_turn,
            seed.tool_payload,
            tag,
        );
        if buffer.len() + turn_events.len() > CORPUS_SEED_BATCH_EVENTS && !buffer.is_empty() {
            append_events_chunked(repo, std::mem::take(&mut buffer), CORPUS_SEED_BATCH_EVENTS)
                .await?;
        }
        if turn_events.len() >= CORPUS_SEED_BATCH_EVENTS {
            append_events_chunked(repo, turn_events, CORPUS_SEED_BATCH_EVENTS).await?;
        } else {
            buffer.extend(turn_events);
        }
    }
    if !buffer.is_empty() {
        append_events_chunked(repo, buffer, CORPUS_SEED_BATCH_EVENTS).await?;
    }

    if seed.sync {
        repo.sync_durable_events(seed.session_id)
            .await
            .map_err(|e| storage_err("sync synthetic session", e))?;
    }
    Ok(())
}

async fn append_events_chunked(
    repo: &FileSystemSessionRepository,
    events: Vec<DurableEvent>,
    chunk_size: usize,
) -> Result<(), EvalError> {
    let mut iter = events.into_iter();
    loop {
        let chunk: Vec<DurableEvent> = iter.by_ref().take(chunk_size.max(1)).collect();
        if chunk.is_empty() {
            break;
        }
        repo.append_events(chunk)
            .await
            .map_err(|e| storage_err("append chunked events", e))?;
    }
    Ok(())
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

/// Deterministic xorshift32 byte generator (mirrors DSH `historical-image` seeded payloads).
fn xorshift32_bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut state = if seed == 0 { 0x9e37_79b9 } else { seed };
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let remaining = len - out.len();
        let word = state.to_le_bytes();
        out.extend_from_slice(&word[..remaining.min(4)]);
    }
    out
}

fn sqlite_index_path(storage_root: &Path) -> PathBuf {
    storage_root
        .join("projects")
        .join(".astrcode-session-index.sqlite3")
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

pub(crate) async fn run_session_open(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const HEAVY_TURNS: usize = 200;
    const RETRY_TURNS: usize = 20;
    const FAILED_ATTEMPTS_PER_TURN: u32 = 100;

    let tempdir = tempfile::tempdir()?;
    let storage_root = tempdir.path().to_path_buf();

    let heavy_sid = SessionId::new("bench-open-heavy-200");
    let retry_sid = SessionId::new("bench-open-retry-heavy");
    {
        let repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
        let tool_payload = synthetic_text_payload(2_048, "open-heavy");

        seed_synthetic_session(
            &repo,
            SyntheticSessionSeed {
                session_id: &heavy_sid,
                working_dir: "/bench/open",
                parent: None,
                turns: HEAVY_TURNS,
                tools_per_turn: 1,
                tool_payload: &tool_payload,
                first_turn_tag: None,
                sync: true,
            },
        )
        .await?;

        repo.create_session(session_started_event(&retry_sid, "/bench/open", None))
            .await
            .map_err(|e| storage_err("create retry session", e))?;
        let mut retry_events =
            Vec::with_capacity(RETRY_TURNS * (FAILED_ATTEMPTS_PER_TURN as usize * 3 + 6));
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
            if model.stats.last_seq < (HEAVY_TURNS as u64) * 5
                || model.execution.phase != Phase::Idle
            {
                return Err(EvalError::Other(
                    "invariant failed: unexpected heavy replay state".into(),
                ));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_HEAVY_CASE,
        "cold_open_read_model",
        cold_open_heavy,
        Some(budgets::limit(budgets::OPEN_HEAVY_COLD)),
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
        Some(budgets::limit(budgets::OPEN_HEAVY_WARM)),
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
        Some(budgets::limit(budgets::OPEN_HEAVY_READ_ONLY)),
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
            if model.stats.last_seq < 5_000 || model.execution.phase != Phase::Idle {
                return Err(EvalError::Other(
                    "invariant failed: unexpected retry replay state".into(),
                ));
            }
            Ok(())
        }
    })
    .await?;
    recorder.record_timing(
        SESSION_OPEN_RETRY_CASE,
        "cold_open_read_model",
        cold_open_retry,
        Some(budgets::limit(budgets::OPEN_RETRY_COLD)),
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

/// Seed a deterministic multi-project corpus in bounded memory (chunked appends + periodic
/// repository rotation so the 64-entry hot cache never accumulates tail `SessionReadModel`s).
pub(crate) async fn seed_session_corpus(
    fixture_root: &Path,
    scale: BenchScale,
) -> Result<CorpusFixtureManifest, EvalError> {
    let session_count = match scale {
        BenchScale::Standard => 120usize,
        BenchScale::Full => 1_000usize,
    };
    let storage_root = CorpusFixtureManifest::storage_root_in(fixture_root);
    std::fs::create_dir_all(&storage_root)?;

    let mut session_ids = Vec::with_capacity(session_count);
    let mut expected_needle_matches = 0usize;
    let mut repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());

    for rank in 0..session_count {
        if rank > 0 && rank % CORPUS_SEED_REPO_ROTATE_SESSIONS == 0 {
            repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());
        }
        let shape = effective_corpus_shape(rank, session_count, scale);
        let sid = SessionId::new(format!("bench-corpus-{rank:04}"));
        let project = format!("/bench/corpus-project-{}", rank % CORPUS_PROJECT_COUNT);
        let has_needle = rank % 10 == 0;
        if has_needle {
            expected_needle_matches += 1;
        }
        let turns = shape.turns.max(1);
        let approx_events_per_turn = (shape.events / turns).max(5);
        let tools_per_turn = approx_events_per_turn.saturating_sub(5) / 2;
        let total_tool_calls = (turns * tools_per_turn).max(1);
        let payload_bytes = (shape.logical_bytes / total_tool_calls).clamp(128, 8_192);
        let payload = synthetic_text_payload(payload_bytes, "corpus");

        seed_synthetic_session(
            &repo,
            SyntheticSessionSeed {
                session_id: &sid,
                working_dir: &project,
                parent: None,
                turns,
                tools_per_turn,
                tool_payload: &payload,
                first_turn_tag: has_needle.then_some(CORPUS_NEEDLE),
                sync: false,
            },
        )
        .await?;
        session_ids.push(sid);
    }
    drop(repo);

    let manifest = CorpusFixtureManifest {
        session_count,
        expected_needle_matches,
        p50_session_id: session_ids[session_count / 2].to_string(),
        p99_session_id: session_ids[(session_count * 99 / 100).min(session_count - 1)].to_string(),
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| EvalError::Other(format!("serialize corpus manifest: {e}")))?;
    std::fs::write(CorpusFixtureManifest::path_in(fixture_root), manifest_json)?;
    Ok(manifest)
}

async fn measure_fork_prep(
    storage_root: &Path,
    sid: &SessionId,
    attempts: usize,
    label: &str,
) -> Result<TimingSample, EvalError> {
    measure_async(attempts, 0.30, |_| {
        let root = storage_root.to_path_buf();
        let sid = sid.clone();
        async move {
            let repo = FileSystemSessionRepository::with_storage_root(root);
            let model = repo
                .session_read_model(&sid)
                .await
                .map_err(|e| storage_err(&format!("fork {label} open"), e))?;
            let shared: Vec<SharedTranscriptMessage> = model
                .model_context
                .messages
                .iter()
                .map(|m| SharedTranscriptMessage {
                    message_id: m.message_id.clone(),
                    message: Arc::clone(&m.message),
                    origin: m.origin,
                })
                .collect();
            let snapshot = ContextSnapshot::from_shared_transcript(
                model.stats.last_seq,
                model.system_prompt.prompt.clone(),
                shared,
            );
            let fp = transcript_prefix_fingerprint(snapshot.system_prompt(), snapshot.messages())
                .map_err(|e| EvalError::Other(format!("{label} fingerprint: {e}")))?;
            if fp.is_empty() || snapshot.messages().is_empty() {
                return Err(EvalError::Other(format!(
                    "invariant failed: empty fork snapshot for {label}"
                )));
            }
            std::hint::black_box(fp);
            Ok(())
        }
    })
    .await
}

pub(crate) async fn run_session_corpus_on_fixture(
    recorder: &mut BenchRecorder,
    scale: BenchScale,
    fixture_root: &Path,
) -> Result<(), EvalError> {
    const WARM_ATTEMPTS: usize = 5;
    let cold_attempts = match scale {
        BenchScale::Standard => 3usize,
        BenchScale::Full => 1usize,
    };

    let manifest_raw = std::fs::read_to_string(CorpusFixtureManifest::path_in(fixture_root))?;
    let manifest: CorpusFixtureManifest = serde_json::from_str(&manifest_raw)
        .map_err(|e| EvalError::Other(format!("parse corpus manifest: {e}")))?;
    let storage_root = CorpusFixtureManifest::storage_root_in(fixture_root);
    let session_count = manifest.session_count;
    let list_case = corpus_list_case(scale);

    // 1. Cold catalog reconcile from JSONL with no pre-built SQLite index.
    let cold_budget_ms = match scale {
        BenchScale::Standard => budgets::limit(budgets::CORPUS_COLD_STANDARD),
        BenchScale::Full => budgets::limit(budgets::CORPUS_COLD_FULL),
    };
    let cold_reconcile = {
        let count = cold_attempts.max(1);
        let mut samples = TimingAccumulator::with_capacity(count);
        for _ in 0..count {
            remove_sqlite_index_files(&storage_root)?;
            let repo = FileSystemSessionRepository::with_storage_root(storage_root.clone());

            let cpu_before = process_cpu_ms();
            let started = Instant::now();
            let catalog = repo
                .query_session_catalog(&SessionQuery::default())
                .await
                .map_err(|e| storage_err("cold catalog reconcile", e))?;
            samples.record(started, cpu_before);

            if catalog.total_count != session_count
                || catalog.corrupt_log_count != 0
                || catalog.unsupported_log_count != 0
            {
                return Err(EvalError::Other(format!(
                    "invariant failed: cold catalog expected {session_count} clean sessions, got \
                     total={} corrupt={} unsupported={}",
                    catalog.total_count, catalog.corrupt_log_count, catalog.unsupported_log_count
                )));
            }
            let index_len = std::fs::metadata(sqlite_index_path(&storage_root))
                .map(|m| m.len())
                .unwrap_or(0);
            if index_len == 0 {
                return Err(EvalError::Other(
                    "invariant failed: SQLite session index not materialized on disk".into(),
                ));
            }
        }
        samples.finish(0.55)
    };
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
        Some(budgets::limit(budgets::CORPUS_STEADY)),
    );

    // 3. FTS5 full-text search across corpus.
    let fts_query = SessionQuery {
        text: Some(CORPUS_NEEDLE.to_owned()),
        limit: Some(50),
        ..SessionQuery::default()
    };
    let expected_matches = manifest.expected_needle_matches;
    let search_sample = measure_async(WARM_ATTEMPTS, 0.15, |_| {
        let repo = &warm_repo;
        let query = fts_query.clone();
        async move {
            let catalog = repo
                .query_session_catalog(&query)
                .await
                .map_err(|e| storage_err("fts5 query", e))?;
            if catalog.total_count != expected_matches {
                return Err(EvalError::Other(format!(
                    "expected {expected_matches} FTS5 matches, got {}",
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
        Some(budgets::limit(budgets::CORPUS_FTS5)),
    );
    drop(warm_repo);

    // 4. Cold fork prep at p50 and p99.
    let p50_sid = SessionId::new(manifest.p50_session_id);
    let p99_sid = SessionId::new(manifest.p99_session_id);
    let fork_p50 = measure_fork_prep(&storage_root, &p50_sid, WARM_ATTEMPTS, "p50").await?;
    recorder.record_timing(
        CORPUS_FORK_CASE,
        "replay_and_snapshot_p50",
        fork_p50,
        Some(budgets::limit(budgets::CORPUS_FORK_P50)),
    );

    let fork_p99_budget = match scale {
        BenchScale::Standard => budgets::limit(budgets::CORPUS_FORK_P99_STANDARD),
        BenchScale::Full => budgets::limit(budgets::CORPUS_FORK_P99_FULL),
    };
    let fork_p99 = measure_fork_prep(&storage_root, &p99_sid, WARM_ATTEMPTS, "p99").await?;
    recorder.record_timing(
        CORPUS_FORK_CASE,
        "replay_and_snapshot_p99",
        fork_p99,
        Some(fork_p99_budget),
    );

    record_suite_peak_rss(recorder, list_case);
    Ok(())
}

pub(crate) async fn run_session_corpus(
    recorder: &mut BenchRecorder,
    scale: BenchScale,
) -> Result<(), EvalError> {
    let tempdir = tempfile::tempdir()?;
    seed_session_corpus(tempdir.path(), scale).await?;
    run_session_corpus_on_fixture(recorder, scale, tempdir.path()).await
}

// ── Suite 3: agent-continuation ──────────────────────────────────────────

const AGENT_REQUEST_HISTORY_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/request-history",
    measures: "Prepare 40 provider requests over an 800-turn x 4-tool x 2 KiB transcript (5,600 \
               messages) with zero-copy Arc sharing gate.",
    affects: "Per-step CPU overhead assembling LLM context on long coding sessions.",
};

const AGENT_LIVE_CONTINUATION_CASE: BenchmarkCase = BenchmarkCase {
    id: "agent-continuation/tool-heavy-live",
    measures: "Cold-open an 800-turn x 4-tool x 2 KiB session from disk and run 20 live \
               continuation turns x 8 parallel tool calls (160 tool executions) through Session + \
               TurnLoop + FileSystemSessionRepository.",
    affects: "End-to-end local harness overhead resuming and continuing a long coding session \
              under heavy tool calling.",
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
    request_count: AtomicUsize,
    min_request_messages: AtomicUsize,
}

impl BenchContinuationLlm {
    fn new(tools_per_turn: usize) -> Self {
        Self {
            tools_per_turn,
            turn_counter: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
            min_request_messages: AtomicUsize::new(usize::MAX),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for BenchContinuationLlm {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        self.request_count.fetch_add(1, Ordering::Relaxed);
        self.min_request_messages
            .fetch_min(request.messages.len(), Ordering::Relaxed);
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
            max_input_tokens: 16_000_000,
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
            context_limit: 16_000_000,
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
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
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
            message_id: None,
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
            message_id: None,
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
                message_id: None,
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
            message_id: None,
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

pub(crate) async fn run_agent_continuation(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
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

    // 1. Request preparation over 800-turn x 4-tool history across 40 rounds + zero-copy Arc gate.
    let shared_history = build_historical_shared_transcript(
        HISTORY_TURNS,
        TOOLS_PER_HISTORICAL_TURN,
        TOOL_RESULT_CHARS,
    );
    let request_prep = measure_sync(3, 0.0, |attempt| {
        for round in 0..REQUEST_TURNS {
            let snapshot = ContextSnapshot::from_shared_transcript(
                round as u64,
                astrcode_core::event::RenderedSystemPrompt::dynamic_only(BENCH_SYSTEM_PROMPT),
                shared_history.clone(),
            );
            let request = snapshot.own_request_messages();
            let tokens = snapshot.estimate_own_input_tokens(1_200, 200_000);
            let compactable = can_compact_messages(snapshot.messages(), Some(2));
            if !compactable || tokens == 0 || request.len() <= shared_history.len() {
                return Err(EvalError::Other(
                    "invalid request preparation output".into(),
                ));
            }
            // Deterministic zero-copy invariant: verify every historical message reuses the
            // exact `Arc<LlmMessage>` allocation without deep cloning.
            if attempt == 0 && round == 0 {
                let tail_offset = request.len() - shared_history.len();
                let all_shared = shared_history
                    .iter()
                    .zip(&request[tail_offset..])
                    .all(|(orig, req)| Arc::ptr_eq(&orig.message, req));
                if !all_shared {
                    return Err(EvalError::Other(
                        "invariant failed: request_messages deep-cloned shared transcript".into(),
                    ));
                }
            }
            std::hint::black_box((request.len(), tokens));
        }
        Ok(())
    })?;
    recorder.record_timing(
        AGENT_REQUEST_HISTORY_CASE,
        "prepare_40_turns",
        request_prep,
        Some(budgets::limit(budgets::AGENT_REQUEST_PREP)),
    );

    // 2. Cold-open an 800-turn x 4-tool x 2 KiB session and run 20 live continuation turns x 8
    //    parallel tools through real Session + TurnLoop + Storage (1:1 parity with DSH
    //    `benchmarks/agent-continuation` tool-heavy-live).
    const LIVE_ATTEMPTS: usize = 3;
    let live_workspace = tempfile::tempdir()?;
    let live_working_dir = live_workspace.path().to_string_lossy().into_owned();
    let live_seed_dir = tempfile::tempdir()?;
    let live_sid = SessionId::new("bench-live-cont-800");
    {
        let repo =
            FileSystemSessionRepository::with_storage_root(live_seed_dir.path().to_path_buf());
        let tool_payload = synthetic_text_payload(TOOL_RESULT_CHARS, "live-hist-tool");
        seed_synthetic_session(
            &repo,
            SyntheticSessionSeed {
                session_id: &live_sid,
                working_dir: &live_working_dir,
                parent: None,
                turns: HISTORY_TURNS,
                tools_per_turn: TOOLS_PER_HISTORICAL_TURN,
                tool_payload: &tool_payload,
                first_turn_tag: None,
                sync: true,
            },
        )
        .await?;
    }
    let mut live_attempt_dirs = Vec::with_capacity(LIVE_ATTEMPTS);
    for _ in 0..LIVE_ATTEMPTS {
        let attempt_dir = tempfile::tempdir()?;
        crate::setup::copy_dir_recursive(live_seed_dir.path(), attempt_dir.path())?;
        remove_sqlite_index_files(attempt_dir.path())?;
        live_attempt_dirs.push(attempt_dir);
    }
    drop(live_seed_dir);

    let min_historical_messages = HISTORY_TURNS * (2 + TOOLS_PER_HISTORICAL_TURN);
    let live_sample = measure_async(LIVE_ATTEMPTS, 0.20, |attempt| {
        let attempt_root = live_attempt_dirs[attempt].path().to_path_buf();
        let session_id = live_sid.clone();
        async move {
            let store: Arc<dyn SessionStore> =
                Arc::new(FileSystemSessionRepository::with_storage_root(attempt_root));
            let runtime = Arc::new(SessionRuntimeState::new(session_id, Arc::clone(&store)));
            let llm = Arc::new(BenchContinuationLlm::new(TOOLS_PER_LIVE_TURN));
            let llm_provider: Arc<dyn LlmProvider> = Arc::clone(&llm) as Arc<dyn LlmProvider>;
            let tool_catalog: Arc<dyn ToolCatalogProvider> = Arc::new(BenchToolCatalog {
                tools: vec![Arc::new(BenchEchoTool)],
            });
            let noop = Arc::new(NoopRuntimePorts);
            let services = Arc::new(SessionRuntimeServices::new(
                llm_provider,
                bench_effective_config(TOOLS_PER_LIVE_TURN),
                SessionExtensionPorts::from_immutable_ports(
                    tool_catalog,
                    noop.clone(),
                    noop.clone(),
                    noop,
                ),
            ));
            let session = Session::open(runtime, services)
                .await
                .map_err(|e| EvalError::Other(format!("cold-open live bench session: {e}")))?;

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
            let expected_min_messages =
                min_historical_messages + CONTINUATION_TURNS * (2 + TOOLS_PER_LIVE_TURN);
            let requests = llm.request_count.load(Ordering::Relaxed);
            let min_req_msgs = llm.min_request_messages.load(Ordering::Relaxed);
            if model.model_context.messages.len() < expected_min_messages
                || requests != CONTINUATION_TURNS * 2
                || min_req_msgs < min_historical_messages
            {
                return Err(EvalError::Other(format!(
                    "invariant failed: live 800-turn continuation mismatch (messages={}, \
                     expected>={expected_min_messages}, llm_calls={requests}, \
                     min_req_msgs={min_req_msgs})",
                    model.model_context.messages.len()
                )));
            }
            Ok(())
        }
    })
    .await?;
    drop(live_attempt_dirs);
    drop(live_workspace);
    recorder.record_timing(
        AGENT_LIVE_CONTINUATION_CASE,
        "continue_20_turns",
        live_sample,
        Some(budgets::limit(budgets::AGENT_LIVE_20_TURNS)),
    );

    // 3. Single-turn 800-step deterministic compaction split + structural boundary invariant.
    let autonomous_messages = build_single_turn_autonomous_messages(SINGLE_TURN_STEPS);
    let bench_prompt =
        astrcode_core::event::RenderedSystemPrompt::dynamic_only(BENCH_SYSTEM_PROMPT);
    let autonomous_snapshot = ContextSnapshot::new(
        SINGLE_TURN_STEPS as u64,
        bench_prompt.clone(),
        autonomous_messages.clone(),
    );
    let compact_sample = measure_sync(5, 0.0, |_| {
        let exec = compact_messages_deterministic(
            &autonomous_messages,
            Some(&bench_prompt),
            &CompactSummaryRenderOptions::default(),
            Some(2),
        )
        .map_err(|reason| EvalError::Other(format!("single-turn compact skipped: {reason:?}")))?;
        let retained = autonomous_snapshot
            .retained_transcript_messages(&exec.result.retained_messages)
            .ok_or_else(|| EvalError::Other("retained tail mismatch".into()))?;
        let leading_orphan_tool = retained
            .first()
            .is_some_and(|entry| entry.message.role == LlmRole::Tool);
        if exec.result.messages_removed < 790 || retained.is_empty() || leading_orphan_tool {
            return Err(EvalError::Other(format!(
                "invariant failed: invalid single-turn compact split (removed={}, retained={}, \
                 orphan_tool={leading_orphan_tool})",
                exec.result.messages_removed,
                retained.len()
            )));
        }
        std::hint::black_box((exec.result.messages_removed, retained.len()));
        Ok(())
    })?;
    recorder.record_timing(
        AGENT_SINGLE_TURN_COMPACT_CASE,
        "compact_800_step_split",
        compact_sample,
        Some(budgets::limit(budgets::AGENT_SINGLE_TURN_COMPACT)),
    );

    // 4. Nested subagent child catalog discovery (1 parent + 16 children x 80 turns).
    let child_tempdir = tempfile::tempdir()?;
    let child_root = child_tempdir.path().to_path_buf();
    let parent_sid = SessionId::new("bench-agent-parent");
    {
        let repo = FileSystemSessionRepository::with_storage_root(child_root.clone());
        let payload = synthetic_text_payload(512, "child");
        seed_synthetic_session(
            &repo,
            SyntheticSessionSeed {
                session_id: &parent_sid,
                working_dir: "/bench/agent",
                parent: None,
                turns: 1,
                tools_per_turn: 1,
                tool_payload: &payload,
                first_turn_tag: None,
                sync: false,
            },
        )
        .await?;
        for child_idx in 0..CHILDREN {
            let child_sid = SessionId::new(format!("bench-agent-child-{child_idx:02}"));
            seed_synthetic_session(
                &repo,
                SyntheticSessionSeed {
                    session_id: &child_sid,
                    working_dir: "/bench/agent",
                    parent: Some(parent_sid.clone()),
                    turns: CHILD_HISTORY_TURNS,
                    tools_per_turn: 1,
                    tool_payload: &payload,
                    first_turn_tag: None,
                    sync: false,
                },
            )
            .await?;
        }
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
        Some(budgets::limit(budgets::AGENT_CHILD_CATALOG)),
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

async fn measure_artifact_spill(
    repo: &FileSystemSessionRepository,
    sid: &SessionId,
    tag: &str,
    payload: &str,
    attempts: usize,
) -> Result<(TimingSample, String), EvalError> {
    let count = attempts.max(1);
    let mut last_artifact_id = String::new();
    let mut samples = TimingAccumulator::with_capacity(count);
    for attempt in 0..count {
        let input = ToolResultArtifactInput {
            call_id: format!("{tag}_{attempt}"),
            tool_name: "shell".to_owned(),
            content: payload.to_owned(),
        };
        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        let written = repo
            .write_tool_result_artifact(sid, input)
            .await
            .map_err(|e| storage_err(&format!("write {tag} artifact"), e))?;
        let mut slice_lengths = [0usize; 3];
        for (slot, offset) in slice_lengths.iter_mut().zip([
            0,
            written.bytes / 2,
            written.bytes.saturating_sub(HOST_TOOL_RESULT_MAX_BYTES),
        ]) {
            let slice = repo
                .read_tool_result_artifact(
                    sid,
                    &written.artifact_id,
                    offset,
                    HOST_TOOL_RESULT_MAX_BYTES,
                )
                .await
                .map_err(|e| storage_err(&format!("read {tag} slice"), e))?;
            *slot = slice.content.len();
        }
        samples.record(started, cpu_before);
        for slice_len in slice_lengths {
            if slice_len == 0 || slice_len > HOST_TOOL_RESULT_MAX_BYTES {
                return Err(EvalError::Other(format!(
                    "invariant failed: {tag} slice length {slice_len}"
                )));
            }
        }
        last_artifact_id = written.artifact_id;
    }
    Ok((samples.finish(0.30), last_artifact_id))
}

pub(crate) async fn run_terminal_io(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const ONE_MIB: usize = 1_048_576;
    const FIVE_MIB: usize = 5 * ONE_MIB;
    // Guards against quadratic O(N^2) rescanning as payload grows 5x (DSH MAX_CAPACITY_RATIO
    // pattern).
    const MAX_5X_SCALING_RATIO: f64 = 10.0;

    let tempdir = tempfile::tempdir()?;
    let repo = FileSystemSessionRepository::with_storage_root(tempdir.path().to_path_buf());
    let sid = SessionId::new("bench-terminal-io");
    repo.create_session(session_started_event(&sid, "/bench/terminal", None))
        .await
        .map_err(|e| storage_err("create terminal-io session", e))?;

    let payload_1mib = synthetic_terminal_output(ONE_MIB);
    let (sample_1mib, _) =
        measure_artifact_spill(&repo, &sid, "term_1m", &payload_1mib, ATTEMPTS).await?;
    recorder.record_timing(
        TERMINAL_IO_1MIB_CASE,
        "write_and_slice",
        sample_1mib,
        Some(budgets::limit(budgets::TERMINAL_SPILL_1MIB)),
    );

    let payload_5mib = synthetic_terminal_output(FIVE_MIB);
    let (sample_5mib, artifact_5m_id) =
        measure_artifact_spill(&repo, &sid, "term_5m", &payload_5mib, ATTEMPTS).await?;
    recorder.record_timing(
        TERMINAL_IO_5MIB_CASE,
        "write_and_slice",
        sample_5mib,
        Some(budgets::limit(budgets::TERMINAL_SPILL_5MIB)),
    );

    // Deterministic invariant 1: 5 MiB repetitive log must compress at least 4x via zstd on disk.
    if !artifact_5m_id.ends_with(".zst") {
        return Err(EvalError::Other(format!(
            "invariant failed: expected 5 MiB artifact to use zstd (.zst), got `{artifact_5m_id}`"
        )));
    }
    let session_dir = repo
        .session_store_dir(&sid)
        .await
        .map_err(|e| storage_err("resolve terminal-io session dir", e))?
        .ok_or_else(|| EvalError::Other("terminal-io session dir missing".into()))?;
    let zstd_path = session_dir.join("tool-results").join(&artifact_5m_id);
    let compressed_bytes = std::fs::metadata(&zstd_path)
        .map_err(|e| {
            EvalError::Other(format!(
                "stat compressed artifact {}: {e}",
                zstd_path.display()
            ))
        })?
        .len();
    if compressed_bytes == 0 || compressed_bytes >= (FIVE_MIB as u64) / 4 {
        return Err(EvalError::Other(format!(
            "invariant failed: expected 5 MiB zstd artifact < {} bytes, got {compressed_bytes}",
            FIVE_MIB / 4
        )));
    }

    // Deterministic invariant 2: 5 MiB must scale sub-quadratically relative to 1 MiB.
    if sample_1mib.ms() >= 1.0 {
        let ratio = sample_5mib.ms() / sample_1mib.ms();
        if ratio > MAX_5X_SCALING_RATIO {
            return Err(EvalError::Other(format!(
                "invariant failed: 5 MiB / 1 MiB scaling ratio {ratio:.2}x exceeded \
                 {MAX_5X_SCALING_RATIO:.1}x"
            )));
        }
    }

    record_suite_peak_rss(recorder, TERMINAL_IO_5MIB_CASE);
    Ok(())
}

// ── Suite 5: blob-io (DSH historical-image counterpart) ──────────────────

const BLOB_IO_1MIB_CASE: BenchmarkCase = BenchmarkCase {
    id: "blob-io/attachment-1mib",
    measures: "Write, deduplicate, and SHA-256-verified read of a 1 MiB binary attachment in \
               <session>/blobs/.",
    affects: "Attaching and rehydrating historical images or binary files in a session.",
};

const BLOB_IO_4MIB_CASE: BenchmarkCase = BenchmarkCase {
    id: "blob-io/attachment-4mib",
    measures: "Write, deduplicate, and SHA-256-verified read of a 4 MiB binary attachment in \
               <session>/blobs/.",
    affects: "Latency when sessions carry high-resolution screenshots or large binary attachments.",
};

const BLOB_IO_FORK_COPY_CASE: BenchmarkCase = BenchmarkCase {
    id: "blob-io/fork-copy-8x1mib",
    measures: "Copy 8 distinct 1 MiB session blobs from source to forked session with digest \
               verification.",
    affects: "Forking sessions that contain multiple externalized attachments.",
};

async fn measure_blob_roundtrip(
    repo: &FileSystemSessionRepository,
    sid: &SessionId,
    seed_base: u32,
    byte_len: usize,
    attempts: usize,
) -> Result<TimingSample, EvalError> {
    let count = attempts.max(1);
    let mut samples = TimingAccumulator::with_capacity(count);
    for attempt in 0..count {
        // Generate a unique payload and pre-allocate both owned inputs outside the timer so every
        // attempt times a real first write, a dedup hit, and a SHA-256-verified read without
        // charging payload cloning or verification comparison to blob I/O.
        let payload = xorshift32_bytes(seed_base.wrapping_add(attempt as u32), byte_len);
        let first_input = payload.clone();
        let dedup_input = payload.clone();

        let cpu_before = process_cpu_ms();
        let started = Instant::now();
        let first = repo
            .write_session_blob(sid, first_input)
            .await
            .map_err(|e| storage_err("write session blob", e))?;
        let dedup = repo
            .write_session_blob(sid, dedup_input)
            .await
            .map_err(|e| storage_err("dedup write session blob", e))?;
        let read_back = repo
            .read_session_blob(sid, &first.blob_id)
            .await
            .map_err(|e| storage_err("read session blob", e))?;
        samples.record(started, cpu_before);

        if first.blob_id != dedup.blob_id || first.byte_len != byte_len as u64 {
            return Err(EvalError::Other(
                "invariant failed: content-addressed blob deduplication mismatch".into(),
            ));
        }
        if read_back != payload {
            return Err(EvalError::Other(
                "invariant failed: session blob round-trip payload mismatch".into(),
            ));
        }
    }
    Ok(samples.finish(0.35))
}

pub(crate) async fn run_blob_io(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const ONE_MIB: usize = 1_048_576;
    const FOUR_MIB: usize = 4 * ONE_MIB;
    const FORK_BLOBS: usize = 8;

    let tempdir = tempfile::tempdir()?;
    let repo = FileSystemSessionRepository::with_storage_root(tempdir.path().to_path_buf());
    let source_sid = SessionId::new("bench-blob-source");
    repo.create_session(session_started_event(&source_sid, "/bench/blobs", None))
        .await
        .map_err(|e| storage_err("create blob source session", e))?;

    let sample_1mib =
        measure_blob_roundtrip(&repo, &source_sid, 0x1111_2222, ONE_MIB, ATTEMPTS).await?;
    recorder.record_timing(
        BLOB_IO_1MIB_CASE,
        "write_dedup_read",
        sample_1mib,
        Some(budgets::limit(budgets::BLOB_ROUNDTRIP_1MIB)),
    );

    let sample_4mib =
        measure_blob_roundtrip(&repo, &source_sid, 0x3333_4444, FOUR_MIB, ATTEMPTS).await?;
    recorder.record_timing(
        BLOB_IO_4MIB_CASE,
        "write_dedup_read",
        sample_4mib,
        Some(budgets::limit(budgets::BLOB_ROUNDTRIP_4MIB)),
    );

    let mut fork_blob_ids = Vec::with_capacity(FORK_BLOBS);
    for idx in 0..FORK_BLOBS {
        let payload = xorshift32_bytes(0x5000 + idx as u32, ONE_MIB);
        let blob_ref = repo
            .write_session_blob(&source_sid, payload)
            .await
            .map_err(|e| storage_err("seed fork blob", e))?;
        fork_blob_ids.push(blob_ref.blob_id);
    }

    let fork_copy_sample = {
        const FORK_ATTEMPTS: usize = 3;
        let mut samples = TimingAccumulator::with_capacity(FORK_ATTEMPTS);
        for attempt in 0..FORK_ATTEMPTS {
            let target_sid = SessionId::new(format!("bench-blob-fork-{attempt}"));
            repo.create_session(session_started_event(&target_sid, "/bench/blobs", None))
                .await
                .map_err(|e| storage_err("create blob fork target", e))?;

            let cpu_before = process_cpu_ms();
            let started = Instant::now();
            repo.copy_session_blobs(&source_sid, &target_sid, &fork_blob_ids)
                .await
                .map_err(|e| storage_err("copy session blobs", e))?;
            samples.record(started, cpu_before);

            let verified = repo
                .read_session_blob(&target_sid, &fork_blob_ids[FORK_BLOBS - 1])
                .await
                .map_err(|e| storage_err("verify copied blob", e))?;
            if verified.len() != ONE_MIB {
                return Err(EvalError::Other(
                    "invariant failed: copied blob length mismatch".into(),
                ));
            }
        }
        samples.finish(0.45)
    };
    recorder.record_timing(
        BLOB_IO_FORK_COPY_CASE,
        "copy_session_blobs",
        fork_copy_sample,
        Some(budgets::limit(budgets::BLOB_FORK_COPY_8X1MIB)),
    );

    record_suite_peak_rss(recorder, BLOB_IO_FORK_COPY_CASE);
    Ok(())
}

// ── Suite 6: stream-reconnect (DSH active-stream-reconnect counterpart) ──

const STREAM_REPLAY_50K_CASE: BenchmarkCase = BenchmarkCase {
    id: "stream-reconnect/replay-50k",
    measures: "Batch replay 50,000 dense durable events into a SessionReadModel.",
    affects: "Catch-up latency when reconnecting to or hydrating a very long active session.",
};

const STREAM_REDUCE_50K_CASE: BenchmarkCase = BenchmarkCase {
    id: "stream-reconnect/incremental-50k",
    measures: "Incrementally reduce 50,000 events through SessionReadModelProjection + \
               SessionSummaryProjection with full-replay equivalence gate.",
    affects: "Per-event state fold overhead during bursty streaming catch-up.",
};

fn build_stored_event_burst(session_id: &SessionId, target_events: usize) -> Vec<StoredEvent> {
    let mut stored = Vec::with_capacity(target_events);
    let mut seq = 0u64;
    stored.push(StoredEvent::new(
        seq,
        session_started_event(session_id, "/bench/stream", None),
    ));
    seq += 1;

    let payload = "tool output line: ok verified invariant";
    let mut turn_idx = 0usize;
    while stored.len() < target_events {
        let batch = build_turn_events(session_id, turn_idx, 2, payload, None);
        if stored.len() + batch.len() > target_events {
            // Fill remaining slots with complete standalone user messages so the stream stays
            // structurally valid and ends in `Phase::Idle`.
            while stored.len() < target_events {
                stored.push(StoredEvent::new(
                    seq,
                    DurableEvent::session(
                        session_id.clone(),
                        DurableEventPayload::ErrorOccurred {
                            code: -32000,
                            message: format!("reconnect notice {seq}"),
                            recoverable: true,
                        },
                    ),
                ));
                seq += 1;
            }
            break;
        }
        for event in batch {
            stored.push(StoredEvent::new(seq, event));
            seq += 1;
        }
        turn_idx += 1;
    }
    stored
}

pub(crate) async fn run_stream_reconnect(recorder: &mut BenchRecorder) -> Result<(), EvalError> {
    const ATTEMPTS: usize = 5;
    const BURST_EVENTS: usize = 50_000;

    let sid = SessionId::new("bench-stream-reconnect-50k");
    let events = build_stored_event_burst(&sid, BURST_EVENTS);
    let expected_last_seq = (BURST_EVENTS - 1) as u64;

    let batch_reference = replay(sid.clone(), &events)
        .map_err(|e| EvalError::Other(format!("reference 50k replay: {e}")))?;

    let batch_sample = measure_sync(ATTEMPTS, 0.0, |_| {
        let model = replay(sid.clone(), &events)
            .map_err(|e| EvalError::Other(format!("50k batch replay: {e}")))?;
        if model.stats.last_seq != expected_last_seq {
            return Err(EvalError::Other(format!(
                "invariant failed: expected last_seq {expected_last_seq}, got {}",
                model.stats.last_seq
            )));
        }
        std::hint::black_box(model.model_context.messages.len());
        Ok(())
    })?;
    recorder.record_timing(
        STREAM_REPLAY_50K_CASE,
        "full_replay",
        batch_sample,
        Some(budgets::limit(budgets::STREAM_REPLAY_50K)),
    );

    let incremental_sample = measure_sync(ATTEMPTS, 0.0, |_| {
        let mut projection = SessionReadModelProjection::new(sid.clone());
        let mut summary_proj = SessionSummaryProjection::new(sid.clone());
        for event in &events {
            projection
                .apply(event)
                .map_err(|e| EvalError::Other(format!("incremental read model apply: {e}")))?;
            summary_proj
                .apply(event)
                .map_err(|e| EvalError::Other(format!("incremental summary apply: {e}")))?;
        }
        let model = projection
            .into_model()
            .map_err(|e| EvalError::Other(format!("finalize read model: {e}")))?;
        let summary = summary_proj
            .into_summary()
            .map_err(|e| EvalError::Other(format!("finalize summary: {e}")))?;
        if model.stats.last_seq != batch_reference.stats.last_seq
            || model.model_context.messages.len() != batch_reference.model_context.messages.len()
            || model.execution.phase != batch_reference.execution.phase
            || summary.session_id != sid
            || summary.latest_cursor != expected_last_seq.to_string()
        {
            return Err(EvalError::Other(
                "invariant failed: incremental projection diverged from batch replay".into(),
            ));
        }
        std::hint::black_box((model.stats.last_seq, summary.latest_cursor.len()));
        Ok(())
    })?;
    recorder.record_timing(
        STREAM_REDUCE_50K_CASE,
        "reduce_stream",
        incremental_sample,
        Some(budgets::limit(budgets::STREAM_REDUCE_50K)),
    );

    record_suite_peak_rss(recorder, STREAM_REDUCE_50K_CASE);
    Ok(())
}
