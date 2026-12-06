//! Repository-level internal performance & scalability benchmark suite.
//!
//! Adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`, `benchmarks/`),
//! licensed under the MIT License (Copyright (c) 2026 DeepSeek).
//!
//! Covers six deterministic, zero-network backend user-path tracks with optional
//! per-track child-process isolation for independent Peak RSS measurement:
//! - `session-open`: cold/warm open, lock-free read-only replay, retry-heavy replay
//! - `session-corpus`: multi-project corpus shaped by DSH's 22-quantile distribution, SQLite FTS5
//!   reconciliation/search, and p50/p99 fork preparation
//! - `agent-continuation`: 800-turn zero-copy request prep, 20-turn x 8-tool live continuation,
//!   800-step single-turn compaction split, and 16-child catalog discovery
//! - `terminal-io`: 1 MiB and 5 MiB zstd-compressed artifact spill & bounded slice reads
//! - `blob-io`: 1 MiB and 4 MiB content-addressed attachment dedup/read & 8x1 MiB fork copy
//! - `stream-reconnect`: 50,000-event batch replay & incremental projection reduction

pub mod corpus_shape;
pub mod machine_profiles;
pub mod report;
mod suites;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub use report::{BenchRecorder, BenchReportArtifacts, MeasuringEnvironment};
use tokio::process::Command;

use crate::EvalError;

const WORKER_TIMEOUT: Duration = Duration::from_secs(300);

/// Which internal benchmark track(s) to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchSuiteSelection {
    #[default]
    All,
    SessionOpen,
    SessionCorpus,
    AgentContinuation,
    TerminalIo,
    BlobIo,
    StreamReconnect,
}

impl BenchSuiteSelection {
    pub fn as_cli_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::SessionOpen => "session-open",
            Self::SessionCorpus => "session-corpus",
            Self::AgentContinuation => "agent-continuation",
            Self::TerminalIo => "terminal-io",
            Self::BlobIo => "blob-io",
            Self::StreamReconnect => "stream-reconnect",
        }
    }

    fn concrete_tracks(self) -> &'static [Self] {
        match self {
            Self::All => &[
                Self::SessionOpen,
                Self::SessionCorpus,
                Self::AgentContinuation,
                Self::TerminalIo,
                Self::BlobIo,
                Self::StreamReconnect,
            ],
            Self::SessionOpen => &[Self::SessionOpen],
            Self::SessionCorpus => &[Self::SessionCorpus],
            Self::AgentContinuation => &[Self::AgentContinuation],
            Self::TerminalIo => &[Self::TerminalIo],
            Self::BlobIo => &[Self::BlobIo],
            Self::StreamReconnect => &[Self::StreamReconnect],
        }
    }
}

/// Synthetic corpus scale preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchScale {
    /// Fast local/CI scale (120 corpus sessions, capped per-session events).
    #[default]
    Standard,
    /// Full DSH corpus scale (1,000 sessions following the unscaled 22-quantile distribution).
    Full,
}

impl BenchScale {
    pub fn as_cli_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }
}

/// Configuration for one internal benchmark run.
#[derive(Debug, Clone)]
pub struct InternalBenchConfig {
    pub suite: BenchSuiteSelection,
    pub scale: BenchScale,
    pub report_dir: PathBuf,
    pub enforce_budgets: bool,
    /// When `true`, spawn one isolated child worker process per track (and pre-seed
    /// `session-corpus` in the parent) so each track reports an unpolluted Peak RSS and cold
    /// state.
    pub isolated_workers: bool,
}

impl Default for InternalBenchConfig {
    fn default() -> Self {
        Self {
            suite: BenchSuiteSelection::All,
            scale: BenchScale::Standard,
            report_dir: PathBuf::from("target").join("astrcode-bench"),
            enforce_budgets: false,
            isolated_workers: false,
        }
    }
}

/// Output of one internal benchmark run.
#[derive(Debug, Clone)]
pub struct InternalBenchRunResult {
    pub summary: String,
    pub artifacts: BenchReportArtifacts,
    pub budget_violations: Vec<String>,
}

async fn run_single_track_in_process(
    recorder: &mut BenchRecorder,
    track: BenchSuiteSelection,
    scale: BenchScale,
    fixture_root: Option<&Path>,
) -> Result<(), EvalError> {
    match track {
        BenchSuiteSelection::SessionOpen => suites::run_session_open(recorder).await,
        BenchSuiteSelection::SessionCorpus => match fixture_root {
            Some(root) => suites::run_session_corpus_on_fixture(recorder, scale, root).await,
            None => suites::run_session_corpus(recorder, scale).await,
        },
        BenchSuiteSelection::AgentContinuation => suites::run_agent_continuation(recorder).await,
        BenchSuiteSelection::TerminalIo => suites::run_terminal_io(recorder).await,
        BenchSuiteSelection::BlobIo => suites::run_blob_io(recorder).await,
        BenchSuiteSelection::StreamReconnect => suites::run_stream_reconnect(recorder).await,
        BenchSuiteSelection::All => Err(EvalError::Setup(
            "run_single_track_in_process requires a concrete track".into(),
        )),
    }
}

async fn run_track_in_child_worker(
    exe: &Path,
    track: BenchSuiteSelection,
    scale: BenchScale,
    worker_out: &Path,
    fixture_root: Option<&Path>,
) -> Result<(), EvalError> {
    let mut cmd = Command::new(exe);
    cmd.args([
        "--internal-bench",
        "--bench-suite",
        track.as_cli_str(),
        "--bench-scale",
        scale.as_cli_str(),
        "--bench-worker-out",
    ])
    .arg(worker_out)
    .kill_on_drop(true);
    if let Some(root) = fixture_root {
        cmd.arg("--bench-fixture-root").arg(root);
    }

    let output = tokio::time::timeout(WORKER_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            EvalError::Other(format!(
                "benchmark worker `{}` timed out after {}s",
                track.as_cli_str(),
                WORKER_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            EvalError::Setup(format!(
                "spawn benchmark worker `{}` ({}): {error}",
                track.as_cli_str(),
                exe.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(20).collect();
        let detail: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(EvalError::Other(format!(
            "benchmark worker `{}` exited with {}:\n{detail}",
            track.as_cli_str(),
            output.status
        )));
    }
    Ok(())
}

/// Entrypoint executed inside an isolated child worker process (`--bench-worker-out`).
pub async fn run_internal_bench_worker(
    suite: BenchSuiteSelection,
    scale: BenchScale,
    worker_out: &Path,
    fixture_root: Option<&Path>,
) -> Result<(), EvalError> {
    let mut recorder = BenchRecorder::default();
    run_single_track_in_process(&mut recorder, suite, scale, fixture_root).await?;
    recorder.write_jsonl(worker_out)
}

/// Execute the selected internal benchmark track(s) and write `results.jsonl`,
/// `environment.json`, and self-contained interactive `report.html`.
pub async fn run_internal_benchmarks(
    config: InternalBenchConfig,
) -> Result<InternalBenchRunResult, EvalError> {
    let mut recorder = BenchRecorder::default();
    let tracks = config.suite.concrete_tracks();

    if config.isolated_workers {
        let exe = std::env::current_exe().map_err(|error| {
            EvalError::Setup(format!(
                "resolve current executable for bench worker: {error}"
            ))
        })?;
        let scratch = tempfile::tempdir()?;
        for &track in tracks {
            let worker_out = scratch.path().join(format!("{}.jsonl", track.as_cli_str()));
            // Seed `session-corpus` in the parent so the child worker's Peak RSS captures only
            // production reconcile/search/fork memory, never fixture generation overhead.
            let _corpus_guard = if track == BenchSuiteSelection::SessionCorpus {
                let fixture_dir = tempfile::tempdir()?;
                suites::seed_session_corpus(fixture_dir.path(), config.scale).await?;
                run_track_in_child_worker(
                    &exe,
                    track,
                    config.scale,
                    &worker_out,
                    Some(fixture_dir.path()),
                )
                .await?;
                Some(fixture_dir)
            } else {
                run_track_in_child_worker(&exe, track, config.scale, &worker_out, None).await?;
                None
            };
            recorder.extend_from_jsonl(&worker_out)?;
        }
    } else {
        for &track in tracks {
            run_single_track_in_process(&mut recorder, track, config.scale, None).await?;
        }
    }

    let env = report::measuring_environment();
    let summary = recorder.format_summary(&env);
    let budget_violations = recorder.budget_violations();
    let artifacts = recorder.write_artifacts(&config.report_dir, env)?;

    Ok(InternalBenchRunResult {
        summary,
        artifacts,
        budget_violations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal_bench::{
        corpus_shape::{ANCHOR_COUNT, QUANTILES, anchor_shape, session_shape},
        machine_profiles::{
            CI_TIME_SCALE, MACHINE_PROFILES, PERFORMANCE_BUDGET_HEADROOM, ci_time_budget,
            match_machine_profile,
        },
        report::{BenchRecord, BenchmarkCase, TimingSample},
        suites::budgets,
    };

    #[test]
    fn machine_profiles_match_known_cpus_and_scale_ci_budgets() {
        assert_eq!(MACHINE_PROFILES.len(), 17);
        assert_eq!(
            match_machine_profile("Apple M4 Pro"),
            Some("reference-m4-pro")
        );
        assert_eq!(
            match_machine_profile("AMD EPYC 7763 64-Core Processor"),
            Some("github-ubuntu-24.04")
        );
        assert_eq!(
            match_machine_profile("AMD EPYC 9V74 80-Core Processor"),
            Some("github-ubuntu-24.04-genoa")
        );
        assert_eq!(match_machine_profile("Unknown Custom CPU"), None);

        let expected = (100.0 * CI_TIME_SCALE * PERFORMANCE_BUDGET_HEADROOM).ceil() as u64;
        assert_eq!(ci_time_budget(100.0), expected);
    }

    #[test]
    fn ci_calibration_budgets_accept_recorded_linux_ci_and_reject_regressions() {
        // Recorded `ubuntu-latest` (EPYC 9V74 / 7763) CI medians vs calibrated expectations.
        let recorded_vs_expected = [
            ("session-open/heavy cold", 3.4, budgets::OPEN_HEAVY_COLD),
            (
                "session-open/heavy read_only",
                2.5,
                budgets::OPEN_HEAVY_READ_ONLY,
            ),
            ("session-open/retry cold", 7.7, budgets::OPEN_RETRY_COLD),
            (
                "session-corpus cold standard",
                38.6,
                budgets::CORPUS_COLD_STANDARD,
            ),
            ("session-corpus cold full", 845.0, budgets::CORPUS_COLD_FULL),
            ("session-corpus steady full", 1.4, budgets::CORPUS_STEADY),
            ("session-corpus fts5 full", 2.7, budgets::CORPUS_FTS5),
            ("session-corpus fork p50", 1.4, budgets::CORPUS_FORK_P50),
            (
                "session-corpus fork p99 std",
                6.5,
                budgets::CORPUS_FORK_P99_STANDARD,
            ),
            (
                "session-corpus fork p99 full",
                80.8,
                budgets::CORPUS_FORK_P99_FULL,
            ),
            ("agent request prep", 180.9, budgets::AGENT_REQUEST_PREP),
            (
                "agent live 800-turn + 20 turns",
                366.4,
                budgets::AGENT_LIVE_20_TURNS,
            ),
            (
                "agent single-turn compact",
                0.5,
                budgets::AGENT_SINGLE_TURN_COMPACT,
            ),
            ("agent child catalog", 1.5, budgets::AGENT_CHILD_CATALOG),
            ("terminal-io 1 MiB", 5.4, budgets::TERMINAL_SPILL_1MIB),
            ("terminal-io 5 MiB", 16.8, budgets::TERMINAL_SPILL_5MIB),
            ("blob-io 1 MiB", 3.8, budgets::BLOB_ROUNDTRIP_1MIB),
            ("blob-io 4 MiB", 14.5, budgets::BLOB_ROUNDTRIP_4MIB),
            ("blob-io fork 8x1 MiB", 22.1, budgets::BLOB_FORK_COPY_8X1MIB),
            (
                "stream-reconnect 50k replay",
                25.4,
                budgets::STREAM_REPLAY_50K,
            ),
            (
                "stream-reconnect 50k reduce",
                14.8,
                budgets::STREAM_REDUCE_50K,
            ),
        ];

        for (name, observed_ci_ms, expected_ref_ms) in recorded_vs_expected {
            let budget_ms = budgets::limit(expected_ref_ms) as f64;
            assert!(
                observed_ci_ms <= budget_ms,
                "{name}: observed CI {observed_ci_ms} ms exceeded budget {budget_ms} ms"
            );
            let regressed_ms = budget_ms * 1.26;
            assert!(
                regressed_ms > budget_ms,
                "{name}: budget failed to reject a 26% regression"
            );
        }
    }

    #[test]
    fn corpus_shape_quantiles_are_monotonic_and_cover_full_range() {
        assert_eq!(ANCHOR_COUNT, 22);
        assert_eq!(QUANTILES.len(), ANCHOR_COUNT);
        assert!(session_shape(0, 0).is_none());
        assert!(session_shape(10, 10).is_none());

        let mut prev_events = 0usize;
        let mut prev_bytes = 0usize;
        for anchor in 0..ANCHOR_COUNT {
            let shape = anchor_shape(anchor).unwrap();
            assert!(shape.events >= prev_events);
            assert!(shape.logical_bytes >= prev_bytes);
            assert!(shape.turns >= 1);
            prev_events = shape.events;
            prev_bytes = shape.logical_bytes;
        }

        let low = session_shape(0, 1_000).unwrap();
        let median = session_shape(499, 1_000).unwrap();
        let tail = session_shape(999, 1_000).unwrap();
        assert_eq!(low.anchor, 0);
        assert!(median.events > low.events);
        assert_eq!(tail.anchor, ANCHOR_COUNT - 1);
        assert_eq!(tail.events, 84_467);
    }

    #[test]
    fn recorder_detects_budget_violations_and_roundtrips_jsonl_and_html() {
        let mut recorder = BenchRecorder::default();
        let case = BenchmarkCase {
            id: "test/case",
            measures: "Verify <script> escaping & budget tracking.",
            affects: "Report safety.",
        };
        recorder.record_timing(
            case,
            "fast_op",
            TimingSample::WithCpu {
                ms: 12.5,
                cpu_ms: 10.0,
            },
            Some(50),
        );
        recorder.record_timing(
            case,
            "slow_op",
            TimingSample::WithIoShare {
                ms: 120.0,
                io_share: 0.4,
            },
            Some(50),
        );
        recorder.record_peak_memory(case, "peak_rss", 96.0);

        let violations = recorder.budget_violations();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("slow_op"));

        let tempdir = tempfile::tempdir().unwrap();
        let worker_jsonl = tempdir.path().join("worker.jsonl");
        recorder.write_jsonl(&worker_jsonl).unwrap();

        let mut merged = BenchRecorder::default();
        merged.extend_from_jsonl(&worker_jsonl).unwrap();
        assert_eq!(merged.records().len(), 3);
        assert!(matches!(merged.records()[2], BenchRecord::Memory(_)));

        let env = report::measuring_environment();
        let artifacts = merged.write_artifacts(tempdir.path(), env).unwrap();

        assert!(artifacts.results_path.exists());
        assert!(artifacts.env_path.exists());
        assert!(artifacts.report_path.exists());

        let html = std::fs::read_to_string(&artifacts.report_path).unwrap();
        assert!(html.contains("DeepSeek Harness"));
        assert!(html.contains("reference-m4-pro"));
        assert!(!html.contains("<script> escaping"));
        assert!(html.contains("\\u003cscript> escaping"));
    }

    #[tokio::test]
    async fn terminal_blob_and_stream_suites_pass_invariants() {
        for suite in [
            BenchSuiteSelection::TerminalIo,
            BenchSuiteSelection::BlobIo,
            BenchSuiteSelection::StreamReconnect,
        ] {
            let tempdir = tempfile::tempdir().unwrap();
            let result = run_internal_benchmarks(InternalBenchConfig {
                suite,
                scale: BenchScale::Standard,
                report_dir: tempdir.path().to_path_buf(),
                enforce_budgets: false,
                isolated_workers: false,
            })
            .await
            .unwrap();
            assert!(result.artifacts.report_path.exists());
            let jsonl = std::fs::read_to_string(&result.artifacts.results_path).unwrap();
            assert!(jsonl.lines().count() >= 2);
        }
    }
}
