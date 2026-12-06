# Internal Performance Benchmarks

AstrCode includes a deterministic, zero-network internal performance and scalability benchmark suite in [`crates/astrcode-eval/src/internal_bench/`](../crates/astrcode-eval/src/internal_bench/) (plus a frontend streaming fold & 100k-delta reconnect profile in [`frontend/scripts/conversation-performance.mjs`](../frontend/scripts/conversation-performance.mjs)) to guard user-facing latency, algorithmic invariants, and memory usage as sessions and tool histories grow.

> **Attribution**: The benchmark methodology, per-track child-process isolation, single-retry CI flake policy, 17-machine scaling model and interactive HTML report (`report.html`), CI calibration headroom (`CI_TIME_SCALE = 2.0`, `PERFORMANCE_BUDGET_HEADROOM = 1.25`), 22-quantile empirical session length distribution (measured across 1,650 real local sessions), and user-path workloads are directly adapted from [**DeepSeek Harness (`deepseek-ai/deepseek-harness`)**](https://github.com/deepseek-ai/deepseek-harness) (`benchmarks/`, MIT License, Copyright (c) 2026 DeepSeek).

## Quick Start

```bash
# Run all 6 backend tracks (each in an isolated child worker process for true Peak RSS)
cargo run --release -p astrcode-eval -- --internal-bench

# Run a single track
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-open
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-corpus
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite agent-continuation
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite terminal-io
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite blob-io
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite stream-reconnect

# Run the full 1,000-session unscaled DSH empirical corpus distribution
cargo run --release -p astrcode-eval -- --internal-bench --bench-suite session-corpus --bench-scale full

# Fail with exit code 1 if any endpoint exceeds its calibrated CI budget
cargo run --release -p astrcode-eval -- --internal-bench --bench-enforce-budgets

# Frontend 10k-block streaming fold + 100k-delta reconnect burst benchmark
npm --prefix frontend run profile:conversation -- --enforce-budgets

# Frontend 120-turn x 1,920-tool-row pagination & React render benchmark
npm --prefix frontend run profile:ui-render -- --enforce-budgets

# TUI ratatui viewport 500-frame diff, 1,200-entry scrollback, and 20k-delta stream benchmark
ASTRCODE_TUI_BENCH_ENFORCE=1 cargo test --release -p astrcode-cli tui_render_perf_gate -- --nocapture
```

## Benchmark Tracks & Deterministic Invariant Gates

All backend tracks run against AstrCode's real production code inside private temporary directories (automatically cleaned up on exit) with deterministic synthetic fixtures and zero network calls. By default the CLI executes each track in its own fresh child process (and pre-seeds `session-corpus` in the parent before spawning the worker) so every track reports an unpolluted `peak_rss` and cold cache state (pass `--bench-in-process` to disable isolation).

| Track | Endpoint(s) | Workload & Deterministic Invariant Gate |
|---|---|---|
| `session-open` | `heavy-200-turns` (`cold_open_read_model`, `warm_open_cached`, `cold_replay_read_only`), `retry-heavy` (`cold_open_read_model`) | 200-turn session + 20×100 retry-chain cold/warm/read-only replay; asserts exact sequence floor & `Phase::Idle` |
| `session-corpus` | `list` (`cold_catalog_reconcile`, `steady_state_catalog`), `search` (`fts5_query`), `fork` (`replay_and_snapshot_p50`, `replay_and_snapshot_p99`) | Multi-project corpus shaped by DSH's 22-quantile distribution (120 sessions `standard` / 1,000 unscaled `full`), SQLite WAL + FTS5 reconciliation/search, and `ContextSnapshot` + `transcript_prefix_fingerprint`; asserts 0 corrupt logs, materialized SQLite index, and exact FTS5 match count |
| `agent-continuation` | `request-history` (`prepare_40_turns`), `tool-heavy-live` (`continue_20_turns`), `single-turn-compact` (`compact_800_step_split`), `child-catalog` (`list_16_children`) | 800-turn × 4-tool × 2 KiB context prep (asserts 100% `Arc::ptr_eq` zero-copy sharing across 5,600 messages), cold-open of a pre-seeded 800-turn × 4-tool × 2 KiB session + 20 live turns × 8 parallel tools through `Session` + `TurnLoop` (asserts all 40 LLM requests carry the full 800-turn history), 800-step single-turn compaction split (asserts `>= 790` removed & zero leading orphan `Tool` message), and 16 nested child sessions × 80 turns discovery |
| `terminal-io` | `spill-1mib` (`write_and_slice`), `spill-5mib` (`write_and_slice`) | 1 MiB and 5 MiB large output zstd spill via `ToolResultArtifactStore` + head/mid/tail 20 KiB slices; asserts `>= 4x` zstd compression ratio and sub-quadratic 5 MiB / 1 MiB scaling (`<= 10x`) |
| `blob-io` | `attachment-1mib` (`write_dedup_read`), `attachment-4mib` (`write_dedup_read`), `fork-copy-8x1mib` (`copy_session_blobs`) | Deterministic xorshift32 binary blobs in `<session>/blobs/`; asserts content-addressed deduplication, SHA-256 byte round-trip equality, and fork copy integrity |
| `stream-reconnect` | `replay-50k` (`full_replay`), `incremental-50k` (`reduce_stream`) | 50,000 dense durable events through batch `replay` and incremental `SessionReadModelProjection` + `SessionSummaryProjection`; asserts exact batch/incremental state equivalence |
| `frontend` (`profile:conversation`) | `conversation-fold` (`4k deltas`), `active-stream-reconnect` (`100k deltas`) | `reduceConversationDeltas` over 10,000 history blocks; asserts structural sharing (unchanged history block reference identity) |
| `frontend` (`profile:ui-render`) | `timeline-paging` (`120 turns`), `react-1920-tool-rows` (`1,920 rows`) | `buildConversationView` + `prependTimelinePage` pagination bounds and real `getToolRenderer` + React `renderToStaticMarkup` across 1,920 tool rows |
| `tui` (`tui_render_perf_gate`) | `viewport-500-frames`, `scrollback-1200-entries`, `stream-20k-deltas` | Headless `ratatui::backend::TestBackend` + `custom_terminal::Terminal` double-buffer ANSI diff (1,000-entry picker), Markdown/tool scrollback wrapping, and `StreamController` line commits |

## Output Artifacts

Each backend run writes three files into `--bench-report-dir` (default `target/astrcode-bench/`):

- `results.jsonl`: line-delimited timing (`kind: "time"`, wall-clock `ms`, measured process `cpuMs`, `budgetMs`) and isolated peak memory (`kind: "memory"`, `peak_rss` in MiB) records matching DSH's report schema.
- `environment.json`: host CPU model, core count, OS/arch, runtime version, and auto-matched machine profile ID.
- `report.html`: self-contained interactive report (zero external CDN/assets) featuring log-scale SVG charts across all 17 modelled machines (laptops, cloud VMs, GitHub runners, reference M4 Pro), an interactive storage-share slider, a heat-colored latency matrix, and a 4 GB / 8 GB memory pressure view.

## CI Integration

- [`.github/workflows/internal-benchmarks.yml`](../.github/workflows/internal-benchmarks.yml) runs the 6-track Rust backend suite, the `ratatui` TUI render gate, and both frontend render/reconnect profiles on `ubuntu-latest` for relevant PRs/pushes to `main`, weekly on Sunday, and on manual `workflow_dispatch` (supporting `--bench-suite`, `--bench-scale full`, and optional budget enforcement). Following DSH's flake policy, a budget violation triggers one automatic end-to-end retry with unchanged budgets; a real regression fails both attempts. Every run publishes the markdown tables to the GitHub Actions job summary and uploads `report.html`, `results.jsonl`, and `environment.json` as workflow artifacts.
- [`.github/workflows/real-api-eval.yml`](../.github/workflows/real-api-eval.yml) runs AstrCode's `eval-tasks/` suite against a real LLM API on nightly schedule (`17 0 * * *`), trusted PRs touching agent/eval code, and manual `workflow_dispatch`, adopting DSH's `.github/workflows/e2e.yml` security model (no `pull_request_target`, fork/Dependabot skip, pinned `baseUrl`, secret scoped strictly to the eval step, and preflight hard-fail when required).

## Relationship to Criterion Micro-Benchmarks

Crate-level Criterion micro-benchmarks ([`crates/astrcode-storage/benches/session_repo.rs`](../crates/astrcode-storage/benches/session_repo.rs) and [`crates/astrcode-context/benches/context_snapshot.rs`](../crates/astrcode-context/benches/context_snapshot.rs)) measure isolated primitive operations, whereas `astrcode-eval --internal-bench` measures end-to-end cross-crate user workflows with isolated Peak RSS and generates portable cross-machine scaling reports.
