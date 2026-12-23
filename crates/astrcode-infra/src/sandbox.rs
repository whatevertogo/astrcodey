//! OS-native process sandbox primitives (macOS Seatbelt, Linux bubblewrap, Windows Restricted
//! Token).
//!
//! Pure platform containment with zero domain coupling: callers supply a concrete
//! [`OsSandboxPolicy`] and command specification, and the platform backend enforces kernel-level
//! boundaries with strict fail-closed semantics (never silently spawning unconfined when a
//! confined policy cannot be enforced).

pub mod linux;
pub mod seatbelt;
#[cfg(all(windows, feature = "sandbox"))]
pub mod windows;

use std::{ffi::OsString, fmt, io, path::PathBuf};

/// Filesystem confinement level enforced by the OS sandbox backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsSandboxMode {
    /// No filesystem writes anywhere except essential OS sinks (`/dev/null`).
    ReadOnly,
    /// Writes allowed only inside `working_dir`, `extra_writable_roots`, and a sandbox temp dir,
    /// excluding `protected_readonly_subpaths`.
    WorkspaceWrite,
}

/// Network confinement policy requested for sandboxed child processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsSandboxNetwork {
    /// Block outbound network access where supported by the OS backend.
    Disabled,
    /// Permit normal outbound network access.
    Unrestricted,
}

/// Concrete OS sandbox backend available on the current host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsSandboxBackendKind {
    MacOsSeatbelt,
    LinuxBubblewrap,
    WindowsRestrictedToken,
}

impl OsSandboxBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOsSeatbelt => "macos_seatbelt",
            Self::LinuxBubblewrap => "linux_bubblewrap",
            Self::WindowsRestrictedToken => "windows_restricted_token",
        }
    }
}

/// Host OS sandbox capability probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsSandboxProbe {
    pub available: bool,
    pub backend: Option<OsSandboxBackendKind>,
    pub enforces_filesystem_writes: bool,
    pub enforces_protected_subpaths: bool,
    pub enforces_denied_reads: bool,
    pub enforces_network_isolation: bool,
    pub detail: String,
}

/// Concrete OS confinement policy for a single subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsSandboxPolicy {
    pub mode: OsSandboxMode,
    pub network: OsSandboxNetwork,
    pub working_dir: PathBuf,
    pub extra_writable_roots: Vec<PathBuf>,
    pub protected_readonly_subpaths: Vec<PathBuf>,
    pub denied_read_paths: Vec<PathBuf>,
}

/// Platform-neutral command specification passed to an OS sandbox spawner.
#[derive(Debug, Clone)]
pub struct SandboxCommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub stdin_piped: bool,
}

/// Errors returned when probing or applying an OS process sandbox.
#[derive(Debug)]
pub enum OsSandboxError {
    /// No usable OS sandbox backend is available on this host (fail-closed).
    Unavailable(String),
    /// The supplied sandbox policy cannot be safely compiled or enforced.
    InvalidPolicy(String),
    /// Underlying OS/IO failure while configuring or spawning the sandboxed child.
    Io(io::Error),
}

impl fmt::Display for OsSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "OS sandbox unavailable: {msg}"),
            Self::InvalidPolicy(msg) => write!(f, "invalid sandbox policy: {msg}"),
            Self::Io(err) => write!(f, "OS sandbox I/O error: {err}"),
        }
    }
}

impl std::error::Error for OsSandboxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Unavailable(_) | Self::InvalidPolicy(_) => None,
        }
    }
}

impl From<io::Error> for OsSandboxError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Probe the current host for an enforceable OS process sandbox backend.
pub fn probe_os_sandbox() -> OsSandboxProbe {
    #[cfg(target_os = "macos")]
    {
        seatbelt::probe()
    }
    #[cfg(target_os = "linux")]
    {
        linux::probe()
    }
    #[cfg(windows)]
    {
        #[cfg(feature = "sandbox")]
        {
            windows::probe()
        }
        #[cfg(not(feature = "sandbox"))]
        {
            OsSandboxProbe {
                available: false,
                backend: None,
                enforces_filesystem_writes: false,
                enforces_protected_subpaths: false,
                enforces_denied_reads: false,
                enforces_network_isolation: false,
                detail: "Windows OS sandbox disabled at compile time (enable \
                         `astrcode-infra/sandbox` feature)"
                    .into(),
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        OsSandboxProbe {
            available: false,
            backend: None,
            enforces_filesystem_writes: false,
            enforces_protected_subpaths: false,
            enforces_denied_reads: false,
            enforces_network_isolation: false,
            detail: format!(
                "no OS process sandbox backend implemented for target OS `{}`",
                std::env::consts::OS
            ),
        }
    }
}

/// Build a wrapped `(program, args)` pair on Unix platforms that execute commands through a
/// confinement launcher (`sandbox-exec` on macOS, `bwrap` on Linux).
#[cfg(unix)]
pub fn build_unix_confined_invocation(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<(OsString, Vec<OsString>), OsSandboxError> {
    #[cfg(target_os = "macos")]
    {
        seatbelt::build_invocation(policy, spec)
    }
    #[cfg(target_os = "linux")]
    {
        linux::build_invocation(policy, spec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (policy, spec);
        Err(OsSandboxError::Unavailable(format!(
            "no Unix OS sandbox backend for `{}`",
            std::env::consts::OS
        )))
    }
}

/// Heuristically detect whether a non-zero child exit looks like an OS sandbox denial.
pub fn looks_like_sandbox_denial(stderr: &str, exit_code: Option<i32>) -> bool {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("operation not permitted")
        || lower.contains("read-only file system")
        || lower.contains("access is denied")
        || lower.contains("unauthorizedaccessexception")
        || lower.contains("permission denied")
        || lower.contains("sandbox")
            && (lower.contains("denied")
                || lower.contains("blocked")
                || lower.contains("violation"))
    {
        return true;
    }
    // Windows ERROR_ACCESS_DENIED (5) surfaced directly as exit code by some utilities.
    #[cfg(windows)]
    if exit_code == Some(5) {
        return true;
    }
    let _ = exit_code;
    false
}
