//! Pure-SDK Git worktree isolation for parallel write-capable subagents.

use std::path::PathBuf;

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext},
    host::{HostError, HostProcessOutput, HostProcessRequest, ProcessClient},
};

const GIT_CMD_TIMEOUT_MS: u64 = 15_000;

/// Active detached Git worktree created for one subagent invocation.
pub(super) struct SubagentWorktree {
    repo_root: String,
    path: String,
    base_commit: String,
}

/// Summary of worktree state collected after a synchronous subagent finishes.
pub(super) struct WorktreeOutcome {
    pub path: String,
    pub removed_clean: bool,
    pub status: String,
    pub diff_stat: String,
}

impl SubagentWorktree {
    pub(super) fn path(&self) -> &str {
        &self.path
    }

    /// Creates a detached worktree at `<session_data_dir>/worktrees/agent-<id>` from current
    /// `HEAD`.
    pub(super) async fn create(ctx: &ToolContext) -> Result<Self, ExtensionError> {
        let process = ctx.host().process()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();

        let top = run_git(&process, &working_dir, ["rev-parse", "--show-toplevel"]).await?;
        if !top.success {
            return Err(ExtensionError::invalid_input(
                format!(
                    "isolation='worktree' requires a Git repository: {}",
                    top.combined.trim()
                ),
                Some("run inside a Git repository or omit isolation='worktree'".into()),
            ));
        }
        let repo_root = top.stdout.trim().to_owned();
        if repo_root.is_empty() {
            return Err(ExtensionError::Internal(
                "git rev-parse --show-toplevel returned empty path".into(),
            ));
        }

        let head = run_git(&process, &repo_root, ["rev-parse", "HEAD"]).await?;
        let base_commit = head.stdout.trim().to_owned();
        if !head.success || base_commit.is_empty() {
            return Err(ExtensionError::Internal(format!(
                "failed to resolve HEAD commit before creating git worktree: {}",
                head.combined.trim()
            )));
        }

        let worktree_base = worktree_base_dir(ctx);
        let worktree_dir = worktree_base.join(format!("agent-{}", unique_worktree_suffix()));
        let worktree_path = worktree_dir.to_string_lossy().into_owned();

        let add = run_git(
            &process,
            &repo_root,
            ["worktree", "add", "--detach", &worktree_path, &base_commit],
        )
        .await?;
        if !add.success {
            return Err(ExtensionError::Internal(format!(
                "failed to create git worktree at {worktree_path}: {}",
                add.combined.trim()
            )));
        }

        Ok(Self {
            repo_root,
            path: worktree_path,
            base_commit,
        })
    }

    /// Removes the worktree unconditionally (used on spawn/submit error rollback).
    pub(super) async fn cleanup_best_effort(&self, ctx: &ToolContext) {
        let Ok(process) = ctx.host().process() else {
            return;
        };
        let _ = run_git(
            &process,
            &self.repo_root,
            ["worktree", "remove", "--force", &self.path],
        )
        .await;
    }

    /// Inspects modifications in the worktree; automatically removes it when completely clean.
    pub(super) async fn finalize(
        self,
        ctx: &ToolContext,
    ) -> Result<WorktreeOutcome, ExtensionError> {
        let process = ctx.host().process()?;
        let status_out = run_git(&process, &self.path, ["status", "--porcelain"]).await?;
        if !status_out.success {
            return Err(ExtensionError::Internal(format!(
                "git status failed in worktree {}: {}",
                self.path,
                status_out.combined.trim()
            )));
        }
        let head_out = run_git(&process, &self.path, ["rev-parse", "HEAD"]).await?;
        if !head_out.success {
            return Err(ExtensionError::Internal(format!(
                "git rev-parse HEAD failed in worktree {}: {}",
                self.path,
                head_out.combined.trim()
            )));
        }
        let current_head = head_out.stdout.trim();
        let has_new_commits = !current_head.is_empty() && current_head != self.base_commit;
        let mut status = status_out.stdout.trim().to_owned();
        if status.is_empty() && !has_new_commits {
            let remove = run_git(
                &process,
                &self.repo_root,
                ["worktree", "remove", "--force", &self.path],
            )
            .await;
            let removed_clean = remove.is_ok_and(|out| out.success);
            return Ok(WorktreeOutcome {
                path: self.path,
                removed_clean,
                status: String::new(),
                diff_stat: String::new(),
            });
        }

        let range = format!("{}..HEAD", self.base_commit);
        if has_new_commits {
            let log_out = run_git(&process, &self.path, ["log", "--oneline", &range]).await;
            let commits = log_out
                .ok()
                .filter(|out| out.success)
                .map(|out| out.stdout.trim().to_owned())
                .unwrap_or_default();
            let header = if commits.is_empty() {
                format!(
                    "Detached HEAD moved from {} to {current_head}",
                    self.base_commit
                )
            } else {
                format!("Commits since {}:\n{commits}", self.base_commit)
            };
            status = if status.is_empty() {
                header
            } else {
                format!("{header}\n{status}")
            };
        }

        let diff_out = if has_new_commits {
            run_git(&process, &self.path, ["diff", "--stat", &self.base_commit]).await
        } else {
            run_git(&process, &self.path, ["diff", "--stat"]).await
        };
        let diff_stat = diff_out
            .ok()
            .filter(|out| out.success)
            .map(|out| out.stdout.trim().to_owned())
            .unwrap_or_default();

        Ok(WorktreeOutcome {
            path: self.path,
            removed_clean: false,
            status,
            diff_stat,
        })
    }
}

async fn run_git<I, S>(
    process: &ProcessClient,
    cwd: &str,
    args: I,
) -> Result<HostProcessOutput, HostError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    process
        .spawn(HostProcessRequest {
            command: "git".into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: Some(cwd.to_owned()),
            stdin: None,
            timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
        })
        .await
}

fn worktree_base_dir(ctx: &ToolContext) -> PathBuf {
    if let Ok(session_dir) = ctx.paths().require_session_data_dir() {
        return session_dir.join("worktrees");
    }
    std::env::temp_dir().join("astrcode-worktrees")
}

fn unique_worktree_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{}-{}-{seq}", std::process::id(), nanos)
}
