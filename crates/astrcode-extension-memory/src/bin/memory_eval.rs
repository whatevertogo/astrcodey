//! Standalone evaluation CLI owned by `astrcode-extension-memory` (`--features eval`).
//!
//! Two subcommands:
//! - `bench`: P0 + P1 retrieval, governance, and abstention benchmarks (all 7 datasets + offline
//!   bilingual smoke fixtures when `--dataset` is omitted).
//! - `e2e`: Real LLM extraction/reconciliation + Hybrid Potion recall + QA generation +
//!   LLM-as-a-Judge & deterministic `forbidden_answer_spans` evaluation with fail-fast dataset
//!   pre-validation and per-suite incremental disk checkpoints.

use std::{path::PathBuf, process::ExitCode};

use astrcode_extension_memory::eval::{
    MemoryBenchConfig, MemoryBenchSuite,
    e2e::{E2eReportFormat, MemoryE2eConfig, MemoryE2eSuite, run_memory_e2e},
    run_memory_benchmarks,
};
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutputFormat {
    Json,
    Markdown,
    Md,
}

#[derive(Parser)]
#[command(
    name = "astrcode-memory-eval",
    version,
    about = "Self-contained benchmark and live E2E evaluation runner for astrcode-extension-memory"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run P0/P1 retrieval, abstention, and governance benchmarks (offline smoke fixtures by default).
    Bench {
        /// Benchmark suite selection.
        #[arg(long, value_enum, default_value = "all")]
        suite: MemoryBenchSuite,
        /// External benchmark dataset root or file path (omitting runs offline bilingual smoke fixtures).
        #[arg(long)]
        dataset: Option<PathBuf>,
        /// Embedding mode (`none` | `local` | `api` | `auto`).
        #[arg(long, default_value = "none")]
        embedding_mode: String,
        /// Local `potion-multilingual-128M` cache directory (`potion-i8.cache` + `potion-tok.cache`).
        #[arg(long)]
        potion_dir: Option<PathBuf>,
        /// Optional cap on evaluated queries/instances per suite.
        #[arg(long)]
        limit: Option<usize>,
        /// Override lexical IDF coverage threshold `τ_cov`.
        #[arg(long)]
        cov_threshold: Option<f32>,
        /// Override lexical IDF floor `τ_idf_floor`.
        #[arg(long)]
        idf_floor: Option<f32>,
        /// Override vector cosine gate threshold `τ_vec`.
        #[arg(long)]
        vec_threshold: Option<f32>,
        /// Enable/disable L2 `[YYYY-MM-DD]` timeline ordering (v2.1 A/B switch).
        #[arg(long)]
        enable_timeline: Option<bool>,
        /// Enable/disable multi-segment episodes & ±1 neighborhood expansion (v2.1 A/B switch).
        #[arg(long)]
        enable_episodes: Option<bool>,
        /// Disable absolute gating (for pure ranking comparison).
        #[arg(long)]
        no_gate: bool,
        /// Export `recall-eval` hits in official `score.py` JSONL format.
        #[arg(long)]
        hits_output: Option<PathBuf>,
        /// Python executable used to read `recall-eval` Parquet traces via PyArrow.
        #[arg(long, default_value = "python")]
        python: String,
        /// Output format.
        #[arg(long, value_enum, default_value = "markdown")]
        format: OutputFormat,
        /// Optional report output path (defaults to stdout).
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Run live end-to-end LLM extraction + QA + Judge evaluation with fail-fast dataset preload
    /// and incremental per-suite disk checkpoints.
    E2e {
        /// E2E suite selection (`all` | `group-assist` | `long-mem-eval` | `timl-mem-bench` | `locomo`).
        #[arg(long, value_enum, default_value = "all")]
        suite: MemoryE2eSuite,
        /// External benchmark dataset root directory.
        #[arg(long)]
        dataset: PathBuf,
        /// AstrCode `config.toml` providing LLM endpoint/model/apiKey (secret never printed).
        #[arg(long)]
        llm_config: PathBuf,
        /// Optional override for `activeModel` in `config.toml`.
        #[arg(long)]
        llm_model: Option<String>,
        /// Embedding mode (`none` | `local` | `api` | `auto`).
        #[arg(long, default_value = "local")]
        embedding_mode: String,
        /// Local `potion-multilingual-128M` cache directory.
        #[arg(long)]
        potion_dir: Option<PathBuf>,
        /// Optional cap on evaluated items per suite (`0` = full dataset, including all 10 LoCoMo conversations).
        #[arg(long)]
        limit: Option<usize>,
        /// Maximum concurrent LLM calls / groups / instances.
        #[arg(long, default_value = "6")]
        concurrency: usize,
        /// Override lexical IDF coverage threshold `τ_cov`.
        #[arg(long)]
        cov_threshold: Option<f32>,
        /// Override lexical IDF floor `τ_idf_floor`.
        #[arg(long)]
        idf_floor: Option<f32>,
        /// Override vector cosine gate threshold `τ_vec`.
        #[arg(long)]
        vec_threshold: Option<f32>,
        /// Enable/disable L2 `[YYYY-MM-DD]` timeline ordering (v2.1 A/B switch).
        #[arg(long)]
        enable_timeline: Option<bool>,
        /// Enable/disable multi-segment episodes & ±1 neighborhood expansion (v2.1 A/B switch).
        #[arg(long)]
        enable_episodes: Option<bool>,
        /// Output format.
        #[arg(long, value_enum, default_value = "markdown")]
        format: OutputFormat,
        /// Report output path (updated incrementally after every completed suite).
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("warn,astrcode_extension_memory=info")
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();

    let cli = Cli::parse();
    let defaults = MemoryBenchConfig::default();

    match cli.command {
        Command::Bench {
            suite,
            dataset,
            embedding_mode,
            potion_dir,
            limit,
            cov_threshold,
            idf_floor,
            vec_threshold,
            enable_timeline,
            enable_episodes,
            no_gate,
            hits_output,
            python,
            format,
            output,
        } => {
            let cfg = MemoryBenchConfig {
                suite,
                dataset_dir: dataset,
                embedding_mode,
                potion_model_dir: potion_dir,
                limit,
                cov_threshold: cov_threshold.unwrap_or(defaults.cov_threshold),
                idf_floor: idf_floor.unwrap_or(defaults.idf_floor),
                vec_threshold_override: vec_threshold,
                enable_timeline_ordering: enable_timeline
                    .unwrap_or(defaults.enable_timeline_ordering),
                enable_episodes: enable_episodes.unwrap_or(defaults.enable_episodes),
                apply_gate: !no_gate,
                recall_eval_hits_output: hits_output,
                python_bin: python,
            };
            match run_memory_benchmarks(cfg).await {
                Ok(report) => {
                    let rendered = match format {
                        OutputFormat::Markdown | OutputFormat::Md => report.to_markdown(),
                        OutputFormat::Json => match report.to_json() {
                            Ok(j) => j,
                            Err(e) => {
                                eprintln!("Failed to serialize benchmark report: {e}");
                                return ExitCode::from(1);
                            },
                        },
                    };
                    write_or_print(output.as_deref(), &rendered)
                },
                Err(error) => {
                    eprintln!("Memory benchmark error: {error}");
                    ExitCode::from(1)
                },
            }
        },
        Command::E2e {
            suite,
            dataset,
            llm_config,
            llm_model,
            embedding_mode,
            potion_dir,
            limit,
            concurrency,
            cov_threshold,
            idf_floor,
            vec_threshold,
            enable_timeline,
            enable_episodes,
            format,
            output,
        } => {
            let fmt = match format {
                OutputFormat::Json => E2eReportFormat::Json,
                OutputFormat::Markdown | OutputFormat::Md => E2eReportFormat::Markdown,
            };
            let cfg = MemoryE2eConfig {
                suite,
                dataset_dir: dataset,
                llm_config_path: llm_config,
                llm_model_override: llm_model,
                embedding_mode,
                potion_model_dir: potion_dir,
                limit,
                concurrency,
                cov_threshold: cov_threshold.unwrap_or(defaults.cov_threshold),
                idf_floor: idf_floor.unwrap_or(defaults.idf_floor),
                vec_threshold_override: vec_threshold,
                enable_timeline_ordering: enable_timeline
                    .unwrap_or(defaults.enable_timeline_ordering),
                enable_episodes: enable_episodes.unwrap_or(defaults.enable_episodes),
                output_path: output.clone(),
                output_format: fmt,
            };
            match run_memory_e2e(&cfg).await {
                Ok(report) => {
                    let rendered = match fmt {
                        E2eReportFormat::Markdown => report.to_markdown(),
                        E2eReportFormat::Json => match report.to_json() {
                            Ok(j) => j,
                            Err(e) => {
                                eprintln!("Failed to serialize E2E report: {e}");
                                return ExitCode::from(1);
                            },
                        },
                    };
                    write_or_print(output.as_deref(), &rendered)
                },
                Err(error) => {
                    eprintln!("Memory E2E evaluation error: {error}");
                    ExitCode::from(1)
                },
            }
        },
    }
}

fn write_or_print(path: Option<&std::path::Path>, text: &str) -> ExitCode {
    if let Some(p) = path {
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!(
                "Failed to create output directory {}: {e}",
                parent.display()
            );
            return ExitCode::from(1);
        }
        if let Err(e) = std::fs::write(p, text) {
            eprintln!("Failed to write report {}: {e}", p.display());
            return ExitCode::from(1);
        }
    } else {
        println!("{text}");
    }
    ExitCode::SUCCESS
}
