//! Judge 判定系统 — trait 定义与内置 judges。

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crate::{
    case::JudgeConfig, git::isolated_git_command, metrics::Metrics, report::SweBenchPrediction,
};

/// 判定上下文。
pub struct JudgeContext<'a> {
    pub work_dir: &'a Path,
    pub metrics: &'a Metrics,
}

/// 判定结果。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail { reason: String },
    Partial { score: f64, reason: String },
}

impl Verdict {
    pub fn is_pass(&self) -> bool {
        matches!(self, Self::Pass)
    }
}

/// 执行所有 judges，返回判定结果列表及可选的 SWE-bench prediction。
pub async fn evaluate_judges(
    configs: &[JudgeConfig],
    ctx: &JudgeContext<'_>,
) -> (Vec<Verdict>, Option<SweBenchPrediction>) {
    let mut verdicts = Vec::with_capacity(configs.len());
    let mut prediction = None;
    for config in configs {
        let (verdict, case_prediction) = evaluate_single(config, ctx).await;
        if let Some(case_prediction) = case_prediction {
            prediction = Some(case_prediction);
        }
        verdicts.push(verdict);
    }
    (verdicts, prediction)
}

async fn evaluate_single(
    config: &JudgeConfig,
    ctx: &JudgeContext<'_>,
) -> (Verdict, Option<SweBenchPrediction>) {
    match config {
        JudgeConfig::Command {
            command,
            expect_exit_code,
        } => (
            evaluate_command(command, expect_exit_code.unwrap_or(0), ctx.work_dir).await,
            None,
        ),
        JudgeConfig::FileContains {
            path,
            contains,
            not_contains,
        } => (
            evaluate_file_contains(
                ctx.work_dir,
                path,
                contains.as_deref(),
                not_contains.as_deref(),
            ),
            None,
        ),
        JudgeConfig::FileExists { path, exists } => {
            (evaluate_file_exists(ctx.work_dir, path, *exists), None)
        },
        JudgeConfig::EventLog { condition } => (evaluate_event_log(condition, ctx.metrics), None),
        JudgeConfig::SweBenchPatch { instance_id } => {
            evaluate_swe_bench_patch(ctx.work_dir, instance_id).await
        },
    }
}

// ─── CommandJudge ────────────────────────────────────────────────────────

const COMMAND_JUDGE_TIMEOUT: Duration = Duration::from_secs(60);

async fn evaluate_command(command: &str, expect_exit_code: i32, work_dir: &Path) -> Verdict {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut cmd = tokio::process::Command::new(shell);
    cmd.args([flag, command])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let result = match tokio::time::timeout(COMMAND_JUDGE_TIMEOUT, cmd.output()).await {
        Ok(result) => result,
        Err(_) => {
            return Verdict::Fail {
                reason: format!(
                    "command timed out after {}s",
                    COMMAND_JUDGE_TIMEOUT.as_secs()
                ),
            };
        },
    };
    match result {
        Ok(output) => {
            let code = output.status.code().unwrap_or(-1);
            if code == expect_exit_code {
                Verdict::Pass
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Verdict::Fail {
                    reason: format!(
                        "command exited with {code} (expected {expect_exit_code}): {stderr}"
                    ),
                }
            }
        },
        Err(e) => Verdict::Fail {
            reason: format!("command execution failed: {e}"),
        },
    }
}

// ─── FileContainsJudge ───────────────────────────────────────────────────

fn evaluate_file_contains(
    work_dir: &Path,
    file_path: &str,
    contains: Option<&str>,
    not_contains: Option<&str>,
) -> Verdict {
    let full_path = work_dir.join(file_path);
    let content = match std::fs::read_to_string(&full_path) {
        Ok(c) => c,
        Err(e) => {
            return Verdict::Fail {
                reason: format!("cannot read {file_path}: {e}"),
            };
        },
    };

    if let Some(expected) = contains
        && !content.contains(expected)
    {
        return Verdict::Fail {
            reason: format!("{file_path} does not contain '{expected}'"),
        };
    }
    if let Some(unexpected) = not_contains
        && content.contains(unexpected)
    {
        return Verdict::Fail {
            reason: format!("{file_path} contains forbidden text '{unexpected}'"),
        };
    }
    Verdict::Pass
}

// ─── FileExistsJudge ─────────────────────────────────────────────────────

fn evaluate_file_exists(work_dir: &Path, file_path: &str, should_exist: bool) -> Verdict {
    let full_path = work_dir.join(file_path);
    let exists = full_path.exists();
    if exists == should_exist {
        Verdict::Pass
    } else if should_exist {
        Verdict::Fail {
            reason: format!("{file_path} does not exist"),
        }
    } else {
        Verdict::Fail {
            reason: format!("{file_path} exists but should not"),
        }
    }
}

// ─── EventLogJudge ───────────────────────────────────────────────────────

fn compare_usize(actual: usize, op: &str, expected: usize) -> Result<bool, String> {
    match op {
        "<" => Ok(actual < expected),
        "<=" => Ok(actual <= expected),
        "==" => Ok(actual == expected),
        ">" => Ok(actual > expected),
        ">=" => Ok(actual >= expected),
        _ => Err(format!("unknown operator: {op}")),
    }
}

/// 简单条件表达式：
/// - "errors < N" / "errors <= N" / "errors == 0"
/// - "no_tool <name>"
/// - "tool_count <name> <= N"
fn evaluate_event_log(condition: &str, metrics: &Metrics) -> Verdict {
    // 远端 server 或未读取到本机事件日志时 metrics 保持默认值，此时跳过判定以免误判。
    if metrics.total_turns == 0 && metrics.errors == 0 && metrics.tool_calls.is_empty() {
        return Verdict::Partial {
            score: 0.0,
            reason: format!(
                "event_log judge skipped: metrics not populated (condition: {condition})"
            ),
        };
    }

    let parts: Vec<&str> = condition.split_whitespace().collect();

    match parts.as_slice() {
        ["errors", op, n] => {
            let n: usize = match n.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Verdict::Fail {
                        reason: format!("invalid condition: {condition}"),
                    };
                },
            };
            match compare_usize(metrics.errors, op, n) {
                Ok(true) => Verdict::Pass,
                Ok(false) => Verdict::Fail {
                    reason: format!(
                        "errors condition failed: {} errors, expected {op} {n}",
                        metrics.errors
                    ),
                },
                Err(reason) => Verdict::Fail { reason },
            }
        },
        ["no_tool", name] => {
            if metrics.tool_calls.contains_key(*name) {
                Verdict::Fail {
                    reason: format!("tool '{name}' was called but should not have been"),
                }
            } else {
                Verdict::Pass
            }
        },
        ["tool_count", name, op, n] => {
            let n: usize = match n.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Verdict::Fail {
                        reason: format!("invalid condition: {condition}"),
                    };
                },
            };
            let count = metrics.tool_calls.get(*name).copied().unwrap_or(0);
            match compare_usize(count, op, n) {
                Ok(true) => Verdict::Pass,
                Ok(false) => Verdict::Fail {
                    reason: format!(
                        "tool_count condition failed: {name} called {count} times, expected {op} \
                         {n}"
                    ),
                },
                Err(reason) => Verdict::Fail { reason },
            }
        },
        _ => Verdict::Fail {
            reason: format!("unrecognized event_log condition: {condition}"),
        },
    }
}

// ─── SWE-bench Prediction Judge ─────────────────────────────────────────

async fn evaluate_swe_bench_patch(
    work_dir: &Path,
    instance_id: &str,
) -> (Verdict, Option<SweBenchPrediction>) {
    let patch = match collect_model_patch(work_dir).await {
        Ok(patch) => patch,
        Err(e) => {
            return (
                Verdict::Fail {
                    reason: format!("cannot collect SWE-bench model patch: {e}"),
                },
                None,
            );
        },
    };

    if patch.trim().is_empty() {
        return (
            Verdict::Fail {
                reason: "SWE-bench model patch is empty".to_string(),
            },
            None,
        );
    }

    (
        Verdict::Pass,
        Some(SweBenchPrediction {
            instance_id: instance_id.to_string(),
            model_name_or_path: "astrcode-eval".to_string(),
            model_patch: patch,
        }),
    )
}

async fn collect_model_patch(work_dir: &Path) -> Result<String, std::io::Error> {
    let mut patch = run_git_capture(
        work_dir,
        &["diff", "--no-ext-diff", "--binary", "HEAD", "--"],
    )
    .await?;
    for path in collect_untracked_paths(work_dir).await? {
        let file_patch = run_git_capture_path(
            work_dir,
            &["diff", "--binary", "--no-index", "--", "/dev/null"],
            &path,
        )
        .await?;
        patch.push_str(&file_patch);
    }
    Ok(patch)
}

async fn collect_untracked_paths(work_dir: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let output = isolated_git_command()
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .current_dir(work_dir)
        .output()
        .await?;

    if !output.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }

    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|raw| !raw.is_empty())
        .map(|raw| PathBuf::from(String::from_utf8_lossy(raw).into_owned()))
        .collect())
}

async fn run_git_capture(work_dir: &Path, args: &[&str]) -> Result<String, std::io::Error> {
    let output = isolated_git_command()
        .args(args)
        .current_dir(work_dir)
        .output()
        .await?;

    if !output.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn run_git_capture_path(
    work_dir: &Path,
    args: &[&str],
    path: &Path,
) -> Result<String, std::io::Error> {
    let output = isolated_git_command()
        .args(args)
        .arg(path)
        .current_dir(work_dir)
        .output()
        .await?;

    let code = output.status.code().unwrap_or(-1);
    if output.status.success() || code == 1 {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }

    Err(std::io::Error::other(
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use super::*;

    #[tokio::test]
    async fn swe_bench_patch_prediction_includes_tracked_and_untracked_changes() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init"]);
        fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        run_git(dir.path(), &["add", "tracked.txt"]);
        run_git(
            dir.path(),
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "commit",
                "-m",
                "initial",
            ],
        );

        fs::write(dir.path().join("tracked.txt"), "after\n").unwrap();
        fs::write(dir.path().join("new.txt"), "new file\n").unwrap();

        let metrics = Metrics::default();
        let ctx = JudgeContext {
            work_dir: dir.path(),
            metrics: &metrics,
        };
        let (verdicts, prediction) = evaluate_judges(
            &[JudgeConfig::SweBenchPatch {
                instance_id: "repo__project-1".to_string(),
            }],
            &ctx,
        )
        .await;
        assert_eq!(verdicts.len(), 1);
        assert!(verdicts[0].is_pass());

        let prediction = prediction.unwrap();
        let patch = &prediction.model_patch;

        assert_eq!(prediction.instance_id, "repo__project-1");
        assert_eq!(prediction.model_name_or_path, "astrcode-eval");
        assert!(patch.contains("diff --git a/tracked.txt b/tracked.txt"));
        assert!(patch.contains("-before"));
        assert!(patch.contains("+after"));
        assert!(patch.contains("diff --git a/new.txt b/new.txt"));
        assert!(patch.contains("+new file"));

        let second_patch = collect_model_patch(dir.path()).await.unwrap();
        assert_eq!(second_patch, *patch);
    }

    #[test]
    fn event_log_judge_compares_counts_with_shared_operators() {
        let mut metrics = Metrics {
            total_turns: 1,
            errors: 1,
            ..Metrics::default()
        };
        metrics.tool_calls.insert("read".to_string(), 3);

        assert!(evaluate_event_log("errors <= 1", &metrics).is_pass());
        assert!(!evaluate_event_log("errors == 0", &metrics).is_pass());
        assert!(evaluate_event_log("tool_count read >= 3", &metrics).is_pass());
        assert!(evaluate_event_log("no_tool shell", &metrics).is_pass());
        assert!(matches!(
            evaluate_event_log("errors ~= 1", &metrics),
            Verdict::Fail { reason } if reason.contains("unknown operator: ~=")
        ));
    }

    fn run_git(work_dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(work_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn command_judge_runs_cross_platform_shell() {
        let dir = tempfile::tempdir().unwrap();
        let verdict = evaluate_command("echo ok", 0, dir.path()).await;
        assert!(verdict.is_pass(), "{verdict:?}");

        let failed = evaluate_command("exit 7", 0, dir.path()).await;
        assert!(
            matches!(&failed, Verdict::Fail { reason } if reason.contains("exited with 7")),
            "{failed:?}"
        );
    }
}
