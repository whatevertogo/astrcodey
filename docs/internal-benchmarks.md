# Internal Performance Benchmarks

AstrCode includes a deterministic, zero-network internal performance and scalability benchmark suite in [`crates/astrcode-eval/src/internal_bench/`](../crates/astrcode-eval/src/internal_bench/) to guard user-facing backend latency and memory usage as sessions and tool histories grow.

> **Attribution**: The benchmark methodology, 17-machine scaling model and interactive HTML report (`report.html`), CI calibration headroom (`CI_TIME_SCALE = 2.0`, `PERFORMANCE_BUDGET_HEADROOM = 1.25`), 22-quantile empirical session length distribution (measured across 1,650 real local sessions), and the four backend user-path workloads are directly adapted from [**DeepSeek Harness (`deepseek-ai/deepseek-harness`)**](https://github.com/deepseek-ai/deepseek-harness) (`benchmarks/`, MIT License, Copyright (c) 2026 DeepSeek).

## Quick Start

```bash
# Run all 4 tracks (standard scale) and generate target/astrcode-bench/report.html
cargo run --release -p astrcode-eval -- --internal-bench

# Run a single track
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-open
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-corpus
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite agent-continuation
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite terminal-io

# Run the full 1,000-session unscaled DSH empirical corpus distribution
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-corpus --bench-scale full

# Fail with exit code 1 if any endpoint exceeds its calibrated CI budget
cargo run --release -p astrcode-eval -- --internal-bench --bench-enforce-budgets
```

## Benchmark Tracks

All tracks execute against AstrCode's real production paths inside private temporary directories (automatically cleaned up on exit) with deterministic synthetic fixtures and zero network calls:

| Track | Endpoint(s) | What It Exercises |
|---|---|---|
| `session-open` | `heavy-200-turns` (`cold_open_read_model`, `warm_open_cached`, `cold_replay_read_only`), `retry-heavy` (`cold_open_read_model`) | Cold/warm `FileSystemSessionRepository` open, lock-free `replay_session_events_read_only`, and 20×100 retry-chain replay |
| `session-corpus` | `list` (`cold_catalog_reconcile`, `steady_state_catalog`), `search` (`fts5_query`), `fork` (`replay_and_snapshot_p50`, `replay_and_snapshot_p99`) | Multi-project corpus shaped by DSH's 22-quantile distribution, SQLite WAL + FTS5 reconciliation/search, and `ContextSnapshot` + `transcript_prefix_fingerprint` fork prep |
| `agent-continuation` | `request-history` (`prepare_40_turns`), `tool-heavy-live` (`continue_20_turns`), `single-turn-compact` (`compact_800_step_split`), `child-catalog` (`list_16_children`) | 800-turn × 4-tool × 2 KiB context prep (40 rounds), 20 live turns × 8 parallel tool calls through real `Session` + `TurnLoop`, 800-step single-turn deterministic compaction split, and 16 nested subagent child sessions × 80 turns discovery |
| `terminal-io` | `spill-1mib` (`write_and_slice`), `spill-5mib` (`write_and_slice`) | 1 MiB and 5 MiB large terminal output zstd-compressed spill via `ToolResultArtifactStore` plus head/mid/tail 20 KiB slice reads |

## Output Artifacts

Each run writes three files into `--bench-report-dir` (default `target/astrcode-bench/`):

- `results.jsonl`: line-delimited timing (`kind: "time"`, wall-clock `ms`, measured process `cpuMs`, `budgetMs`) and peak memory (`kind: "memory"`, `peak_rss` in MiB) records matching DSH's report schema.
- `environment.json`: host CPU model, core count, OS/arch, runtime version, and auto-matched machine profile ID.
- `report.html`: self-contained interactive report (zero external CDN/assets) featuring log-scale SVG charts across all 17 modelled machines (laptops, cloud VMs, GitHub runners, reference M4 Pro), an interactive storage-share slider, a heat-colored latency matrix, and a 4 GB / 8 GB memory pressure view.

## CI Integration

[`.github/workflows/internal-benchmarks.yml`](../.github/workflows/internal-benchmarks.yml) runs `astrcode-eval --internal-bench --bench-enforce-budgets` on `ubuntu-latest` for relevant backend PRs/pushes to `main`, weekly on Sunday, and on manual `workflow_dispatch` (supporting `--bench-suite`, `--bench-scale full`, and optional budget enforcement). Every run publishes the markdown latency/RSS table directly to the GitHub Actions job summary and uploads `report.html`, `results.jsonl`, and `environment.json` as workflow artifacts.

## Relationship to Criterion Micro-Benchmarks

Crate-level Criterion micro-benchmarks ([`crates/astrcode-storage/benches/session_repo.rs`](../crates/astrcode-storage/benches/session_repo.rs) and [`crates/astrcode-context/benches/context_snapshot.rs`](../crates/astrcode-context/benches/context_snapshot.rs)) measure isolated primitive operations, whereas `astrcode-eval --internal-bench` measures end-to-end cross-crate user workflows and generates portable cross-machine scaling reports.
