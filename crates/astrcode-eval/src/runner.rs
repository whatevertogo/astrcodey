//! EvalRunner — 编排器，管理 server 生命周期 + 并发执行 case。

use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Instant,
};

use astrcode_core::types::SessionId;
use astrcode_infra::daemon::{DaemonEndpoint, DaemonLeaseHandle, DaemonPaths, LiveEndpointProbe};
use astrcode_storage::session_repo::replay_session_events_read_only;
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::sync::Semaphore;

use crate::{
    EvalConfig, EvalError,
    case::EvalCase,
    client::EvalClient,
    judge::{self, JudgeContext, Verdict},
    metrics::Metrics,
    report::{EvalReport, EvalResult},
    setup, swebench_instance,
};

const MAX_RETAINED_PATCH_BYTES: usize = 256 * 1024 * 1024;

/// 评测编排器。
pub struct EvalRunner {
    config: EvalConfig,
    server_addr: Option<String>,
    resumed_results: Vec<EvalResult>,
    _daemon_lease: Option<DaemonLeaseHandle>,
}

impl EvalRunner {
    /// 启动 eval runner。
    ///
    /// 如果 config 指定了 server_addr，直接使用；否则需要外部确保 server 已启动。
    pub async fn start(config: &EvalConfig) -> Result<Self, EvalError> {
        validate_connection_options(config)?;
        let resumed_results = match config.checkpoint_path.as_deref() {
            Some(path) if config.resume_checkpoint => load_checkpoint(path.to_path_buf()).await?,
            Some(path) => {
                initialize_checkpoint(path.to_path_buf()).await?;
                Vec::new()
            },
            None => Vec::new(),
        };
        if let Some(instance_config) = config.swe_bench_instance.as_ref() {
            if config.server_addr.is_some() {
                return Err(EvalError::Setup(
                    "official instance images cannot be combined with --server-addr".into(),
                ));
            }
            swebench_instance::validate(instance_config).await?;
            return Ok(Self {
                config: config.clone(),
                server_addr: None,
                resumed_results,
                _daemon_lease: None,
            });
        }

        let (server_addr, daemon_lease) = match &config.server_addr {
            Some(addr) => (addr.clone(), None),
            None => {
                let endpoint = resolve_live_daemon_endpoint(config.storage_root.as_deref())?;
                let client_id = format!("eval-{}", std::process::id());
                let lease = DaemonLeaseHandle::connect(&endpoint, "eval", Some(&client_id), None)
                    .await
                    .map_err(EvalError::Server)?;
                (endpoint.http_base_url(), Some(lease))
            },
        };

        // 健康检查
        EvalClient::new(&server_addr)?
            .health_check()
            .await
            .map_err(|error| {
                EvalError::Server(format!("cannot use server at {server_addr}: {error}"))
            })?;

        Ok(Self {
            config: config.clone(),
            server_addr: Some(server_addr),
            resumed_results,
            _daemon_lease: daemon_lease,
        })
    }

    /// 并发执行所有 case，返回报告。
    pub async fn run_all(&self, cases: Vec<EvalCase>) -> Result<EvalReport, EvalError> {
        let semaphore = Arc::new(Semaphore::new(self.config.concurrency));
        let mut tasks = FuturesUnordered::new();
        let result_capacity = cases.len();
        let case_indices: HashMap<&str, usize> = cases
            .iter()
            .enumerate()
            .map(|(index, case)| (case.id.as_str(), index))
            .collect();
        let mut completed_case_ids = HashSet::with_capacity(self.resumed_results.len());
        let mut indexed_results = Vec::with_capacity(result_capacity);
        let mut retained_patch_bytes: usize = 0;

        for result in &self.resumed_results {
            let Some(case_index) = case_indices.get(result.case_id.as_str()).copied() else {
                return Err(EvalError::Setup(format!(
                    "checkpoint contains case not present in this eval source: {}",
                    result.case_id
                )));
            };
            if !completed_case_ids.insert(result.case_id.clone()) {
                return Err(EvalError::Setup(format!(
                    "checkpoint contains duplicate case: {}",
                    result.case_id
                )));
            }
            retained_patch_bytes = retained_patch_bytes.saturating_add(
                result
                    .swe_bench_prediction
                    .as_ref()
                    .map_or(0, |prediction| prediction.model_patch.len()),
            );
            indexed_results.push((case_index, result.clone()));
        }
        if retained_patch_bytes > MAX_RETAINED_PATCH_BYTES {
            return Err(EvalError::Setup(format!(
                "checkpoint patches exceed the {MAX_RETAINED_PATCH_BYTES}-byte audit limit"
            )));
        }

        for (case_index, case) in cases.into_iter().enumerate() {
            if completed_case_ids.contains(&case.id) {
                continue;
            }
            let permit = Arc::clone(&semaphore);
            let server_addr = self.server_addr.clone();
            let use_local_storage = self.config.server_addr.is_none();
            let storage_root = self.config.storage_root.clone();
            let instance_config = self.config.swe_bench_instance.clone();
            let cases_dir = self.config.cases_dir.clone();
            let keep_workdir = self.config.keep_workdir;
            let case_id = case.id.clone();
            let panic_case_id = case_id.clone();

            let task = async move {
                let _permit = match permit.acquire().await {
                    Ok(permit) => permit,
                    Err(error) => {
                        return failed_eval_result(
                            case.id.clone(),
                            String::new(),
                            "eval concurrency controller stopped".into(),
                            error.to_string(),
                            0,
                        );
                    },
                };
                if let Some(instance_config) = instance_config.as_ref() {
                    run_instance_case(&case, instance_config).await
                } else if let Some(server_addr) = server_addr.as_deref() {
                    run_single_case(
                        &case,
                        server_addr,
                        &cases_dir,
                        keep_workdir,
                        use_local_storage,
                        storage_root.as_deref(),
                    )
                    .await
                } else {
                    failed_eval_result(
                        case.id.clone(),
                        String::new(),
                        "eval runner has no execution environment".to_string(),
                        "missing server and SWE-bench instance configuration".to_string(),
                        0,
                    )
                }
            };
            tasks.push(AssertUnwindSafe(task).catch_unwind().map(move |outcome| {
                let result = outcome.unwrap_or_else(|_| {
                    failed_eval_result(
                        panic_case_id,
                        String::new(),
                        "task panicked".to_string(),
                        "panic while running eval case".to_string(),
                        0,
                    )
                });
                (case_index, result)
            }));
        }

        while let Some((case_index, mut result)) = tasks.next().await {
            enforce_patch_budget(&mut result, &mut retained_patch_bytes);
            if let Some(path) = self.config.checkpoint_path.as_deref()
                && let Err(error) = append_checkpoint(path.to_path_buf(), result.clone()).await
            {
                tracing::error!(path = %path.display(), %error, "failed to update eval checkpoint");
            }
            indexed_results.push((case_index, result));
        }

        indexed_results.sort_unstable_by_key(|(case_index, _)| *case_index);
        let results = indexed_results
            .into_iter()
            .map(|(_, result)| result)
            .collect();
        Ok(EvalReport::from_results(results))
    }
}

fn validate_connection_options(config: &EvalConfig) -> Result<(), EvalError> {
    if config.storage_root.is_some() && config.server_addr.is_some() {
        return Err(EvalError::Setup(
            "storage_root cannot be combined with server_addr; it only locates the scoped daemon \
             endpoint"
                .into(),
        ));
    }
    if config.storage_root.is_some() && config.swe_bench_instance.is_some() {
        return Err(EvalError::Setup(
            "storage_root cannot be combined with swe_bench_instance; instance storage is managed \
             inside the solver container"
                .into(),
        ));
    }
    Ok(())
}

fn enforce_patch_budget(result: &mut EvalResult, retained_bytes: &mut usize) {
    let Some(prediction) = result.swe_bench_prediction.as_mut() else {
        return;
    };
    let patch_bytes = prediction.model_patch.len();
    if retained_bytes.saturating_add(patch_bytes) <= MAX_RETAINED_PATCH_BYTES {
        *retained_bytes += patch_bytes;
        return;
    }

    prediction.model_patch.clear();
    result.passed = false;
    result.verdicts = vec![Verdict::Fail {
        reason: format!(
            "aggregate SWE-bench patches exceed the {MAX_RETAINED_PATCH_BYTES}-byte audit limit"
        ),
    }];
    result.error = Some("aggregate SWE-bench patch audit limit exceeded".to_string());
}

async fn run_instance_case(case: &EvalCase, config: &crate::SweBenchInstanceConfig) -> EvalResult {
    let started = Instant::now();
    match swebench_instance::run_case(case, config).await {
        Ok(outcome) => instance_outcome_to_eval_result(
            case.id.clone(),
            outcome,
            started.elapsed().as_millis() as u64,
        ),
        Err(error) => {
            let mut result = failed_eval_result(
                case.id.clone(),
                String::new(),
                format!("official instance solve failed: {error}"),
                error.to_string(),
                started.elapsed().as_millis() as u64,
            );
            let model_name_or_path =
                swebench_instance::prediction_model_name(&config.server_config)
                    .unwrap_or_else(|_| "astrcode-eval".to_string());
            result.swe_bench_prediction = Some(swebench_instance::prediction(
                case.id.clone(),
                model_name_or_path,
                String::new(),
            ));
            result
        },
    }
}

fn instance_outcome_to_eval_result(
    case_id: String,
    outcome: swebench_instance::InstanceOutcome,
    duration_ms: u64,
) -> EvalResult {
    use swebench_instance::StreamingHarnessOutcome;

    let (passed, verdicts, error) = match outcome.harness_outcome {
        Some(StreamingHarnessOutcome::Resolved) => (true, vec![Verdict::Pass], None),
        Some(StreamingHarnessOutcome::Unresolved) => (
            false,
            vec![Verdict::Fail {
                reason: "SWE-bench official harness reported unresolved".to_string(),
            }],
            None,
        ),
        Some(StreamingHarnessOutcome::Failed(harness_error)) => (
            false,
            vec![Verdict::Fail {
                reason: format!("SWE-bench official harness failed: {harness_error}"),
            }],
            Some(harness_error),
        ),
        None => {
            if outcome.has_patch {
                (true, vec![Verdict::Pass], None)
            } else {
                (
                    false,
                    vec![Verdict::Fail {
                        reason: "SWE-bench model patch is empty".to_string(),
                    }],
                    None,
                )
            }
        },
    };

    EvalResult {
        case_id,
        session_id: outcome.session_id,
        passed,
        verdicts,
        metrics: outcome.metrics,
        duration_ms,
        swe_bench_prediction: Some(outcome.prediction),
        error,
    }
}

async fn initialize_checkpoint(path: std::path::PathBuf) -> Result<(), std::io::Error> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map(|_| ())
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn load_checkpoint(path: std::path::PathBuf) -> Result<Vec<EvalResult>, std::io::Error> {
    tokio::task::spawn_blocking(move || {
        let file = OpenOptions::new().read(true).append(true).open(&path)?;
        let mut results = Vec::new();
        for (line_index, line) in BufReader::new(file).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let result = serde_json::from_str(&line).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "invalid checkpoint JSON at {}:{}: {error}",
                        path.display(),
                        line_index + 1
                    ),
                )
            })?;
            results.push(result);
        }
        Ok(results)
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn append_checkpoint(
    path: std::path::PathBuf,
    result: EvalResult,
) -> Result<(), std::io::Error> {
    tokio::task::spawn_blocking(move || {
        let mut file = OpenOptions::new().append(true).open(path)?;
        serde_json::to_writer(&mut file, &result).map_err(std::io::Error::other)?;
        file.write_all(b"\n")?;
        file.flush()
    })
    .await
    .map_err(std::io::Error::other)?
}

struct TempWorkdirGuard {
    path: std::path::PathBuf,
    keep: bool,
    case_id: String,
}

impl Drop for TempWorkdirGuard {
    fn drop(&mut self) {
        if self.keep {
            tracing::info!(case_id = %self.case_id, path = %self.path.display(), "keeping workdir");
        } else {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

async fn run_single_case(
    case: &EvalCase,
    server_addr: &str,
    cases_dir: &std::path::Path,
    keep_workdir: bool,
    use_local_storage: bool,
    storage_root: Option<&std::path::Path>,
) -> EvalResult {
    let started = Instant::now();
    let case_id = case.id.clone();

    // Setup workspace
    let work_dir = match setup::setup_workspace(&case.setup, cases_dir).await {
        Ok(dir) => TempWorkdirGuard {
            path: dir,
            keep: keep_workdir,
            case_id: case_id.clone(),
        },
        Err(e) => {
            return failed_eval_result(
                case_id,
                String::new(),
                format!("setup failed: {e}"),
                e.to_string(),
                started.elapsed().as_millis() as u64,
            );
        },
    };

    let client = match EvalClient::new(server_addr) {
        Ok(client) => client,
        Err(error) => {
            return failed_eval_result(
                case_id,
                String::new(),
                format!("create eval client: {error}"),
                error.to_string(),
                started.elapsed().as_millis() as u64,
            );
        },
    };

    // Create session
    let session_id = match client
        .create_session(&work_dir.path.display().to_string())
        .await
    {
        Ok(id) => id,
        Err(e) => {
            return failed_eval_result(
                case_id,
                String::new(),
                format!("create_session: {e}"),
                e.to_string(),
                started.elapsed().as_millis() as u64,
            );
        },
    };

    // Submit prompts
    for prompt in &case.prompts {
        if let Err(e) = client.submit_prompt(&session_id, prompt).await {
            return failed_eval_result(
                case_id,
                session_id,
                format!("submit_prompt: {e}"),
                e.to_string(),
                started.elapsed().as_millis() as u64,
            );
        }
        if let Err(e) = client.wait_completion(&session_id, case.timeout_secs).await {
            return failed_eval_result(
                case_id,
                session_id,
                format!("wait_completion: {e}"),
                e.to_string(),
                started.elapsed().as_millis() as u64,
            );
        }
    }

    let metrics = collect_case_metrics(&session_id, use_local_storage, storage_root).await;

    // Run judges
    let ctx = JudgeContext {
        work_dir: &work_dir.path,
        metrics: &metrics,
    };
    let (verdicts, swe_bench_prediction) = judge::evaluate_judges(&case.judges, &ctx).await;
    let passed = verdicts.iter().all(|v| v.is_pass());

    EvalResult {
        case_id,
        session_id,
        passed,
        verdicts,
        metrics,
        duration_ms: started.elapsed().as_millis() as u64,
        swe_bench_prediction,
        error: None,
    }
}

fn failed_eval_result(
    case_id: String,
    session_id: String,
    reason: String,
    error: String,
    duration_ms: u64,
) -> EvalResult {
    EvalResult {
        case_id,
        session_id,
        passed: false,
        verdicts: vec![Verdict::Fail { reason }],
        metrics: Metrics::default(),
        duration_ms,
        swe_bench_prediction: None,
        error: Some(error),
    }
}

async fn collect_case_metrics(
    session_id: &str,
    use_local_storage: bool,
    storage_root: Option<&std::path::Path>,
) -> Metrics {
    if !use_local_storage {
        return Metrics::default();
    }
    let default_root;
    let root = match storage_root {
        Some(root) => root,
        None => {
            default_root = astrcode_core::config::defaults::astrcode_dir();
            &default_root
        },
    };
    collect_case_metrics_from_root(session_id, root).await
}

pub(crate) async fn collect_case_metrics_from_root(
    session_id: &str,
    storage_root: &std::path::Path,
) -> Metrics {
    match replay_session_events_read_only(storage_root, &SessionId::from(session_id.to_string()))
        .await
    {
        Ok(events) => Metrics::from_events(&events),
        Err(error) => {
            tracing::debug!(
                session_id,
                storage_root = %storage_root.display(),
                %error,
                "failed to replay local session events for metrics; using default metrics"
            );
            Metrics::default()
        },
    }
}

/// 从显式数据目录或默认作用域的 OS daemon 运行时目录发现存活的共享 daemon。
fn resolve_live_daemon_endpoint(
    storage_root: Option<&std::path::Path>,
) -> Result<DaemonEndpoint, EvalError> {
    let paths = match storage_root {
        Some(root) => DaemonPaths::for_data_dir(root),
        None => DaemonPaths::for_current_process(),
    };
    match paths.probe_live_endpoint().map_err(|e| {
        EvalError::Server(format!(
            "cannot probe daemon at {}: {e}",
            paths.root().display()
        ))
    })? {
        LiveEndpointProbe::Live(endpoint) => Ok(endpoint),
        LiveEndpointProbe::StartingOrStopping => Err(EvalError::Server(format!(
            "AstrCode daemon in {} is starting or shutting down; retry shortly or pass \
             --server-addr",
            paths.root().display()
        ))),
        LiveEndpointProbe::NotRunning | LiveEndpointProbe::StaleCleaned => {
            Err(EvalError::Server(format!(
                "no live AstrCode daemon found in {} (start one with `astrcode daemon start` or \
                 pass --server-addr)",
                paths.root().display()
            )))
        },
        LiveEndpointProbe::InvalidEndpoint(reason) => Err(EvalError::Server(reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{case::Setup, report::SweBenchPrediction};

    #[test]
    fn storage_root_locates_live_daemon_endpoint_and_rejects_stale_or_ignored_combinations() {
        let directory = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::for_data_dir(directory.path());
        let endpoint = DaemonEndpoint {
            schema_version: astrcode_infra::daemon::DAEMON_SCHEMA_VERSION,
            instance_id: "eval-test-daemon".into(),
            pid: std::process::id(),
            addr: "127.0.0.1:4312".into(),
            port: 4312,
            protocol_version: astrcode_infra::daemon::DAEMON_PROTOCOL_VERSION,
            app_version: "0.4.1".into(),
            mode: astrcode_infra::daemon::DaemonMode::Pinned,
            started_at: "2026-12-10T10:00:00Z".into(),
        };

        // Without daemon.lock held, stale endpoint.json must be rejected and cleaned.
        paths.write_endpoint(&endpoint).unwrap();
        assert!(resolve_live_daemon_endpoint(Some(directory.path())).is_err());
        assert!(!paths.endpoint_path().exists());

        // With daemon.lock held, endpoint resolves cleanly.
        let lock = paths.try_acquire_daemon_lock().unwrap().unwrap();
        paths.write_endpoint(&endpoint).unwrap();
        let resolved = resolve_live_daemon_endpoint(Some(directory.path())).unwrap();
        assert_eq!(resolved.port, 4312);
        assert_eq!(resolved.instance_id, "eval-test-daemon");
        drop(lock);
        let _ = paths.remove_endpoint_if_matching("eval-test-daemon");

        let mut config = EvalConfig {
            storage_root: Some(directory.path().to_path_buf()),
            server_addr: Some("http://127.0.0.1:4312".to_string()),
            ..EvalConfig::default()
        };
        assert!(
            validate_connection_options(&config)
                .unwrap_err()
                .to_string()
                .contains("server_addr")
        );

        config.server_addr = None;
        config.swe_bench_instance = Some(crate::SweBenchInstanceConfig {
            solver_binary: "solver".into(),
            server_config: "config.toml".into(),
            image_namespace: "swebench".into(),
            control_network: "control".into(),
            provider_gateway_container: "gateway".into(),
            proxy_url: "http://proxy".into(),
            control_relay_image: "relay".into(),
            audit_dir: "audit".into(),
            container_prefix: "eval".into(),
            streaming_harness: None,
        });
        assert!(
            validate_connection_options(&config)
                .unwrap_err()
                .to_string()
                .contains("swe_bench_instance")
        );
    }

    #[tokio::test]
    async fn checkpoint_appends_jsonl_results_and_refuses_to_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("checkpoint.json");
        let result = failed_eval_result(
            "case-1".to_string(),
            "session-1".to_string(),
            "no patch".to_string(),
            "model produced no changes".to_string(),
            42,
        );

        initialize_checkpoint(path.clone()).await.unwrap();
        append_checkpoint(path.clone(), result).await.unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let result: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(result["case_id"], "case-1");
        assert_eq!(result["error"], "model produced no changes");

        let resumed = load_checkpoint(path.clone()).await.unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].case_id, "case-1");
        assert_eq!(
            resumed[0].error.as_deref(),
            Some("model produced no changes")
        );

        let error = initialize_checkpoint(path).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[tokio::test]
    async fn resumed_results_skip_completed_cases_and_reject_mismatched_checkpoints() {
        let case = EvalCase {
            id: "case-1".to_string(),
            description: String::new(),
            setup: Setup::Empty,
            prompts: Vec::new(),
            judges: Vec::new(),
            timeout_secs: 0,
            tags: Vec::new(),
        };
        let result = failed_eval_result(
            case.id.clone(),
            "session-1".to_string(),
            "preserved failure".to_string(),
            "preserved error".to_string(),
            42,
        );
        let runner = EvalRunner {
            config: EvalConfig::default(),
            server_addr: None,
            resumed_results: vec![result.clone()],
            _daemon_lease: None,
        };

        let report = runner.run_all(vec![case.clone()]).await.unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].session_id, "session-1");

        let duplicate_runner = EvalRunner {
            config: EvalConfig::default(),
            server_addr: None,
            resumed_results: vec![result.clone(), result],
            _daemon_lease: None,
        };
        let duplicate_error = duplicate_runner
            .run_all(vec![case.clone()])
            .await
            .unwrap_err();
        assert!(duplicate_error.to_string().contains("duplicate case"));

        let unknown_runner = EvalRunner {
            config: EvalConfig::default(),
            server_addr: None,
            resumed_results: vec![failed_eval_result(
                "case-2".to_string(),
                String::new(),
                String::new(),
                String::new(),
                0,
            )],
            _daemon_lease: None,
        };
        let unknown_error = unknown_runner.run_all(vec![case]).await.unwrap_err();
        assert!(unknown_error.to_string().contains("not present"));
    }

    #[test]
    fn aggregate_patch_budget_replaces_overflow_with_empty_prediction() {
        let mut retained = MAX_RETAINED_PATCH_BYTES - 2;
        let mut result = failed_eval_result(
            "case-1".to_string(),
            String::new(),
            "placeholder".to_string(),
            "placeholder".to_string(),
            0,
        );
        result.passed = true;
        result.swe_bench_prediction = Some(SweBenchPrediction {
            instance_id: "case-1".to_string(),
            model_name_or_path: "model".to_string(),
            model_patch: "abc".to_string(),
        });

        enforce_patch_budget(&mut result, &mut retained);

        assert!(!result.passed);
        assert_eq!(retained, MAX_RETAINED_PATCH_BYTES - 2);
        assert_eq!(
            result.swe_bench_prediction.unwrap().model_patch,
            String::new()
        );
        assert!(result.error.unwrap().contains("audit limit"));
    }

    #[tokio::test]
    async fn collect_case_metrics_reads_custom_storage_root_without_owner_lease_conflict() {
        use astrcode_core::{
            event::{
                DurableEvent, DurableEventPayload, PersistedSystemPrompt, SessionStarted,
                SystemPromptSource, TurnCompletionReason, TurnEndReason,
            },
            llm::{LlmInputTokenAccounting, LlmTokenUsage},
            tool::SessionToolSelection,
        };
        use astrcode_storage::{SessionEventJournal, testing::filesystem_session_repository};

        let storage_root = tempfile::tempdir().unwrap();
        let projects_base = storage_root.path().join("projects");
        // 模拟运行中的本地 server 持有该会话目录的 SessionOwnerLease。
        let live_server_repo = filesystem_session_repository(projects_base);
        let session_id = SessionId::from("eval-session-1");
        live_server_repo
            .create_session(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: storage_root.path().to_string_lossy().into_owned(),
                    model_id: "test-model".into(),
                    model_override: None,
                    parent: None,
                    tool_selection: SessionToolSelection::default(),
                    source_extension: None,
                    initial_system_prompt: PersistedSystemPrompt {
                        text: "sys".into(),
                        extra_system_prompt: None,
                        fingerprint: "fp".into(),
                        source: SystemPromptSource::default(),
                    },
                }),
            ))
            .await
            .unwrap();
        live_server_repo
            .append_events(vec![
                DurableEvent::session(session_id.clone(), DurableEventPayload::TurnStarted),
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::TokenUsageRecorded {
                        usage: LlmTokenUsage {
                            input_tokens: Some(400),
                            cached_input_tokens: Some(1_600),
                            cache_creation_input_tokens: Some(200),
                            input_accounting: Some(LlmInputTokenAccounting::Components),
                            output_tokens: Some(120),
                            ..Default::default()
                        },
                        model_context_window: 200_000,
                    },
                ),
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::TurnEnded {
                        reason: TurnEndReason::Completed {
                            finish_reason: TurnCompletionReason::Stop,
                        },
                    },
                ),
            ])
            .await
            .unwrap();

        let metrics =
            collect_case_metrics(session_id.as_str(), true, Some(storage_root.path())).await;
        assert_eq!(metrics.total_turns, 1);
        assert_eq!(metrics.finish_reason, "stop");
        assert_eq!(metrics.input_tokens, 2_200);
        assert_eq!(metrics.output_tokens, 120);
        assert_eq!(metrics.cached_input_tokens, 1_600);
        assert_eq!(metrics.cache_creation_input_tokens, 200);
        drop(live_server_repo);
    }

    #[test]
    fn instance_outcome_propagates_metrics_and_streaming_harness_verdict() {
        use swebench_instance::{InstanceOutcome, StreamingHarnessOutcome};

        let make_outcome = |has_patch, harness_outcome| InstanceOutcome {
            session_id: "s-1".into(),
            prediction: SweBenchPrediction {
                instance_id: "repo__proj-1".into(),
                model_name_or_path: "model".into(),
                model_patch: if has_patch {
                    "diff --git".into()
                } else {
                    String::new()
                },
            },
            has_patch,
            metrics: Metrics {
                total_turns: 3,
                input_tokens: 9_000,
                output_tokens: 450,
                compactions: 1,
                ..Metrics::default()
            },
            harness_outcome,
        };

        // 即使生成了 patch，只要官方 streaming harness 判定 unresolved，EvalResult.passed 必须为
        // false。
        let unresolved = instance_outcome_to_eval_result(
            "repo__proj-1".into(),
            make_outcome(true, Some(StreamingHarnessOutcome::Unresolved)),
            1234,
        );
        assert!(!unresolved.passed);
        assert_eq!(unresolved.metrics.total_turns, 3);
        assert_eq!(unresolved.metrics.input_tokens, 9_000);
        assert_eq!(unresolved.metrics.compactions, 1);

        let resolved = instance_outcome_to_eval_result(
            "repo__proj-1".into(),
            make_outcome(true, Some(StreamingHarnessOutcome::Resolved)),
            1234,
        );
        assert!(resolved.passed);
        assert!(resolved.error.is_none());

        let harness_err = instance_outcome_to_eval_result(
            "repo__proj-1".into(),
            make_outcome(
                true,
                Some(StreamingHarnessOutcome::Failed("docker err".into())),
            ),
            1234,
        );
        assert!(!harness_err.passed);
        assert_eq!(harness_err.error.as_deref(), Some("docker err"));

        // 未启用 streaming harness 时维持 has_patch 判定。
        let patch_only =
            instance_outcome_to_eval_result("repo__proj-1".into(), make_outcome(true, None), 1234);
        assert!(patch_only.passed);
        assert_eq!(patch_only.metrics.output_tokens, 450);
    }
}
