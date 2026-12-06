//! Standalone evaluation CLI for AstrCode benchmarks and SWE-bench harnesses.

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use astrcode_eval::{
    EvalConfig, EvalReport, EvalSource, SweBenchInstanceConfig, SweBenchStreamingHarnessConfig,
    internal_bench::{
        BenchScale, BenchSuiteSelection, InternalBenchConfig, run_internal_bench_worker,
        run_internal_benchmarks,
    },
    run_eval,
};
use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BenchSuiteArg {
    All,
    SessionOpen,
    SessionCorpus,
    AgentContinuation,
    TerminalIo,
    BlobIo,
    StreamReconnect,
}

impl From<BenchSuiteArg> for BenchSuiteSelection {
    fn from(value: BenchSuiteArg) -> Self {
        match value {
            BenchSuiteArg::All => Self::All,
            BenchSuiteArg::SessionOpen => Self::SessionOpen,
            BenchSuiteArg::SessionCorpus => Self::SessionCorpus,
            BenchSuiteArg::AgentContinuation => Self::AgentContinuation,
            BenchSuiteArg::TerminalIo => Self::TerminalIo,
            BenchSuiteArg::BlobIo => Self::BlobIo,
            BenchSuiteArg::StreamReconnect => Self::StreamReconnect,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BenchScaleArg {
    Standard,
    Full,
}

impl From<BenchScaleArg> for BenchScale {
    fn from(value: BenchScaleArg) -> Self {
        match value {
            BenchScaleArg::Standard => Self::Standard,
            BenchScaleArg::Full => Self::Full,
        }
    }
}

#[derive(Clone, Debug, ValueEnum)]
enum EvalOutputFormat {
    Json,
    Markdown,
    Md,
}

#[derive(Parser)]
#[command(
    name = "astrcode-eval",
    version,
    about = "Automated benchmark and SWE-bench evaluation runner for AstrCode"
)]
struct EvalCli {
    /// eval case 目录路径
    #[arg(long, default_value = "eval-tasks")]
    cases: PathBuf,
    /// SWE-bench 数据文件、目录或 URL（JSON/JSONL/Parquet）。Parquet 需要 Python +
    /// PyArrow。设置后覆盖 --cases。
    #[arg(long)]
    swe: Option<String>,
    // TODO: Add --limit/--sample before encouraging full SWE-bench runs. Full datasets are
    // expensive and should have a first-class bounded-run path.
    /// 报告输出路径（默认 stdout）
    #[arg(long)]
    output: Option<PathBuf>,
    /// 每完成一个 case 后追加一行的 JSONL checkpoint 路径。
    #[arg(long)]
    checkpoint_output: Option<PathBuf>,
    /// 从已有 checkpoint 恢复，严格校验并跳过已经完成的 case。
    #[arg(long, requires = "checkpoint_output")]
    resume_checkpoint: bool,
    /// 输出格式
    #[arg(long, default_value = "json")]
    format: EvalOutputFormat,
    /// 最大并发 case 数
    #[arg(long, default_value = "4")]
    concurrency: usize,
    /// 按标签过滤
    #[arg(long, value_delimiter = ',')]
    tags: Option<Vec<String>>,
    /// 保留临时工作目录
    #[arg(long)]
    keep_workdir: bool,
    /// 已运行 server 的 Astrcode 数据目录（用于定位 run.json）
    #[arg(
        long,
        conflicts_with = "server_addr",
        conflicts_with = "swe_instance_solver_binary"
    )]
    storage: Option<PathBuf>,
    /// 服务器地址（若已有运行中的 server）
    #[arg(long)]
    server_addr: Option<String>,
    /// 在官方 SWE-bench x86_64 instance image 中逐例求解。
    #[arg(long)]
    swe_instance_solver_binary: Option<PathBuf>,
    /// instance server 配置；provider 必须指向可信 gateway，且不能包含秘密。
    #[arg(long, requires = "swe_instance_solver_binary")]
    swe_instance_server_config: Option<PathBuf>,
    /// 官方预构建 SWE-bench image namespace。
    #[arg(long, default_value = "swebench")]
    swe_instance_image_namespace: String,
    /// 无 NAT、仅供宿主机控制 instance server 的 Docker 网络。
    #[arg(long, default_value = "astrcode-swebench-control")]
    swe_instance_control_network: String,
    /// 按例接入隔离网络的可信 provider gateway 容器。
    #[arg(long, default_value = "astrcode-swebench-egress")]
    swe_instance_provider_gateway_container: String,
    /// instance server 使用的 HTTP(S) 白名单代理。
    #[arg(long, default_value = "http://astrcode-swebench-egress:8888")]
    swe_instance_proxy: String,
    /// 可信控制 relay 镜像；该容器不执行模型生成的命令。
    #[arg(long, default_value = "astrcode-swebench-egress:gateway")]
    swe_instance_control_relay_image: String,
    /// instance session、server log 与元数据审计目录。
    #[arg(long, default_value = "target/astrcode-eval/swebench-instance-audit")]
    swe_instance_audit_dir: PathBuf,
    /// instance 容器名前缀；正式运行应包含唯一 run ID。
    #[arg(long, default_value = "astrcode-swebench-instance")]
    swe_instance_container_prefix: String,
    /// 每例求解后立即调用官方 harness 判分，再删除 instance image。
    #[arg(long, requires = "swe_instance_solver_binary")]
    swe_instance_streaming_harness: bool,
    /// 将 SWE-bench predictions 聚合输出为官方 harness 可消费的 JSONL。
    #[arg(long)]
    swe_predictions_output: Option<PathBuf>,
    /// 输出 predictions 后调用官方 SWE-bench harness 进行 Docker 判分。
    #[arg(long)]
    swe_harness: bool,
    /// 官方 harness 的 dataset_name 参数。
    #[arg(long, default_value = "princeton-nlp/SWE-bench_Lite")]
    swe_harness_dataset: String,
    /// 官方 harness 的 split 参数。
    #[arg(long, default_value = "test")]
    swe_harness_split: String,
    /// 官方 harness 的 run_id 参数。
    #[arg(long, default_value = "astrcode-eval")]
    swe_harness_run_id: String,
    /// 官方 harness 的 max_workers 参数。
    #[arg(long, default_value = "1")]
    swe_harness_max_workers: usize,
    /// 用于执行 `-m swebench.harness.run_evaluation` 的 Python 命令。
    #[arg(long, default_value = "python")]
    swe_harness_python: String,
    /// 运行借鉴自 DeepSeek Harness (dsh, MIT) 的内部性能与可扩展性基准套件（零网络、合成数据）。
    #[arg(long)]
    internal_bench: bool,
    /// 指定内部基准子套件（默认运行全部 6 个用户路径套件）。
    #[arg(long, value_enum, default_value = "all", requires = "internal_bench")]
    bench_suite: BenchSuiteArg,
    /// 内部基准 `session-corpus` 语料规模：`standard`（120 会话快速门禁）或 `full`（1,000
    /// 会话完整分布）。
    #[arg(
        long,
        value_enum,
        default_value = "standard",
        requires = "internal_bench"
    )]
    bench_scale: BenchScaleArg,
    /// 内部基准产物输出目录（写入 `results.jsonl`、`environment.json` 与交互式 `report.html`）。
    #[arg(
        long,
        default_value = "target/astrcode-bench",
        requires = "internal_bench"
    )]
    bench_report_dir: PathBuf,
    /// 内部基准若存在超出预算的端点则返回非零退出码（用于 CI 性能门禁）。
    #[arg(long, requires = "internal_bench")]
    bench_enforce_budgets: bool,
    /// 在当前进程内串行执行全部基准，不按赛道派生隔离子进程（默认按赛道隔离以测量独立 Peak
    /// RSS）。
    #[arg(long, requires = "internal_bench")]
    bench_in_process: bool,
    /// 内部子进程 worker 产物输出路径（由协调进程自动传递）。
    #[arg(long, hide = true, requires = "internal_bench")]
    bench_worker_out: Option<PathBuf>,
    /// 内部子进程 worker 使用的预置语料目录（由协调进程自动传递）。
    #[arg(long, hide = true, requires = "bench_worker_out")]
    bench_fixture_root: Option<PathBuf>,
}

fn swe_to_source(raw: String) -> EvalSource {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        EvalSource::SweBenchUrl(raw)
    } else {
        EvalSource::SweBench(PathBuf::from(raw))
    }
}

fn default_swe_predictions_output() -> PathBuf {
    PathBuf::from("target")
        .join("astrcode-eval")
        .join("swebench-predictions.jsonl")
}

fn write_swe_predictions(report: &EvalReport, path: &Path) -> Result<(), String> {
    let predictions = report
        .swe_bench_predictions_jsonl()
        .map_err(|e| format!("serialize SWE-bench predictions: {e}"))?;
    if predictions.is_empty() {
        return Err("no SWE-bench predictions were generated".to_string());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create predictions dir {}: {e}", parent.display()))?;
    }
    std::fs::write(path, predictions)
        .map_err(|e| format!("write SWE-bench predictions {}: {e}", path.display()))
}

struct SweHarnessConfig {
    python: String,
    dataset: String,
    split: String,
    run_id: String,
    max_workers: usize,
}

async fn run_swe_harness(predictions_path: &Path, config: SweHarnessConfig) -> Result<(), String> {
    let status = tokio::process::Command::new(&config.python)
        .args([
            "-m",
            "swebench.harness.run_evaluation",
            "--dataset_name",
            &config.dataset,
            "--predictions_path",
        ])
        .arg(predictions_path)
        .args([
            "--split",
            &config.split,
            "--max_workers",
            &config.max_workers.to_string(),
            "--run_id",
            &config.run_id,
        ])
        .status()
        .await
        .map_err(|e| format!("start SWE-bench harness: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("SWE-bench harness exited with {status}"))
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = EvalCli::parse();
    let _guard = astrcode_infra::log::init();

    if cli.internal_bench {
        if let Some(worker_out) = cli.bench_worker_out {
            return match run_internal_bench_worker(
                cli.bench_suite.into(),
                cli.bench_scale.into(),
                &worker_out,
                cli.bench_fixture_root.as_deref(),
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("Internal benchmark worker error: {error}");
                    ExitCode::from(1)
                },
            };
        }

        let bench_config = InternalBenchConfig {
            suite: cli.bench_suite.into(),
            scale: cli.bench_scale.into(),
            report_dir: cli.bench_report_dir,
            enforce_budgets: cli.bench_enforce_budgets,
            isolated_workers: !cli.bench_in_process,
        };
        return match run_internal_benchmarks(bench_config).await {
            Ok(result) => {
                println!("{}", result.summary);
                eprintln!(
                    "Benchmark report written to {}",
                    result.artifacts.report_path.display()
                );
                if !result.budget_violations.is_empty() {
                    eprintln!("Budget violations ({}):", result.budget_violations.len());
                    for violation in &result.budget_violations {
                        eprintln!("  - {violation}");
                    }
                    if cli.bench_enforce_budgets {
                        return ExitCode::from(1);
                    }
                }
                ExitCode::SUCCESS
            },
            Err(error) => {
                eprintln!("Internal benchmark error: {error}");
                ExitCode::from(1)
            },
        };
    }

    let streaming_harness =
        cli.swe_instance_streaming_harness
            .then(|| SweBenchStreamingHarnessConfig {
                python: PathBuf::from(&cli.swe_harness_python),
                dataset_name: cli.swe_harness_dataset.clone(),
                split: cli.swe_harness_split.clone(),
                run_id: format!("{}-streaming", cli.swe_harness_run_id),
                timeout_secs: 1800,
            });

    let swe_bench_instance = match (
        cli.swe_instance_solver_binary,
        cli.swe_instance_server_config,
    ) {
        (Some(solver_binary), Some(server_config)) => Some(SweBenchInstanceConfig {
            solver_binary,
            server_config,
            image_namespace: cli.swe_instance_image_namespace,
            control_network: cli.swe_instance_control_network,
            provider_gateway_container: cli.swe_instance_provider_gateway_container,
            proxy_url: cli.swe_instance_proxy,
            control_relay_image: cli.swe_instance_control_relay_image,
            audit_dir: cli.swe_instance_audit_dir,
            container_prefix: cli.swe_instance_container_prefix,
            streaming_harness,
        }),
        (Some(_), None) => {
            eprintln!("--swe-instance-solver-binary requires --swe-instance-server-config");
            return ExitCode::from(2);
        },
        (None, Some(_)) => {
            eprintln!("--swe-instance-server-config requires --swe-instance-solver-binary");
            return ExitCode::from(2);
        },
        (None, None) => None,
    };

    let config = EvalConfig {
        cases_dir: cli.cases,
        source: cli.swe.map_or(EvalSource::TomlDir, swe_to_source),
        concurrency: cli.concurrency,
        tags_filter: cli.tags,
        keep_workdir: cli.keep_workdir,
        storage_root: cli.storage,
        server_addr: cli.server_addr,
        checkpoint_path: cli.checkpoint_output,
        resume_checkpoint: cli.resume_checkpoint,
        swe_bench_instance,
    };

    match run_eval(config).await {
        Ok(report) => {
            let text = match cli.format {
                EvalOutputFormat::Markdown | EvalOutputFormat::Md => report.to_markdown(),
                EvalOutputFormat::Json => report.to_json(),
            };
            if let Some(path) = cli.output {
                if let Err(e) = std::fs::write(&path, &text) {
                    eprintln!("Failed to write report: {e}");
                    return ExitCode::from(1);
                }
            } else {
                println!("{text}");
            }
            let predictions_output = match (cli.swe_predictions_output, cli.swe_harness) {
                (Some(path), _) => Some(path),
                (None, true) => Some(default_swe_predictions_output()),
                (None, false) => None,
            };
            if let Some(path) = predictions_output.as_deref() {
                if let Err(e) = write_swe_predictions(&report, path) {
                    eprintln!("Failed to write SWE-bench predictions: {e}");
                    return ExitCode::from(1);
                }
                eprintln!(
                    "Wrote {} SWE-bench predictions to {}",
                    report.swe_bench_prediction_count(),
                    path.display()
                );
            }
            if cli.swe_harness {
                let Some(path) = predictions_output.as_deref() else {
                    eprintln!("SWE-bench harness requires a predictions output path");
                    return ExitCode::from(1);
                };
                let harness_config = SweHarnessConfig {
                    python: cli.swe_harness_python,
                    dataset: cli.swe_harness_dataset,
                    split: cli.swe_harness_split,
                    run_id: cli.swe_harness_run_id,
                    max_workers: cli.swe_harness_max_workers,
                };
                if let Err(e) = run_swe_harness(path, harness_config).await {
                    eprintln!("SWE-bench harness failed: {e}");
                    return ExitCode::from(1);
                }
            }
            if !report.all_passed() {
                return ExitCode::from(1);
            }
        },
        Err(e) => {
            eprintln!("Eval error: {e}");
            return ExitCode::from(1);
        },
    }

    ExitCode::SUCCESS
}
