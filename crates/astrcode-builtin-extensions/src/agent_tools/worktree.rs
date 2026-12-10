//! Pure-SDK Git worktree isolation for parallel write-capable subagents.

use std::path::PathBuf;

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext},
    host::HostProcessRequest,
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

        let top = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec!["rev-parse".into(), "--show-toplevel".into()],
                cwd: Some(working_dir.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await?;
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

        let head = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec!["rev-parse".into(), "HEAD".into()],
                cwd: Some(repo_root.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await?;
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

        let add = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec![
                    "worktree".into(),
                    "add".into(),
                    "--detach".into(),
                    worktree_path.clone(),
                    base_commit.clone(),
                ],
                cwd: Some(repo_root.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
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
        let _ = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec![
                    "worktree".into(),
                    "remove".into(),
                    "--force".into(),
                    self.path.clone(),
                ],
                cwd: Some(self.repo_root.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await;
    }

    /// Inspects modifications in the worktree; automatically removes it when completely clean.
    pub(super) async fn finalize(
        self,
        ctx: &ToolContext,
    ) -> Result<WorktreeOutcome, ExtensionError> {
        let process = ctx.host().process()?;
        let status_out = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec!["status".into(), "--porcelain".into()],
                cwd: Some(self.path.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await?;
        if !status_out.success {
            return Err(ExtensionError::Internal(format!(
                "git status failed in worktree {}: {}",
                self.path,
                status_out.combined.trim()
            )));
        }
        let head_out = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: vec!["rev-parse".into(), "HEAD".into()],
                cwd: Some(self.path.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await?;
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
            let remove = process
                .spawn(HostProcessRequest {
                    command: "git".into(),
                    args: vec![
                        "worktree".into(),
                        "remove".into(),
                        "--force".into(),
                        self.path.clone(),
                    ],
                    cwd: Some(self.repo_root.clone()),
                    stdin: None,
                    timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
                })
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
            let log_out = process
                .spawn(HostProcessRequest {
                    command: "git".into(),
                    args: vec!["log".into(), "--oneline".into(), range.clone()],
                    cwd: Some(self.path.clone()),
                    stdin: None,
                    timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
                })
                .await;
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

        let diff_args = if has_new_commits {
            vec!["diff".into(), "--stat".into(), self.base_commit]
        } else {
            vec!["diff".into(), "--stat".into()]
        };
        let diff_out = process
            .spawn(HostProcessRequest {
                command: "git".into(),
                args: diff_args,
                cwd: Some(self.path.clone()),
                stdin: None,
                timeout_ms: Some(GIT_CMD_TIMEOUT_MS),
            })
            .await;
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
