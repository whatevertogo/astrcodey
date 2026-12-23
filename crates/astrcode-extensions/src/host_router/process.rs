//! 受并发、时间和输出上限约束的扩展子进程执行器。

use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};

use astrcode_core::{sandbox::SandboxPolicy, tool::access::ResourceLease};
use astrcode_extension_sdk::{
    host::{
        HOST_PROCESS_DEFAULT_TIMEOUT_MS, HOST_PROCESS_MAX_TIMEOUT_MS, HostOperation,
        HostProcessOutput, HostProcessRequest,
        internal::{HostOperationGroup, operations},
    },
    wire::{ErrorPayload, WireErrorCode},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, SemaphorePermit},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{
    HostPayload, InvokeContext, acknowledgement,
    path::canonicalize_host_path,
    process_handles::{ProcessHandleStore, into_utf8_lossy},
    route_ops, run_blocking_io,
};
use crate::process_supervision::{SupervisedChild, SupervisedCommand};

const MAX_CONCURRENT_PROCESSES: usize = 8;
const MAX_STREAM_BYTES: usize = 1024 * 1024;
const MAX_COMBINED_BYTES: usize = 1024 * 1024;
const TERMINATION_GRACE: Duration = Duration::from_secs(2);

const NONINTERACTIVE_ENV: &[(&str, &str)] = &[
    ("PAGER", "cat"),
    ("MANPAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("TERM", "dumb"),
    ("PIP_PROGRESS_BAR", "off"),
];
const SECRET_ENV_EXACT: &[&str] = &[
    "DATABASE_URL",
    "REDIS_URL",
    "MONGO_URI",
    "MONGODB_URI",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AZURE_CLIENT_SECRET",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "DEEPSEEK_API_KEY",
    "BRAVE_API_KEY",
    "SERPER_API_KEY",
    "STRIPE_API_KEY",
    "STRIPE_SECRET_KEY",
    "SLACK_BOT_TOKEN",
    "TELEGRAM_BOT_TOKEN",
    "DISCORD_TOKEN",
];
const SECRET_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_APIKEY",
    "_SECRET",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_PASSWORD",
    "_PASSWD",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_TOKEN",
    "_COOKIE",
    "_SESSION_KEY",
];
const SECRET_ENV_PREFIXES: &[&str] = &[
    "AWS_SECRET_",
    "OPENAI_API_",
    "ANTHROPIC_API_",
    "DEEPSEEK_API_",
    "GEMINI_API_",
];

pub(super) struct ProcessGroup {
    runner: ProcessRunner,
    handles: ProcessHandleStore,
    default_working_dir: Option<String>,
}

impl ProcessGroup {
    pub(super) fn new(default_working_dir: Option<String>) -> Self {
        Self {
            runner: ProcessRunner::default(),
            handles: ProcessHandleStore::default(),
            default_working_dir,
        }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        let working_dir = context
            .working_dir
            .as_deref()
            .or(self.default_working_dir.as_deref());
        let sandbox = context.resource_lease.as_ref().map(ResourceLease::sandbox);
        let sandbox_fingerprint = sandbox.map(SandboxPolicy::fingerprint);
        if operation == HostOperation::ProcessSpawn {
            return super::dispatch_op::<operations::ProcessSpawn, _>(input, |request| {
                self.runner
                    .spawn(request, working_dir, sandbox, context.cancel_token.as_ref())
            })
            .await;
        }
        let session_id = context.require_session_id(operation)?;
        let extension_instance_id = context.extension_instance_id;
        route_ops!(
            operation,
            input,
            HostOperationGroup::Process,
            ProcessStart => operations::ProcessStart => |request| {
                self.handles.start(
                    request,
                    working_dir,
                    sandbox,
                    session_id,
                    extension_instance_id,
                    context.cancel_token.as_ref(),
                )
            },
            ProcessRead => operations::ProcessRead => |request| {
                self.handles.read(
                    request,
                    session_id,
                    extension_instance_id,
                    sandbox_fingerprint,
                    context.cancel_token.as_ref(),
                )
            },
            ProcessInput => operations::ProcessInput => |request| async move {
                self.handles
                    .input(
                        request,
                        session_id,
                        extension_instance_id,
                        sandbox_fingerprint,
                        context.cancel_token.as_ref(),
                    )
                    .await?;
                Ok(acknowledgement())
            },
            ProcessStatus => operations::ProcessStatus => |request| async move {
                self.handles
                    .status(request, session_id, extension_instance_id)
            },
            ProcessPromote => operations::ProcessPromote => |request| async move {
                self.handles.promote(
                    request,
                    session_id,
                    extension_instance_id,
                    sandbox_fingerprint,
                )?;
                Ok(acknowledgement())
            },
            ProcessKill => operations::ProcessKill => |request| async move {
                self.handles
                    .kill(request, session_id, extension_instance_id)?;
                Ok(acknowledgement())
            },
            ProcessList => operations::ProcessList => |_| async move {
                Ok(self.handles.list(session_id, extension_instance_id))
            },
        )
    }

    pub(super) fn is_available(&self, working_dir: Option<&str>) -> bool {
        working_dir.is_some() || self.default_working_dir.is_some()
    }

    pub(super) fn cleanup_session(&self, session_id: &str) {
        self.handles.cleanup_session(session_id);
    }

    pub(super) fn cleanup_extension(&self, extension_instance_id: super::ExtensionInstanceId) {
        self.handles.cleanup_extension(extension_instance_id);
    }
}

struct ProcessRunner {
    permits: Semaphore,
}

impl Default for ProcessRunner {
    fn default() -> Self {
        Self {
            permits: Semaphore::new(MAX_CONCURRENT_PROCESSES),
        }
    }
}

impl ProcessRunner {
    async fn spawn(
        &self,
        request: HostProcessRequest,
        working_dir: Option<&str>,
        sandbox: Option<&SandboxPolicy>,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<HostProcessOutput, ErrorPayload> {
        let timeout = validated_timeout(request.timeout_ms)?;
        if request.command.trim().is_empty() {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "command must not be empty",
            ));
        }
        let deadline = Instant::now() + timeout;
        let _permit = self.acquire_permit(deadline, cancel_token).await?;
        let HostProcessRequest {
            command,
            args,
            cwd: relative_cwd,
            stdin,
            timeout_ms: _,
        } = request;
        let working_dir = working_dir.map(str::to_owned);
        let cwd =
            run_blocking_io(move || resolve_cwd(working_dir.as_deref(), relative_cwd.as_deref()))
                .await?;
        if let Some(policy) = sandbox
            && let Err(denial) = policy.check_read(&cwd)
        {
            return Err(ErrorPayload::new(
                WireErrorCode::SandboxDenied,
                denial.format_llm_error(),
            ));
        }
        ensure_spawn_active(deadline, cancel_token)?;

        let mut child = spawn_for_sandbox(&command, &args, &cwd, stdin.is_some(), sandbox).await?;
        let mut child_stdin = child.take_stdin();
        let mut stdout = take_pipe(child.take_stdout(), "stdout")?;
        let mut stderr = take_pipe(child.take_stderr(), "stderr")?;

        let write_stdin = async move {
            if let (Some(content), Some(mut pipe)) = (stdin, child_stdin.take())
                && let Err(error) = pipe.write_all(content.as_bytes()).await
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(ErrorPayload::new(
                    WireErrorCode::StdinFailed,
                    error.to_string(),
                ));
            }
            Ok::<(), ErrorPayload>(())
        };
        let collect_output = async {
            let mut stdout_bytes = Vec::new();
            let mut stderr_bytes = Vec::new();
            let mut combined = Vec::new();
            let mut stdout_truncated = false;
            let mut stderr_truncated = false;
            let mut combined_truncated = false;
            let mut stdout_buffer = [0_u8; 8192];
            let mut stderr_buffer = [0_u8; 8192];
            let mut stdout_open = true;
            let mut stderr_open = true;
            while stdout_open || stderr_open {
                tokio::select! {
                    read = read_if_open(&mut stdout, &mut stdout_buffer, stdout_open) => {
                        match read {
                            Ok(0) => stdout_open = false,
                            Ok(read) => {
                                stdout_truncated |= append_bounded(
                                    &mut stdout_bytes,
                                    &stdout_buffer[..read],
                                    MAX_STREAM_BYTES,
                                );
                                combined_truncated |= append_bounded(
                                    &mut combined,
                                    &stdout_buffer[..read],
                                    MAX_COMBINED_BYTES,
                                );
                            },
                            Err(error) => {
                                return Err(ErrorPayload::new(WireErrorCode::StdoutFailed, error.to_string()));
                            },
                        }
                    },
                    read = read_if_open(&mut stderr, &mut stderr_buffer, stderr_open) => {
                        match read {
                            Ok(0) => stderr_open = false,
                            Ok(read) => {
                                stderr_truncated |= append_bounded(
                                    &mut stderr_bytes,
                                    &stderr_buffer[..read],
                                    MAX_STREAM_BYTES,
                                );
                                combined_truncated |= append_bounded(
                                    &mut combined,
                                    &stderr_buffer[..read],
                                    MAX_COMBINED_BYTES,
                                );
                            },
                            Err(error) => {
                                return Err(ErrorPayload::new(WireErrorCode::StderrFailed, error.to_string()));
                            },
                        }
                    },
                }
            }
            Ok((
                stdout_bytes,
                stderr_bytes,
                combined,
                stdout_truncated,
                stderr_truncated,
                combined_truncated,
            ))
        };
        let collect = async {
            let ((), output) = tokio::try_join!(write_stdin, collect_output)?;
            let status = child.wait().await.map_err(|error| {
                ErrorPayload::new(WireErrorCode::ProcessFailed, error.to_string())
            })?;
            Ok::<_, ErrorPayload>((output, status))
        };

        let outcome = super::run_until_deadline(
            collect,
            deadline,
            cancel_token,
            || ErrorPayload::new(WireErrorCode::Timeout, "process timed out"),
            cancelled,
        )
        .await;
        match outcome {
            Ok((
                (stdout, stderr, combined, stdout_truncated, stderr_truncated, combined_truncated),
                status,
            )) => Ok(HostProcessOutput {
                status: status.code(),
                success: status.success(),
                stdout: into_utf8_lossy(stdout),
                stderr: into_utf8_lossy(stderr),
                combined: into_utf8_lossy(combined),
                stdout_truncated,
                stderr_truncated,
                combined_truncated,
            }),
            Err(error) => {
                let _ = child.terminate(TERMINATION_GRACE).await;
                Err(error)
            },
        }
    }

    async fn acquire_permit<'a>(
        &'a self,
        deadline: Instant,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<SemaphorePermit<'a>, ErrorPayload> {
        let acquire = async {
            self.permits.acquire().await.map_err(|_| {
                ErrorPayload::new(WireErrorCode::BackendUnavailable, "process runner stopped")
            })
        };
        super::run_until_deadline(
            acquire,
            deadline,
            cancel_token,
            || {
                ErrorPayload::new(
                    WireErrorCode::Timeout,
                    "process timed out waiting for capacity",
                )
            },
            cancelled,
        )
        .await
    }
}

async fn read_if_open<R>(reader: &mut R, buffer: &mut [u8], open: bool) -> std::io::Result<usize>
where
    R: AsyncReadExt + Unpin,
{
    if open {
        reader.read(buffer).await
    } else {
        std::future::pending().await
    }
}

pub(super) fn resolve_cwd(
    working_dir: Option<&str>,
    relative_cwd: Option<&str>,
) -> Result<std::path::PathBuf, ErrorPayload> {
    let root = working_dir.ok_or_else(|| {
        ErrorPayload::new(WireErrorCode::BackendUnavailable, "working_dir not set")
    })?;
    // 与文件工具一致：绝对路径按文件系统解析，相对路径仍限工作区内。
    let path = canonicalize_host_path(root, relative_cwd.unwrap_or("."))?;
    if !path.is_dir() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "process cwd must be an existing directory",
        ));
    }
    Ok(path)
}

pub(super) fn validated_timeout(timeout_ms: Option<u64>) -> Result<Duration, ErrorPayload> {
    let timeout_ms = timeout_ms.unwrap_or(HOST_PROCESS_DEFAULT_TIMEOUT_MS);
    if !(1..=HOST_PROCESS_MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("timeout_ms must be between 1 and {HOST_PROCESS_MAX_TIMEOUT_MS}"),
        ));
    }
    Ok(Duration::from_millis(timeout_ms))
}

fn ensure_spawn_active(
    deadline: Instant,
    cancel_token: Option<&CancellationToken>,
) -> Result<(), ErrorPayload> {
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(cancelled());
    }
    if Instant::now() >= deadline {
        return Err(ErrorPayload::new(
            WireErrorCode::Timeout,
            "process timed out",
        ));
    }
    Ok(())
}

fn append_bounded(target: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let accepted = limit.saturating_sub(target.len()).min(chunk.len());
    target.extend_from_slice(&chunk[..accepted]);
    accepted < chunk.len()
}

fn safe_child_env() -> impl Iterator<Item = (OsString, OsString)> {
    filter_safe_child_env(std::env::vars_os())
}

fn build_safe_child_env_vec() -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = safe_child_env().collect();
    for (key, value) in NONINTERACTIVE_ENV {
        let existing = env.iter_mut().find(|(k, _)| {
            if cfg!(windows) {
                k.to_string_lossy().eq_ignore_ascii_case(key)
            } else {
                k.as_os_str() == *key
            }
        });
        if let Some((_, val)) = existing {
            *val = OsString::from(value);
        } else {
            env.push((OsString::from(key), OsString::from(value)));
        }
    }
    env
}

pub(super) fn configure_process(command: &mut tokio::process::Command) {
    command.env_clear();
    for (key, value) in build_safe_child_env_vec() {
        command.env(key, value);
    }
}

/// Configures and spawns a supervised child, mapping spawn failure to a wire payload.
pub(super) fn spawn_supervised(
    command: tokio::process::Command,
) -> Result<SupervisedChild, ErrorPayload> {
    let mut command = command;
    configure_process(&mut command);
    SupervisedCommand::new(command)
        .spawn()
        .map_err(|error| ErrorPayload::new(WireErrorCode::SpawnFailed, error.to_string()))
}

/// Spawns a child process under `sandbox` when confined, or unconfined when `sandbox` is `None` or
/// `SandboxMode::FullAccess`. Enforces fail-closed semantics when `policy.fail_closed` is `true`.
pub(super) async fn spawn_for_sandbox(
    program: &str,
    args: &[String],
    cwd: &Path,
    stdin_piped: bool,
    sandbox: Option<&SandboxPolicy>,
) -> Result<SupervisedChild, ErrorPayload> {
    if let Some(policy) = sandbox
        && let Some(mut os_policy) = policy.to_os_policy()
    {
        if os_policy.working_dir.as_os_str().is_empty() {
            os_policy.working_dir = cwd.to_path_buf();
        }
        let spec = astrcode_infra::sandbox::SandboxCommandSpec {
            program: OsString::from(program),
            args: args.iter().map(OsString::from).collect(),
            cwd: cwd.to_path_buf(),
            env: build_safe_child_env_vec(),
            stdin_piped,
        };
        match SupervisedCommand::spawn_confined(&os_policy, &spec).await {
            Ok(child) => return Ok(child),
            Err(astrcode_infra::sandbox::OsSandboxError::Unavailable(message)) => {
                if policy.fail_closed {
                    return Err(ErrorPayload::new(
                        WireErrorCode::SandboxUnavailable,
                        format!("[SANDBOX_UNAVAILABLE] {message}"),
                    ));
                }
                tracing::warn!(
                    %message,
                    "OS sandbox backend unavailable and fail_closed=false; falling back to unconfined spawn"
                );
            },
            Err(astrcode_infra::sandbox::OsSandboxError::InvalidPolicy(message)) => {
                return Err(ErrorPayload::new(WireErrorCode::SandboxDenied, message));
            },
            Err(astrcode_infra::sandbox::OsSandboxError::Io(error)) => {
                return Err(ErrorPayload::new(
                    WireErrorCode::SpawnFailed,
                    error.to_string(),
                ));
            },
        }
    }

    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(if stdin_piped {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn_supervised(command)
}

pub(super) fn take_pipe<T>(pipe: Option<T>, stream: &str) -> Result<T, ErrorPayload> {
    pipe.ok_or_else(|| {
        ErrorPayload::new(
            WireErrorCode::ProcessFailed,
            format!("child {stream} pipe unavailable"),
        )
    })
}

fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_ENV_EXACT.contains(&upper.as_str())
        || SECRET_ENV_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
        || SECRET_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

fn filter_safe_child_env(
    environment: impl Iterator<Item = (OsString, OsString)>,
) -> impl Iterator<Item = (OsString, OsString)> {
    environment.filter(|(key, _)| key.to_str().is_some_and(|name| !is_secret_env_name(name)))
}

fn cancelled() -> ErrorPayload {
    ErrorPayload::new(WireErrorCode::Cancelled, "process cancelled")
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn spawn_checkpoint_rejects_cancellation_and_elapsed_deadline() {
        let token = CancellationToken::new();
        token.cancel();
        let cancelled = ensure_spawn_active(Instant::now() + Duration::from_secs(1), Some(&token))
            .expect_err("cancelled process must not spawn");
        assert_eq!(cancelled.code_enum(), Some(WireErrorCode::Cancelled));

        let timed_out = ensure_spawn_active(Instant::now() - Duration::from_secs(1), None)
            .expect_err("expired process must not spawn");
        assert_eq!(timed_out.code_enum(), Some(WireErrorCode::Timeout));
    }

    #[test]
    fn child_environment_preserves_toolchain_vars_and_strips_secrets_case_insensitively() {
        let input: Vec<(OsString, OsString)> = vec![
            ("Path".into(), "C:\\Windows".into()),
            ("SystemRoot".into(), "C:\\Windows".into()),
            ("ComSpec".into(), "C:\\Windows\\System32\\cmd.exe".into()),
            ("USERPROFILE".into(), "C:\\Users\\dev".into()),
            ("APPDATA".into(), "C:\\Users\\dev\\AppData\\Roaming".into()),
            ("CARGO_HOME".into(), "/home/dev/.cargo".into()),
            ("RUSTUP_HOME".into(), "/home/dev/.rustup".into()),
            ("HTTP_PROXY".into(), "http://127.0.0.1:7890".into()),
            ("SSH_AUTH_SOCK".into(), "/tmp/agent.sock".into()),
            ("OPENAI_API_KEY".into(), "sk-secret".into()),
            ("deepseek_api_key".into(), "sk-lower".into()),
            ("GH_TOKEN".into(), "ghp_secret".into()),
            ("my_service_secret".into(), "top-secret".into()),
            ("DB_PASSWORD".into(), "pw".into()),
            ("DATABASE_URL".into(), "postgres://u:p@host/db".into()),
            ("AWS_SESSION_TOKEN".into(), "tok".into()),
        ];

        let kept: Vec<String> = filter_safe_child_env(input.into_iter())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            kept,
            vec![
                "Path",
                "SystemRoot",
                "ComSpec",
                "USERPROFILE",
                "APPDATA",
                "CARGO_HOME",
                "RUSTUP_HOME",
                "HTTP_PROXY",
                "SSH_AUTH_SOCK",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_environment_is_bounded() {
        let key = OsString::from_vec(b"ASTRCODE_INVALID_ENV_\xff".to_vec());
        let inherited = filter_safe_child_env(
            vec![
                (key.clone(), "ignored".into()),
                ("PATH".into(), OsString::from_vec(b"/bin:\xff".to_vec())),
            ]
            .into_iter(),
        )
        .collect::<Vec<_>>();

        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].0, "PATH");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_output_while_writing_stdin() {
        let workspace = tempdir().expect("workspace");
        let mut request = HostProcessRequest::new("/bin/sh");
        request.args = vec![
            "-c".into(),
            "dd if=/dev/zero bs=131072 count=1 2>/dev/null; cat >/dev/null".into(),
        ];
        request.stdin = Some("x".repeat(128 * 1024));
        request.timeout_ms = Some(5_000);
        let output = ProcessRunner::default()
            .spawn(request, workspace.path().to_str(), None, None)
            .await
            .expect("process should not deadlock on full stdin and stdout pipes");

        assert!(output.success);
        assert_eq!(output.stdout.len(), 128 * 1024);
    }

    #[tokio::test]
    async fn executes_process_in_workspace() {
        let workspace = tempdir().expect("workspace");
        let runner = ProcessRunner::default();
        let mut request = HostProcessRequest::new("rustc");
        request.args = vec!["--version".into()];
        let output = runner
            .spawn(request, workspace.path().to_str(), None, None)
            .await
            .expect("rustc should run");

        assert!(output.success);
        assert!(output.stdout.contains("rustc"));
    }

    #[tokio::test]
    async fn rejects_cwd_outside_workspace() {
        let workspace = tempdir().expect("workspace");
        let runner = ProcessRunner::default();
        let mut request = HostProcessRequest::new("rustc");
        request.cwd = Some("..".into());
        let error = runner
            .spawn(request, workspace.path().to_str(), None, None)
            .await
            .expect_err("parent cwd must be rejected");

        assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawns_with_absolute_cwd_outside_workspace() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside cwd");
        let runner = ProcessRunner::default();
        let mut request = HostProcessRequest::new("/bin/sh");
        request.args = vec!["-c".into(), "pwd".into()];
        request.cwd = Some(outside.path().to_str().expect("utf-8 cwd").into());
        let output = runner
            .spawn(request, workspace.path().to_str(), None, None)
            .await
            .expect("absolute cwd outside the workspace must be allowed");

        assert!(output.success);
        let expected = outside.path().canonicalize().expect("canonical cwd");
        assert!(
            output
                .stdout
                .contains(expected.to_str().expect("utf-8 path")),
            "stdout: {:?}",
            output.stdout
        );
    }
}
