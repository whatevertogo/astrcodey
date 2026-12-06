//! Repository-level internal performance & scalability benchmark suite.
//!
//! Adapted from DeepSeek Harness (`deepseek-ai/deepseek-harness`, `benchmarks/`),
//! licensed under the MIT License (Copyright (c) 2026 DeepSeek).
//!
//! Covers four deterministic, zero-network backend user-path tracks:
//! - `session-open`: cold/warm open, lock-free read-only replay, retry-heavy replay
//! - `session-corpus`: multi-project corpus shaped by DSH's 22-quantile distribution, SQLite FTS5
//!   reconciliation/search, and p50/p99 fork preparation
//! - `agent-continuation`: 800-turn request prep, 20-turn x 8-tool live continuation, 800-step
//!   single-turn compaction split, and 16-child catalog discovery
//! - `terminal-io`: 1 MiB and 5 MiB compressed artifact spill & bounded slice reads

pub mod corpus_shape;
pub mod machine_profiles;
pub mod report;
mod suites;

use std::path::PathBuf;

pub use report::{BenchRecorder, BenchReportArtifacts, MeasuringEnvironment};

use crate::EvalError;

/// Which internal benchmark track(s) to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchSuiteSelection {
    #[default]
    All,
    SessionOpen,
    SessionCorpus,
    AgentContinuation,
    TerminalIo,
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

/// Configuration for one internal benchmark run.
#[derive(Debug, Clone)]
pub struct InternalBenchConfig {
    pub suite: BenchSuiteSelection,
    pub scale: BenchScale,
    pub report_dir: PathBuf,
    pub enforce_budgets: bool,
}

impl Default for InternalBenchConfig {
    fn default() -> Self {
        Self {
            suite: BenchSuiteSelection::All,
            scale: BenchScale::Standard,
            report_dir: PathBuf::from("target").join("astrcode-bench"),
            enforce_budgets: false,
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

/// Execute the selected internal benchmark track(s) and write `results.jsonl`,
/// `environment.json`, and self-contained interactive `report.html`.
pub async fn run_internal_benchmarks(
    config: InternalBenchConfig,
) -> Result<InternalBenchRunResult, EvalError> {
    let mut recorder = BenchRecorder::default();

    match config.suite {
        BenchSuiteSelection::All => {
            suites::run_session_open(&mut recorder).await?;
            suites::run_session_corpus(&mut recorder, config.scale).await?;
            suites::run_agent_continuation(&mut recorder).await?;
            suites::run_terminal_io(&mut recorder).await?;
        },
        BenchSuiteSelection::SessionOpen => {
            suites::run_session_open(&mut recorder).await?;
        },
        BenchSuiteSelection::SessionCorpus => {
            suites::run_session_corpus(&mut recorder, config.scale).await?;
        },
        BenchSuiteSelection::AgentContinuation => {
            suites::run_agent_continuation(&mut recorder).await?;
        },
        BenchSuiteSelection::TerminalIo => {
            suites::run_terminal_io(&mut recorder).await?;
        },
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
        assert_eq!(match_machine_profile("Unknown Custom CPU"), None);

        let expected = (100.0 * CI_TIME_SCALE * PERFORMANCE_BUDGET_HEADROOM).ceil() as u64;
        assert_eq!(ci_time_budget(100.0), expected);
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
    fn recorder_detects_budget_violations_and_renders_escaped_html_report() {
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

        assert_eq!(recorder.records().len(), 3);
        assert!(matches!(recorder.records()[2], BenchRecord::Memory(_)));

        let tempdir = tempfile::tempdir().unwrap();
        let env = report::measuring_environment();
        let artifacts = recorder.write_artifacts(tempdir.path(), env).unwrap();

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
    async fn terminal_io_suite_runs_and_writes_valid_report() {
        let tempdir = tempfile::tempdir().unwrap();
        let result = run_internal_benchmarks(InternalBenchConfig {
            suite: BenchSuiteSelection::TerminalIo,
            scale: BenchScale::Standard,
            report_dir: tempdir.path().to_path_buf(),
            enforce_budgets: false,
        })
        .await
        .unwrap();

        assert!(result.summary.contains("terminal-io/spill-1mib"));
        assert!(result.summary.contains("terminal-io/spill-5mib"));
        assert!(result.artifacts.report_path.exists());
        let jsonl = std::fs::read_to_string(&result.artifacts.results_path).unwrap();
        assert!(jsonl.lines().count() >= 2);
    }
}
