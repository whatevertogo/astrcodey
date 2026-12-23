//! Cross-platform ownership of a spawned child process tree (both unconfined and OS-sandboxed).

use std::{
    future::Future,
    io,
    pin::Pin,
    process::ExitStatus,
    task::{Context, Poll},
    time::Duration,
};

use astrcode_infra::sandbox::{OsSandboxError, OsSandboxPolicy, SandboxCommandSpec};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    process::{ChildStderr, ChildStdin, ChildStdout, Command},
};

const FORCE_KILL_WAIT: Duration = Duration::from_secs(2);

/// Unified async writer for a supervised child's stdin (standard pipe or Windows sandbox named
/// pipe).
pub(crate) enum ChildInput {
    Pipe(ChildStdin),
    #[cfg(windows)]
    Sandboxed(tokio::net::windows::named_pipe::NamedPipeServer),
}

impl ChildInput {
    pub(crate) fn into_pipe(self) -> Option<ChildStdin> {
        match self {
            Self::Pipe(pipe) => Some(pipe),
            #[cfg(windows)]
            Self::Sandboxed(_) => None,
        }
    }
}

impl AsyncWrite for ChildInput {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_write(cx, buf),
            #[cfg(windows)]
            Self::Sandboxed(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_flush(cx),
            #[cfg(windows)]
            Self::Sandboxed(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Pipe(pipe) => Pin::new(pipe).poll_shutdown(cx),
            #[cfg(windows)]
            Self::Sandboxed(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// Unified async reader for a supervised child's stdout or stderr.
pub(crate) enum ChildOutput {
    Stdout(ChildStdout),
    Stderr(ChildStderr),
    #[cfg(windows)]
    Sandboxed(tokio::net::windows::named_pipe::NamedPipeServer),
}

impl ChildOutput {
    pub(crate) fn into_stdout(self) -> Option<ChildStdout> {
        match self {
            Self::Stdout(pipe) => Some(pipe),
            Self::Stderr(_) => None,
            #[cfg(windows)]
            Self::Sandboxed(_) => None,
        }
    }
}

impl AsyncRead for ChildOutput {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Stdout(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Stderr(pipe) => Pin::new(pipe).poll_read(cx, buf),
            #[cfg(windows)]
            Self::Sandboxed(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct CreateNoWindow;

#[cfg(windows)]
impl process_wrap::tokio::CommandWrapper for CreateNoWindow {
    fn pre_spawn(
        &mut self,
        command: &mut Command,
        _core: &process_wrap::tokio::CommandWrap,
    ) -> io::Result<()> {
        // Must wrap after `JobObject`: `JobObject::pre_spawn` sets `CREATE_SUSPENDED` via
        // `Command::creation_flags` (which overwrites prior flags), so re-applying both preserves
        // job attachment while suppressing console window popups under `windows_subsystem =
        // "windows"`.
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        Ok(())
    }
}

/// A command configured so its child process tree remains owned by the host.
pub(crate) struct SupervisedCommand {
    #[cfg(windows)]
    inner: process_wrap::tokio::CommandWrap,
    #[cfg(not(windows))]
    inner: Command,
}

impl SupervisedCommand {
    pub(crate) fn new(command: Command) -> Self {
        #[cfg(not(windows))]
        let mut command = command;

        #[cfg(unix)]
        configure_unix_child(&mut command);

        #[cfg(windows)]
        {
            use process_wrap::tokio::{JobObject, KillOnDrop};

            let mut inner = process_wrap::tokio::CommandWrap::from(command);
            inner.wrap(KillOnDrop).wrap(JobObject).wrap(CreateNoWindow);
            Self { inner }
        }

        #[cfg(not(windows))]
        {
            command.kill_on_drop(true);
            Self { inner: command }
        }
    }

    pub(crate) fn spawn(mut self) -> io::Result<SupervisedChild> {
        #[cfg(windows)]
        {
            let inner = self.inner.spawn()?;
            Ok(SupervisedChild {
                inner: SupervisedChildInner::ProcessWrap(inner),
            })
        }

        #[cfg(not(windows))]
        {
            let inner = self.inner.spawn()?;
            #[cfg(unix)]
            let process_group_id = inner
                .id()
                .map(libc::pid_t::try_from)
                .transpose()
                .map_err(|_| io::Error::other("child process id exceeds pid_t"))?
                .filter(|pgid| *pgid > 1);
            Ok(SupervisedChild {
                inner,
                #[cfg(unix)]
                process_group_id,
                #[cfg(unix)]
                _sandbox_temp_dir: None,
            })
        }
    }

    /// Spawn a child confined under an OS-native sandbox (`sandbox-exec` on macOS, `bwrap` on
    /// Linux, `CreateRestrictedToken` + NTFS ACL + JobObject on Windows).
    pub(crate) async fn spawn_confined(
        policy: &OsSandboxPolicy,
        spec: &SandboxCommandSpec,
    ) -> Result<SupervisedChild, OsSandboxError> {
        #[cfg(windows)]
        {
            let child = astrcode_infra::sandbox::windows::spawn_sandboxed(policy, spec).await?;
            Ok(SupervisedChild {
                inner: SupervisedChildInner::Sandboxed(child),
            })
        }

        #[cfg(unix)]
        {
            use std::process::Stdio;

            let invocation = astrcode_infra::sandbox::build_unix_confined_invocation(policy, spec)?;
            let mut command = Command::new(invocation.program);
            command
                .args(invocation.args)
                .current_dir(&spec.cwd)
                .env_clear()
                .stdin(if spec.stdin_piped {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (key, value) in &spec.env {
                command.env(key, value);
            }
            for (key, value) in &invocation.env_overrides {
                command.env(key, value);
            }
            let mut child = Self::new(command).spawn().map_err(OsSandboxError::Io)?;
            child._sandbox_temp_dir = invocation.temp_dir;
            Ok(child)
        }

        #[cfg(not(any(windows, unix)))]
        {
            let _ = (policy, spec);
            Err(OsSandboxError::Unavailable(format!(
                "no OS sandbox backend implemented for `{}`",
                std::env::consts::OS
            )))
        }
    }
}

#[cfg(windows)]
enum SupervisedChildInner {
    ProcessWrap(Box<dyn process_wrap::tokio::ChildWrapper>),
    Sandboxed(astrcode_infra::sandbox::windows::WindowsSandboxedChild),
}

/// Owns the direct child and the platform process-tree primitive attached to it.
pub(crate) struct SupervisedChild {
    #[cfg(windows)]
    inner: SupervisedChildInner,
    #[cfg(not(windows))]
    inner: tokio::process::Child,
    #[cfg(unix)]
    process_group_id: Option<libc::pid_t>,
    #[cfg(unix)]
    _sandbox_temp_dir: Option<astrcode_infra::sandbox::SandboxTempDir>,
}

impl SupervisedChild {
    #[cfg(all(test, unix))]
    pub(crate) fn id(&self) -> Option<u32> {
        self.inner.id()
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildInput> {
        #[cfg(windows)]
        {
            match &mut self.inner {
                SupervisedChildInner::ProcessWrap(child) => {
                    child.stdin().take().map(ChildInput::Pipe)
                },
                SupervisedChildInner::Sandboxed(child) => {
                    child.take_stdin().map(ChildInput::Sandboxed)
                },
            }
        }

        #[cfg(not(windows))]
        {
            self.inner.stdin.take().map(ChildInput::Pipe)
        }
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildOutput> {
        #[cfg(windows)]
        {
            match &mut self.inner {
                SupervisedChildInner::ProcessWrap(child) => {
                    child.stdout().take().map(ChildOutput::Stdout)
                },
                SupervisedChildInner::Sandboxed(child) => {
                    child.take_stdout().map(ChildOutput::Sandboxed)
                },
            }
        }

        #[cfg(not(windows))]
        {
            self.inner.stdout.take().map(ChildOutput::Stdout)
        }
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildOutput> {
        #[cfg(windows)]
        {
            match &mut self.inner {
                SupervisedChildInner::ProcessWrap(child) => {
                    child.stderr().take().map(ChildOutput::Stderr)
                },
                SupervisedChildInner::Sandboxed(child) => {
                    child.take_stderr().map(ChildOutput::Sandboxed)
                },
            }
        }

        #[cfg(not(windows))]
        {
            self.inner.stderr.take().map(ChildOutput::Stderr)
        }
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(windows)]
        {
            match &mut self.inner {
                SupervisedChildInner::ProcessWrap(child) => child.wait().await,
                SupervisedChildInner::Sandboxed(child) => child.wait().await,
            }
        }

        #[cfg(not(windows))]
        {
            let status = self.inner.wait().await?;
            // Once the direct child is reaped its PID/PGID may be recycled by the OS; clear
            // `process_group_id` so subsequent `Drop` or `terminate` never signals an unrelated
            // group.
            #[cfg(unix)]
            {
                self.process_group_id = None;
            }
            Ok(status)
        }
    }

    /// Terminates the complete child process tree and waits for the direct child to be reaped.
    pub(crate) async fn terminate(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            self.terminate_unix(grace).await
        }

        #[cfg(windows)]
        {
            match &mut self.inner {
                SupervisedChildInner::ProcessWrap(child) => {
                    let _ = grace;
                    child.start_kill()?;
                    wait_with_timeout(child.wait(), FORCE_KILL_WAIT).await
                },
                SupervisedChildInner::Sandboxed(child) => child.terminate(grace).await,
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = grace;
            self.inner.start_kill()?;
            wait_with_timeout(self.inner.wait(), FORCE_KILL_WAIT).await
        }
    }

    #[cfg(unix)]
    async fn terminate_unix(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        let Some(process_group_id) = self.process_group_id else {
            return self.inner.wait().await;
        };

        signal_process_group(process_group_id, libc::SIGTERM)?;
        let deadline = tokio::time::Instant::now() + grace;
        let mut direct_status = None;
        loop {
            if direct_status.is_none() {
                direct_status = self.inner.try_wait()?;
            }
            if !process_group_exists(process_group_id) {
                self.process_group_id = None;
                return match direct_status {
                    Some(status) => Ok(status),
                    None => self.inner.wait().await,
                };
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        signal_process_group(process_group_id, libc::SIGKILL)?;
        self.process_group_id = None;
        match direct_status {
            Some(status) => Ok(status),
            None => wait_with_timeout(self.inner.wait(), FORCE_KILL_WAIT).await,
        }
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(process_group_id) = self.process_group_id.take() {
            let _ = signal_process_group(process_group_id, libc::SIGKILL);
        }

        #[cfg(windows)]
        match &mut self.inner {
            SupervisedChildInner::ProcessWrap(child) => {
                let _ = child.start_kill();
            },
            // `WindowsSandboxedChild::drop` terminates its owned JobObject automatically.
            SupervisedChildInner::Sandboxed(_) => {},
        }

        #[cfg(not(windows))]
        {
            let _ = self.inner.start_kill();
        }
    }
}

async fn wait_with_timeout<F>(wait: F, timeout: Duration) -> io::Result<ExitStatus>
where
    F: Future<Output = io::Result<ExitStatus>>,
{
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "child did not exit after kill"))?
}

#[cfg(unix)]
fn configure_unix_child(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.as_std_mut().process_group(0);

    #[cfg(target_os = "linux")]
    {
        // SAFETY: getpid has no preconditions.
        let parent_pid = unsafe { libc::getpid() };

        // SAFETY: only async-signal-safe libc calls run after fork and before exec.
        unsafe {
            command.as_std_mut().pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::raise(libc::SIGTERM);
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
}

#[cfg(unix)]
fn signal_process_group(process_group_id: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    if process_group_id <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal invalid process group id {process_group_id}"),
        ));
    }
    // SAFETY: `process_group_id > 1`, so `-process_group_id < -1` targets only this owned child
    // process group and can never invoke `kill(0, ...)` or `kill(-1, ...)`.
    let result = unsafe { libc::kill(-process_group_id, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(unix)]
fn process_group_exists(process_group_id: libc::pid_t) -> bool {
    if process_group_id <= 1 {
        return false;
    }
    // SAFETY: `process_group_id > 1` and signal 0 performs existence and permission checking
    // without delivering a signal.
    let result = unsafe { libc::kill(-process_group_id, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::process::Stdio;

    #[cfg(unix)]
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    async fn spawn_process_tree() -> (SupervisedChild, libc::pid_t) {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "sleep 30 & descendant=$!; printf '%s\\n' \"$descendant\"; wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = SupervisedCommand::new(command).spawn().unwrap();
        let child_pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
        let mut descendant = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            BufReader::new(child.take_stdout().unwrap()).read_line(&mut descendant),
        )
        .await
        .unwrap()
        .unwrap();
        let descendant_pid = descendant.trim().parse().unwrap();

        // SAFETY: both PIDs were reported by processes owned by this test.
        assert_eq!(unsafe { libc::getpgid(child_pid) }, child_pid);
        // SAFETY: both PIDs were reported by processes owned by this test.
        assert_eq!(unsafe { libc::getpgid(descendant_pid) }, child_pid);
        (child, descendant_pid)
    }

    #[cfg(unix)]
    async fn assert_process_exits(pid: libc::pid_t) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while process_exists(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("descendant process should exit");
    }

    #[cfg(unix)]
    fn process_exists(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 performs existence and permission checking without delivering a signal.
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_and_drop_kill_the_owned_process_group() {
        let (mut child, descendant_pid) = spawn_process_tree().await;
        child.terminate(Duration::from_millis(50)).await.unwrap();
        assert_process_exits(descendant_pid).await;

        let (child, descendant_pid) = spawn_process_tree().await;
        drop(child);
        assert_process_exits(descendant_pid).await;
    }
}
