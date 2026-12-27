//! Windows Restricted Token + per-workspace synthetic SID + NTFS ACL + JobObject sandbox
//! (inspired by `codex-rs/windows-sandbox-rs`).
//!
//! Confinement model:
//! - Derives a deterministic synthetic NT SID (`S-1-5-21-<6 SHA-256 words>`):
//!   - `ReadOnly`: fixed read-only SID that is never granted write ACEs on disk.
//!   - `WorkspaceWrite`: per-workspace SID derived from the canonical `working_dir` so workspace
//!     A's sandboxed process cannot write to workspace B even if both were previously sandboxed.
//! - Creates a primary restricted token via `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE |
//!   LUA_TOKEN | WRITE_RESTRICTED)` whose `SidsToRestrict` contains the sandbox SID, `RESTRICTED`
//!   (`S-1-5-12`), `Everyone` (`S-1-1-0`), and the caller's interactive Logon SID when present, and
//!   updates `TokenDefaultDacl` to include the sandbox SID and Logon SID so child DLLs and newly
//!   created kernel/filesystem objects initialize cleanly. Invariant: `Everyone` (`S-1-1-0`) cannot
//!   be omitted under `WRITE_RESTRICTED` because Windows `\Device\Null` (`NUL`, required by
//!   `cmd.exe > NUL`, `Stdio::null()`, `git`, `cargo`) and `.NET CLR` (`powershell.exe`, which
//!   fails startup with `HRESULT 0x80070005` without it) do not grant write access to `RESTRICTED`
//!   or `LogonSid`. To harden against world-writable directories, `ReadOnly` installs an explicit
//!   `DENY_ACCESS` write ACE for the read-only SID whenever `working_dir` grants write to
//!   `Everyone`, and `WorkspaceWrite` installs explicit `DENY_ACCESS` write ACEs for the workspace
//!   SID on `protected_readonly_subpaths` and nested `denied_read_paths` (explicit `DENY` overrides
//!   `Everyone` in Windows `SeAccessCheck`). External host directories explicitly granted
//!   `Everyone` write access remain a documented `WRITE_RESTRICTED` limitation; use the container
//!   sandbox when stricter isolation is required.
//! - Because Windows `WRITE_RESTRICTED` only evaluates `SidsToRestrict` on write access, this
//!   backend enforces write confinement and protected subpaths (`enforces_denied_reads = false`,
//!   `enforces_network_isolation = false`). Host workspace file tools still enforce
//!   `denied_read_paths`.
//! - In `WorkspaceWrite`, ensures the workspace SID has an inheritable `GRANT_ACCESS` write ACE on
//!   `working_dir`, `extra_writable_roots`, and a per-workspace sandbox temp directory, and
//!   installs explicit `DENY_ACCESS` write ACEs for that SID on existing
//!   `protected_readonly_subpaths` (`.git/hooks`, `.git/config`, `.astrcode`). Because the host
//!   user's normal token does not carry the synthetic workspace SID, host `git` and editor
//!   operations remain unaffected.
//! - Spawns the child suspended via `CreateProcessAsUserW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
//!   inheriting only its stdio handles (backed by parent-owned overlapped `NamedPipeServer`
//!   endpoints for non-blocking Tokio IOCP I/O), attaches a `JobObject` with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and resumes execution.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io,
    os::windows::{ffi::OsStrExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE,
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, TRUE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        AllocateAndInitializeSid,
        Authorization::{
            DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT,
            SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        },
        CONTAINER_INHERIT_ACE, CreateRestrictedToken, DACL_SECURITY_INFORMATION,
        DISABLE_MAX_PRIVILEGE, EqualSid, FreeSid, GetAce, GetAclInformation, GetTokenInformation,
        LUA_TOKEN, OBJECT_INHERIT_ACE, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES,
        SID_IDENTIFIER_AUTHORITY, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_QUERY, TokenDefaultDacl,
        TokenGroups, TokenLogonSid, WRITE_RESTRICTED,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY,
        FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
        GetFileInformationByHandle, OPEN_EXISTING, WRITE_DAC, WRITE_OWNER,
    },
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

use super::{
    OsSandboxBackendKind, OsSandboxError, OsSandboxMode, OsSandboxPolicy, OsSandboxProbe,
    SandboxCommandSpec,
};

const SECURITY_NT_NON_UNIQUE_RID: u32 = 21;
const SECURITY_RESTRICTED_CODE_RID: u32 = 12;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;
const FORCE_KILL_WAIT_MS: u32 = 2_000;
const READ_ONLY_SID_LABEL: &str = "astrcode:sandbox:readonly:v1";

static PIPE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Hash, PartialEq, Eq)]
struct AclCacheKey {
    path: PathBuf,
    file_id: (u32, u32, u32),
    sid_words: [u32; 6],
    deny: bool,
}

fn acl_cache() -> &'static Mutex<HashSet<AclCacheKey>> {
    static CACHE: OnceLock<Mutex<HashSet<AclCacheKey>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Returns `(volume_serial, file_index_high, file_index_low)` so recreated paths at the same
/// location never inherit stale ACL cache entries.
fn windows_file_identity(path: &Path) -> Option<(u32, u32, u32)> {
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16; `desired_access = 0` queries metadata without
    // requesting read/write access and `FILE_FLAG_BACKUP_SEMANTICS` allows opening directories.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let handle = OwnedWinHandle(handle);
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is valid and `info` is properly aligned writable storage.
    if unsafe { GetFileInformationByHandle(handle.raw(), &mut info) } == 0 {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

struct OwnedSid(*mut std::ffi::c_void);

// SAFETY: Windows SID buffers allocated by `AllocateAndInitializeSid` are immutable heap memory
// freed once via `FreeSid` on drop.
unsafe impl Send for OwnedSid {}
unsafe impl Sync for OwnedSid {}

impl Drop for OwnedSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `AllocateAndInitializeSid` and has not been freed.
            unsafe {
                FreeSid(self.0);
            }
        }
    }
}

struct OwnedWinHandle(HANDLE);

// SAFETY: Win32 kernel handles (`HANDLE`) are process-wide and safe to transfer across threads.
unsafe impl Send for OwnedWinHandle {}
unsafe impl Sync for OwnedWinHandle {}

impl OwnedWinHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned valid Win32 kernel handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct SharedProcessHandles {
    process: OwnedWinHandle,
    job: OwnedWinHandle,
}

/// A sandboxed Windows child process with async IOCP named-pipe stdio and JobObject tree
/// ownership.
pub struct WindowsSandboxedChild {
    handles: Arc<SharedProcessHandles>,
    stdin: Option<NamedPipeServer>,
    stdout: Option<NamedPipeServer>,
    stderr: Option<NamedPipeServer>,
    exited: Option<ExitStatus>,
}

impl WindowsSandboxedChild {
    pub fn take_stdin(&mut self) -> Option<NamedPipeServer> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<NamedPipeServer> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<NamedPipeServer> {
        self.stderr.take()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.exited {
            return Ok(status);
        }
        let handles = Arc::clone(&self.handles);
        let status = tokio::task::spawn_blocking(move || wait_process_blocking(&handles.process))
            .await
            .map_err(|err| io::Error::other(format!("sandbox wait task failed: {err}")))??;
        self.exited = Some(status);
        Ok(status)
    }

    pub async fn terminate(&mut self, _grace: Duration) -> io::Result<ExitStatus> {
        if let Some(status) = self.exited {
            return Ok(status);
        }
        terminate_job(&self.handles.job);
        let handles = Arc::clone(&self.handles);
        let status = tokio::task::spawn_blocking(move || {
            wait_process_timeout_blocking(&handles.process, FORCE_KILL_WAIT_MS)
        })
        .await
        .map_err(|err| io::Error::other(format!("sandbox terminate task failed: {err}")))??;
        self.exited = Some(status);
        Ok(status)
    }
}

impl Drop for WindowsSandboxedChild {
    fn drop(&mut self) {
        if self.exited.is_none() {
            terminate_job(&self.handles.job);
        }
    }
}

/// Probe Windows Restricted Token availability on the current host (cached process-wide).
pub(super) fn probe() -> OsSandboxProbe {
    static PROBE: OnceLock<OsSandboxProbe> = OnceLock::new();
    PROBE
        .get_or_init(|| match probe_restricted_token_support() {
            Ok(()) => OsSandboxProbe {
                available: true,
                backend: Some(OsSandboxBackendKind::WindowsRestrictedToken),
                enforces_filesystem_writes: true,
                enforces_protected_subpaths: true,
                enforces_denied_reads: false,
                enforces_network_isolation: false,
                detail: "Windows Restricted Token (WRITE_RESTRICTED + per-workspace capability \
                         SID NTFS ACL + JobObject; write-confined only)"
                    .into(),
            },
            Err(err) => OsSandboxProbe {
                available: false,
                backend: None,
                enforces_filesystem_writes: false,
                enforces_protected_subpaths: false,
                enforces_denied_reads: false,
                enforces_network_isolation: false,
                detail: format!("Windows Restricted Token probe failed: {err}"),
            },
        })
        .clone()
}

fn probe_restricted_token_support() -> Result<(), OsSandboxError> {
    let words = derive_sid_words(READ_ONLY_SID_LABEL);
    let sid = allocate_capability_sid(words)?;
    let _token = create_restricted_token_for_sid(&sid)?;
    Ok(())
}

struct PreparedWindowsSpawn {
    restricted_token: OwnedWinHandle,
    command_line: Vec<u16>,
    env_block: Vec<u16>,
    cwd_wide: Vec<u16>,
}

fn prepare_windows_spawn(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<PreparedWindowsSpawn, OsSandboxError> {
    let canonical_workspace = canonicalize_strip_verbatim(&policy.working_dir)?;
    let (sid_words, sandbox_temp_dir) = match policy.mode {
        OsSandboxMode::ReadOnly => (derive_sid_words(READ_ONLY_SID_LABEL), None),
        OsSandboxMode::WorkspaceWrite => {
            let label = format!(
                "astrcode:sandbox:workspace_write:v1:{}",
                canonical_workspace.to_string_lossy().to_ascii_lowercase()
            );
            let words = derive_sid_words(&label);
            let temp_dir = prepare_sandbox_temp_dir(&words)?;
            (words, Some(temp_dir))
        },
    };
    let capability_sid = allocate_capability_sid(sid_words)?;

    match policy.mode {
        OsSandboxMode::ReadOnly => {
            // If `working_dir` itself grants write to `Everyone`, explicitly deny writes for the
            // read-only SID so `Everyone` in `SidsToRestrict` cannot bypass `ReadOnly` inside the
            // workspace.
            let world_sid = allocate_world_sid()?;
            if dacl_grants_sid_write(&canonical_workspace, &world_sid)? {
                ensure_deny_write_acl(&canonical_workspace, &capability_sid, sid_words)?;
            }
            for protected in &policy.protected_readonly_subpaths {
                if protected.exists() {
                    let canon = canonicalize_strip_verbatim(protected)?;
                    if dacl_grants_sid_write(&canon, &world_sid)? {
                        ensure_deny_write_acl(&canon, &capability_sid, sid_words)?;
                    }
                }
            }
        },
        OsSandboxMode::WorkspaceWrite => {
            let mut writable_roots = vec![canonical_workspace.clone()];
            ensure_write_acl(&canonical_workspace, &capability_sid, sid_words)?;
            if let Some(temp_dir) = &sandbox_temp_dir {
                ensure_write_acl(temp_dir, &capability_sid, sid_words)?;
            }
            for extra in &policy.extra_writable_roots {
                if extra.exists() {
                    let canon = canonicalize_strip_verbatim(extra)?;
                    ensure_write_acl(&canon, &capability_sid, sid_words)?;
                    writable_roots.push(canon);
                }
            }
            for protected in &policy.protected_readonly_subpaths {
                if protected.exists() {
                    let canon = canonicalize_strip_verbatim(protected)?;
                    ensure_deny_write_acl(&canon, &capability_sid, sid_words)?;
                }
            }
            // `WRITE_RESTRICTED` does not evaluate `SidsToRestrict` on pure reads
            // (`enforces_denied_reads = false`), but if a sensitive path lives inside a writable
            // root (e.g. `$HOME` workspace), explicitly deny writes so the sandboxed child cannot
            // tamper with `~/.ssh` or `~/.aws`.
            for denied in &policy.denied_read_paths {
                if denied.exists() {
                    let canon = canonicalize_strip_verbatim(denied)?;
                    if writable_roots.iter().any(|root| canon.starts_with(root)) {
                        ensure_deny_write_acl(&canon, &capability_sid, sid_words)?;
                    }
                }
            }
        },
    }

    let restricted_token = create_restricted_token_for_sid(&capability_sid)?;
    let resolved_program = resolve_program_path(&spec.program, &spec.env);
    let command_line = build_windows_command_line(&resolved_program, &spec.args);
    let mut env = spec.env.clone();
    if let Some(temp_dir) = &sandbox_temp_dir {
        override_env_case_insensitive(&mut env, "TEMP", temp_dir.as_os_str());
        override_env_case_insensitive(&mut env, "TMP", temp_dir.as_os_str());
    }
    let env_block = build_unicode_env_block(&env)?;
    let cwd_wide = to_wide_null(canonicalize_strip_verbatim(&spec.cwd)?.as_os_str());
    Ok(PreparedWindowsSpawn {
        restricted_token,
        command_line,
        env_block,
        cwd_wide,
    })
}

/// Spawn a confined Windows child process under `policy`.
pub async fn spawn_sandboxed(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<WindowsSandboxedChild, OsSandboxError> {
    let policy_owned = policy.clone();
    let spec_owned = spec.clone();
    let prepared =
        tokio::task::spawn_blocking(move || prepare_windows_spawn(&policy_owned, &spec_owned))
            .await
            .map_err(|err| OsSandboxError::Io(io::Error::other(err.to_string())))??;

    let (stdout_server, stdout_child) = create_output_pipe("out").await?;
    let (stderr_server, stderr_child) = create_output_pipe("err").await?;
    let (stdin_server, stdin_child) = if spec.stdin_piped {
        let (srv, child) = create_input_pipe("in").await?;
        (Some(srv), child)
    } else {
        (None, open_nul_read_inheritable()?)
    };

    let handles =
        tokio::task::spawn_blocking(move || -> Result<SharedProcessHandles, OsSandboxError> {
            let mut inherit_handles = [stdin_child.raw(), stdout_child.raw(), stderr_child.raw()];
            let proc_info = spawn_with_restricted_token(
                prepared.restricted_token.raw(),
                &prepared.command_line,
                &prepared.env_block,
                &prepared.cwd_wide,
                &mut inherit_handles,
            )?;

            // Drop child ends in the parent immediately so pipe EOF fires cleanly when the child
            // exits.
            drop(stdin_child);
            drop(stdout_child);
            drop(stderr_child);

            let process_handle = OwnedWinHandle(proc_info.hProcess);
            let thread_handle = OwnedWinHandle(proc_info.hThread);
            let job_handle = create_kill_on_close_job()?;

            // SAFETY: `job_handle` and `process_handle` are valid owned handles; process is
            // suspended.
            let assigned =
                unsafe { AssignProcessToJobObject(job_handle.raw(), process_handle.raw()) };
            if assigned == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: `process_handle` is valid; terminate before failing so no suspended
                // orphan leaks.
                unsafe {
                    windows_sys::Win32::System::Threading::TerminateProcess(
                        process_handle.raw(),
                        1,
                    );
                }
                return Err(OsSandboxError::Io(err));
            }

            // SAFETY: `thread_handle` is the primary suspended thread of the newly created child
            // process.
            let resumed = unsafe { ResumeThread(thread_handle.raw()) };
            if resumed == u32::MAX {
                let err = io::Error::last_os_error();
                terminate_job(&job_handle);
                return Err(OsSandboxError::Io(err));
            }
            drop(thread_handle);

            Ok(SharedProcessHandles {
                process: process_handle,
                job: job_handle,
            })
        })
        .await
        .map_err(|err| OsSandboxError::Io(io::Error::other(err.to_string())))??;

    Ok(WindowsSandboxedChild {
        handles: Arc::new(handles),
        stdin: stdin_server,
        stdout: Some(stdout_server),
        stderr: Some(stderr_server),
        exited: None,
    })
}

fn derive_sid_words(label: &str) -> [u32; 6] {
    let digest = Sha256::digest(label.as_bytes());
    let mut words = [0_u32; 6];
    for (idx, word) in words.iter_mut().enumerate() {
        let offset = idx * 4;
        *word = u32::from_le_bytes([
            digest[offset],
            digest[offset + 1],
            digest[offset + 2],
            digest[offset + 3],
        ]);
    }
    words
}

fn win32_err(api: &str) -> OsSandboxError {
    let err = io::Error::last_os_error();
    OsSandboxError::Io(io::Error::new(err.kind(), format!("{api} failed: {err}")))
}

fn win32_status_err(api: &str, code: u32) -> OsSandboxError {
    let err = io::Error::from_raw_os_error(code as i32);
    OsSandboxError::Io(io::Error::new(err.kind(), format!("{api} failed: {err}")))
}

fn allocate_capability_sid(words: [u32; 6]) -> Result<OwnedSid, OsSandboxError> {
    // Use `SECURITY_NT_AUTHORITY` (`S-1-5-21-<6 SHA-256 words>`) rather than `S-1-15-3-...`:
    // `CreateRestrictedToken` rejects AppContainer capability SIDs (`S-1-15-*`) with
    // `ERROR_INVALID_PARAMETER` (87), whereas synthetic `S-1-5-21-*` SIDs are accepted by both
    // `CreateRestrictedToken(WRITE_RESTRICTED)` and NTFS DACLs.
    let authority = SID_IDENTIFIER_AUTHORITY {
        Value: [0, 0, 0, 0, 0, 5],
    };
    let mut sid: *mut std::ffi::c_void = ptr::null_mut();
    // SAFETY: `authority` is valid and `sid` receives a newly allocated SID freed via `FreeSid`.
    let ok = unsafe {
        AllocateAndInitializeSid(
            &authority,
            7,
            SECURITY_NT_NON_UNIQUE_RID,
            words[0],
            words[1],
            words[2],
            words[3],
            words[4],
            words[5],
            0,
            &mut sid,
        )
    };
    if ok == 0 || sid.is_null() {
        return Err(win32_err("AllocateAndInitializeSid"));
    }
    Ok(OwnedSid(sid))
}

fn allocate_restricted_code_sid() -> Result<OwnedSid, OsSandboxError> {
    let authority = SID_IDENTIFIER_AUTHORITY {
        Value: [0, 0, 0, 0, 0, 5],
    };
    let mut sid: *mut std::ffi::c_void = ptr::null_mut();
    // SAFETY: `S-1-5-12` (`RESTRICTED`) is a well-known NT SID freed via `FreeSid`.
    let ok = unsafe {
        AllocateAndInitializeSid(
            &authority,
            1,
            SECURITY_RESTRICTED_CODE_RID,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut sid,
        )
    };
    if ok == 0 || sid.is_null() {
        return Err(win32_err("AllocateAndInitializeSid(RESTRICTED)"));
    }
    Ok(OwnedSid(sid))
}

fn allocate_world_sid() -> Result<OwnedSid, OsSandboxError> {
    let authority = SID_IDENTIFIER_AUTHORITY {
        Value: [0, 0, 0, 0, 0, 1],
    };
    let mut sid: *mut std::ffi::c_void = ptr::null_mut();
    // SAFETY: `S-1-1-0` (`Everyone`) is a well-known SID freed via `FreeSid`.
    let ok = unsafe { AllocateAndInitializeSid(&authority, 1, 0, 0, 0, 0, 0, 0, 0, 0, &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(win32_err("AllocateAndInitializeSid(WORLD)"));
    }
    Ok(OwnedSid(sid))
}

fn create_restricted_token_for_sid(
    capability_sid: &OwnedSid,
) -> Result<OwnedWinHandle, OsSandboxError> {
    let mut current_token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the calling process.
    let opened = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut current_token,
        )
    };
    if opened == 0 {
        return Err(win32_err("OpenProcessToken"));
    }
    let current_token = OwnedWinHandle(current_token);

    let restricted_code_sid = allocate_restricted_code_sid()?;
    let world_sid = allocate_world_sid()?;
    let logon_buf = query_logon_sid_buffer(current_token.raw());
    // Invariant: `Everyone` (`S-1-1-0`) is required alongside `capability_sid`, `RESTRICTED`, and
    // `LogonSid` under `WRITE_RESTRICTED`: without it, `\Device\Null` (`NUL`, used by
    // `cmd.exe > NUL`, `Stdio::null()`, `git`, `cargo`) returns `ERROR_ACCESS_DENIED` and
    // `powershell.exe` (.NET CLR) fails initialization with `HRESULT 0x80070005`.
    let mut sids_to_restrict = vec![
        SID_AND_ATTRIBUTES {
            Sid: capability_sid.0,
            Attributes: 0,
        },
        SID_AND_ATTRIBUTES {
            Sid: restricted_code_sid.0,
            Attributes: 0,
        },
        SID_AND_ATTRIBUTES {
            Sid: world_sid.0,
            Attributes: 0,
        },
    ];
    if let Some((_, logon_sid)) = &logon_buf {
        sids_to_restrict.push(SID_AND_ATTRIBUTES {
            Sid: *logon_sid,
            Attributes: 0,
        });
    }

    let mut restricted: HANDLE = ptr::null_mut();
    // SAFETY: `current_token` is an open process token with `TOKEN_DUPLICATE`, and every SID
    // pointer in `sids_to_restrict` remains valid for the duration of this call (`capability_sid`,
    // `restricted_code_sid`, `world_sid`, and `logon_buf` outlive `CreateRestrictedToken`).
    let ok = unsafe {
        CreateRestrictedToken(
            current_token.raw(),
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN | WRITE_RESTRICTED,
            0,
            ptr::null(),
            0,
            ptr::null(),
            sids_to_restrict.len() as u32,
            sids_to_restrict.as_ptr(),
            &mut restricted,
        )
    };
    if ok == 0 {
        return Err(win32_err("CreateRestrictedToken"));
    }
    let restricted = OwnedWinHandle(restricted);
    grant_token_default_dacl(
        restricted.raw(),
        capability_sid.0,
        logon_buf.as_ref().map(|(_, sid)| *sid),
    )?;
    Ok(restricted)
}

fn grant_token_default_dacl(
    token: HANDLE,
    capability_sid: *mut std::ffi::c_void,
    logon_sid: Option<*mut std::ffi::c_void>,
) -> Result<(), OsSandboxError> {
    let mut needed = 0_u32;
    // SAFETY: Querying required buffer size for `TokenDefaultDacl`.
    unsafe {
        GetTokenInformation(token, TokenDefaultDacl, ptr::null_mut(), 0, &mut needed);
    }
    let mut buf = vec![0_u8; needed as usize];
    let existing_dacl = if needed > 0
        // SAFETY: `buf` is sized to `needed` bytes returned by `GetTokenInformation`.
        && unsafe {
            GetTokenInformation(
                token,
                TokenDefaultDacl,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } != 0
    {
        // SAFETY: `TokenDefaultDacl` writes a `TOKEN_DEFAULT_DACL` header into `buf`.
        unsafe { (*buf.as_ptr().cast::<TOKEN_DEFAULT_DACL>()).DefaultDacl }
    } else {
        ptr::null_mut()
    };

    let mut entries = vec![EXPLICIT_ACCESS_W {
        grfAccessPermissions: GENERIC_ALL,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: capability_sid.cast(),
        },
    }];
    if let Some(lsid) = logon_sid {
        entries.push(EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: 0,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: lsid.cast(),
            },
        });
    }

    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: `entries` references live SIDs and `existing_dacl` belongs to `buf` which is live.
    let status = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            existing_dacl,
            &mut new_dacl,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32_status_err(
            "SetEntriesInAclW(TokenDefaultDacl)",
            status,
        ));
    }

    let default_dacl = TOKEN_DEFAULT_DACL {
        DefaultDacl: new_dacl,
    };
    // SAFETY: `token` has `TOKEN_ADJUST_DEFAULT` and `new_dacl` is valid until freed below.
    let ok = unsafe {
        SetTokenInformation(
            token,
            TokenDefaultDacl,
            (&raw const default_dacl).cast(),
            std::mem::size_of::<TOKEN_DEFAULT_DACL>() as u32,
        )
    };
    let err = if ok == 0 {
        Some(win32_err("SetTokenInformation(TokenDefaultDacl)"))
    } else {
        None
    };
    if !new_dacl.is_null() {
        // SAFETY: `new_dacl` was allocated by `SetEntriesInAclW`.
        unsafe {
            LocalFree(new_dacl.cast());
        }
    }
    if let Some(err) = err {
        return Err(err);
    }
    Ok(())
}

fn query_logon_sid_buffer(token: HANDLE) -> Option<(Vec<u8>, *mut std::ffi::c_void)> {
    // Prefer `TokenGroups` scan for `SE_GROUP_LOGON_ID` (works on all Windows tokens), falling
    // back to `TokenLogonSid`.
    query_token_groups_logon_sid(token, TokenGroups)
        .or_else(|| query_token_groups_logon_sid(token, TokenLogonSid))
}

fn query_token_groups_logon_sid(
    token: HANDLE,
    info_class: i32,
) -> Option<(Vec<u8>, *mut std::ffi::c_void)> {
    let mut needed = 0_u32;
    // SAFETY: Passing null buffer with length 0 queries the required byte length.
    unsafe {
        GetTokenInformation(token, info_class, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0_u8; needed as usize];
    // SAFETY: `buf` has at least `needed` bytes and stays owned in the returned tuple so any SID
    // pointer inside it remains valid for the caller's lifetime.
    let ok = unsafe {
        GetTokenInformation(
            token,
            info_class,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: Both `TokenGroups` and `TokenLogonSid` write a `TOKEN_GROUPS` header into `buf`.
    let groups = unsafe { &*buf.as_ptr().cast::<TOKEN_GROUPS>() };
    let count = groups.GroupCount as usize;
    // SAFETY: `groups.Groups` contains `GroupCount` elements within the `needed`-byte buffer.
    let slice = unsafe { std::slice::from_raw_parts(groups.Groups.as_ptr(), count) };
    let sid = slice
        .iter()
        .find(|entry| (entry.Attributes & SE_GROUP_LOGON_ID) == SE_GROUP_LOGON_ID)
        .or_else(|| {
            (info_class == TokenLogonSid)
                .then(|| slice.first())
                .flatten()
        })
        .map(|entry| entry.Sid)?;
    if sid.is_null() {
        return None;
    }
    Some((buf, sid))
}

const ACCESS_ALLOWED_ACE_TYPE_BYTE: u8 = 0;

/// Returns `true` when `path`'s NTFS DACL contains an allow ACE granting any write/delete right to
/// `sid` (or has a NULL DACL, which grants full access to everyone).
fn dacl_grants_sid_write(path: &Path, sid: &OwnedSid) -> Result<bool, OsSandboxError> {
    let wide = to_wide_null(path.as_os_str());
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut sec_desc: *mut std::ffi::c_void = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated UTF-16; `sec_desc` is freed via `LocalFree` before return.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sec_desc,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32_status_err("GetNamedSecurityInfoW", status));
    }

    let write_mask = GENERIC_ALL
        | GENERIC_WRITE
        | FILE_WRITE_DATA
        | FILE_APPEND_DATA
        | FILE_ADD_FILE
        | FILE_ADD_SUBDIRECTORY
        | DELETE
        | FILE_DELETE_CHILD
        | WRITE_DAC
        | WRITE_OWNER;

    let mut grants_write = false;
    if dacl.is_null() {
        grants_write = true;
    } else {
        // SAFETY: `dacl` belongs to live `sec_desc`; querying `AclSizeInformation` fills `info`.
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok != 0 {
            for idx in 0..info.AceCount {
                let mut ace_ptr: *mut std::ffi::c_void = ptr::null_mut();
                // SAFETY: `idx < info.AceCount` and `dacl` is valid.
                if unsafe { GetAce(dacl, idx, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                    continue;
                }
                // SAFETY: Every ACE starts with `ACE_HEADER`; when `AceType ==
                // ACCESS_ALLOWED_ACE_TYPE` (`0`), the layout is `ACCESS_ALLOWED_ACE` with the
                // trustee SID starting at `SidStart`.
                let ace = unsafe { &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>() };
                if ace.Header.AceType == ACCESS_ALLOWED_ACE_TYPE_BYTE
                    && (ace.Mask & write_mask) != 0
                {
                    let ace_sid = (&raw const ace.SidStart)
                        .cast::<std::ffi::c_void>()
                        .cast_mut();
                    // SAFETY: Both `ace_sid` (inside live `sec_desc`) and `sid.0` are valid SIDs.
                    if unsafe { EqualSid(ace_sid, sid.0) } != 0 {
                        grants_write = true;
                        break;
                    }
                }
            }
        }
    }

    if !sec_desc.is_null() {
        // SAFETY: `sec_desc` was allocated by `GetNamedSecurityInfoW`.
        unsafe {
            LocalFree(sec_desc);
        }
    }
    Ok(grants_write)
}

fn ensure_cached_acl(
    path: &Path,
    sid_words: [u32; 6],
    deny: bool,
    apply_ace: impl FnOnce() -> Result<(), OsSandboxError>,
) -> Result<(), OsSandboxError> {
    let cache_key = windows_file_identity(path).map(|file_id| AclCacheKey {
        path: path.to_path_buf(),
        file_id,
        sid_words,
        deny,
    });
    if let Some(key) = &cache_key
        && acl_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    {
        return Ok(());
    }
    apply_ace()?;
    if let Some(key) = cache_key {
        acl_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key);
    }
    Ok(())
}

fn ensure_write_acl(
    path: &Path,
    sid: &OwnedSid,
    sid_words: [u32; 6],
) -> Result<(), OsSandboxError> {
    ensure_cached_acl(path, sid_words, false, || {
        apply_sid_ace(
            path,
            sid,
            GRANT_ACCESS,
            FILE_ALL_ACCESS,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )
    })
}

fn ensure_deny_write_acl(
    path: &Path,
    sid: &OwnedSid,
    sid_words: [u32; 6],
) -> Result<(), OsSandboxError> {
    ensure_cached_acl(path, sid_words, true, || {
        let inheritance = if path.is_dir() {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        apply_sid_ace(
            path,
            sid,
            DENY_ACCESS,
            FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER,
            inheritance,
        )
    })
}

fn apply_sid_ace(
    path: &Path,
    sid: &OwnedSid,
    access_mode: i32,
    permissions: u32,
    inheritance: u32,
) -> Result<(), OsSandboxError> {
    let wide = to_wide_null(path.as_os_str());
    let mut old_dacl: *mut ACL = ptr::null_mut();
    let mut sec_desc: *mut std::ffi::c_void = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated UTF-16; `sec_desc` is freed via `LocalFree` below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut old_dacl,
            ptr::null_mut(),
            &mut sec_desc,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32_status_err("GetNamedSecurityInfoW", status));
    }

    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: access_mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.0.cast(),
        },
    };
    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: `ea` references valid `sid.0` and `old_dacl` belongs to `sec_desc` which is still
    // live.
    let acl_status = unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) };
    if acl_status != ERROR_SUCCESS {
        if !sec_desc.is_null() {
            // SAFETY: `sec_desc` was allocated by `GetNamedSecurityInfoW`.
            unsafe {
                LocalFree(sec_desc);
            }
        }
        return Err(win32_status_err("SetEntriesInAclW", acl_status));
    }

    // SAFETY: `wide` and `new_dacl` are valid; `new_dacl` and `sec_desc` are freed immediately
    // after.
    let set_status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl,
            ptr::null_mut(),
        )
    };
    // SAFETY: `new_dacl` was allocated by `SetEntriesInAclW` and `sec_desc` by
    // `GetNamedSecurityInfoW`.
    unsafe {
        if !new_dacl.is_null() {
            LocalFree(new_dacl.cast());
        }
        if !sec_desc.is_null() {
            LocalFree(sec_desc);
        }
    }
    if set_status != ERROR_SUCCESS {
        return Err(win32_status_err("SetNamedSecurityInfoW", set_status));
    }
    Ok(())
}

fn prepare_sandbox_temp_dir(sid_words: &[u32; 6]) -> Result<PathBuf, OsSandboxError> {
    let base = std::env::temp_dir().join(format!(
        "astrcode-sbx-{:08x}{:08x}",
        sid_words[0], sid_words[1]
    ));
    std::fs::create_dir_all(&base)?;
    canonicalize_strip_verbatim(&base)
}

fn canonicalize_strip_verbatim(path: &Path) -> Result<PathBuf, OsSandboxError> {
    let canon = std::fs::canonicalize(path)?;
    if let Some(raw) = canon.to_str() {
        return Ok(PathBuf::from(crate::paths::strip_windows_verbatim_prefix(
            raw,
        )));
    }
    Ok(canon)
}

fn next_pipe_name(suffix: &str) -> String {
    let seq = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        r"\\.\pipe\astrcode-sbx-{}-{seq}-{suffix}",
        std::process::id()
    )
}

async fn create_output_pipe(
    suffix: &str,
) -> Result<(NamedPipeServer, OwnedWinHandle), OsSandboxError> {
    let name = next_pipe_name(suffix);
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .access_inbound(true)
        .access_outbound(false)
        .create(&name)?;
    let child_handle = open_inheritable_file(&name, GENERIC_WRITE)?;
    server.connect().await?;
    Ok((server, child_handle))
}

async fn create_input_pipe(
    suffix: &str,
) -> Result<(NamedPipeServer, OwnedWinHandle), OsSandboxError> {
    let name = next_pipe_name(suffix);
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .access_inbound(false)
        .access_outbound(true)
        .create(&name)?;
    let child_handle = open_inheritable_file(&name, GENERIC_READ)?;
    server.connect().await?;
    Ok((server, child_handle))
}

fn open_nul_read_inheritable() -> Result<OwnedWinHandle, OsSandboxError> {
    open_inheritable_file(r"\\.\NUL", GENERIC_READ)
}

fn open_inheritable_file(path: &str, access: u32) -> Result<OwnedWinHandle, OsSandboxError> {
    let wide = to_wide_null(OsStr::new(path));
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: TRUE,
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sa` is initialized for this call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(OsSandboxError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `handle` is a newly opened valid file/pipe handle.
    let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    if ok == 0 {
        let err = io::Error::last_os_error();
        // SAFETY: `handle` is valid and owned here.
        unsafe {
            CloseHandle(handle);
        }
        return Err(OsSandboxError::Io(err));
    }
    Ok(OwnedWinHandle(handle))
}

fn spawn_with_restricted_token(
    token: HANDLE,
    command_line: &[u16],
    env_block: &[u16],
    cwd_wide: &[u16],
    inherit_handles: &mut [HANDLE; 3],
) -> Result<PROCESS_INFORMATION, OsSandboxError> {
    let mut attr_size = 0usize;
    // SAFETY: Initial size query with null attribute list pointer.
    unsafe {
        InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
    }
    if attr_size == 0 {
        return Err(win32_err("InitializeProcThreadAttributeList(size)"));
    }
    let mut attr_buf = vec![0_u64; attr_size.div_ceil(std::mem::size_of::<u64>())];
    let attr_list = attr_buf.as_mut_ptr().cast();
    // SAFETY: `attr_buf` is 8-byte aligned and at least `attr_size` bytes long.
    if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) } == 0 {
        return Err(win32_err("InitializeProcThreadAttributeList"));
    }

    struct AttrListGuard(*mut std::ffi::c_void);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was successfully initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _guard = AttrListGuard(attr_list);

    // SAFETY: `inherit_handles` outlives `CreateProcessAsUserW` below.
    let updated = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit_handles.as_mut_ptr().cast(),
            std::mem::size_of_val(inherit_handles),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if updated == 0 {
        return Err(win32_err("UpdateProcThreadAttribute"));
    }

    // SAFETY: `STARTUPINFOEXW` is a plain C struct safe to zero-initialize.
    let mut startup_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup_ex.StartupInfo = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: inherit_handles[0],
        hStdOutput: inherit_handles[1],
        hStdError: inherit_handles[2],
        ..startup_ex.StartupInfo
    };
    startup_ex.lpAttributeList = attr_list;

    // `CreateProcessAsUserW` may mutate `lpCommandLine` in-place.
    let mut cmd_buf = command_line.to_vec();
    // SAFETY: `PROCESS_INFORMATION` is a plain C struct safe to zero-initialize.
    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;

    // SAFETY: All pointers remain valid through the call; `token` is a restricted version of the
    // caller's primary token and `startup_ex.StartupInfo.cb` is set to `sizeof(STARTUPINFOEXW)`.
    let ok = unsafe {
        CreateProcessAsUserW(
            token,
            ptr::null(),
            cmd_buf.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            TRUE,
            flags,
            env_block.as_ptr().cast(),
            cwd_wide.as_ptr(),
            &startup_ex.StartupInfo,
            &mut proc_info,
        )
    };
    if ok == 0 {
        return Err(win32_err("CreateProcessAsUserW"));
    }
    Ok(proc_info)
}

fn create_kill_on_close_job() -> Result<OwnedWinHandle, OsSandboxError> {
    // SAFETY: Creating an unnamed job object requires no preconditions.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(OsSandboxError::Io(io::Error::last_os_error()));
    }
    let job = OwnedWinHandle(job);
    // SAFETY: Plain C struct zero-initialization.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `job` is valid and `info` has exact size for `JobObjectExtendedLimitInformation`.
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(OsSandboxError::Io(io::Error::last_os_error()));
    }
    Ok(job)
}

fn terminate_job(job: &OwnedWinHandle) {
    // SAFETY: `job` is an owned valid job object handle.
    unsafe {
        TerminateJobObject(job.raw(), 1);
    }
}

fn wait_process_blocking(process: &OwnedWinHandle) -> io::Result<ExitStatus> {
    wait_process_timeout_blocking(process, u32::MAX)
}

fn wait_process_timeout_blocking(
    process: &OwnedWinHandle,
    timeout_ms: u32,
) -> io::Result<ExitStatus> {
    // SAFETY: `process` is an owned valid Win32 process handle.
    let wait = unsafe { WaitForSingleObject(process.raw(), timeout_ms) };
    if wait == WAIT_TIMEOUT {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "sandboxed child process did not exit after kill",
        ));
    }
    if wait != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut exit_code = 1_u32;
    // SAFETY: `process` has exited; reading its exit code writes into `exit_code`.
    if unsafe { GetExitCodeProcess(process.raw(), &mut exit_code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ExitStatus::from_raw(exit_code))
}

fn resolve_program_path(program: &OsStr, env: &[(OsString, OsString)]) -> OsString {
    let as_path = Path::new(program);
    if as_path.components().count() > 1 || as_path.is_absolute() {
        return program.to_os_string();
    }
    let path_var = env
        .iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var_os("PATH"));
    let pathext_var = env
        .iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATHEXT"))
        .map(|(_, v)| v.to_string_lossy().into_owned())
        .or_else(|| std::env::var("PATHEXT").ok())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let has_ext = as_path.extension().is_some();
    let exts: Vec<&str> = pathext_var
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(&paths) {
            if has_ext {
                let candidate = dir.join(program);
                if candidate.is_file() {
                    return candidate.into_os_string();
                }
            } else {
                for ext in &exts {
                    let mut name = program.to_os_string();
                    name.push(ext);
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return candidate.into_os_string();
                    }
                }
            }
        }
    }
    program.to_os_string()
}

fn override_env_case_insensitive(env: &mut Vec<(OsString, OsString)>, key: &str, value: &OsStr) {
    env.retain(|(existing_key, _)| !existing_key.to_string_lossy().eq_ignore_ascii_case(key));
    env.push((OsString::from(key), value.to_os_string()));
}

fn build_unicode_env_block(env: &[(OsString, OsString)]) -> Result<Vec<u16>, OsSandboxError> {
    let mut entries: Vec<(String, &OsStr, &OsStr)> = env
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().to_ascii_uppercase(),
                k.as_os_str(),
                v.as_os_str(),
            )
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut block = Vec::new();
    for (_, k, v) in entries {
        for unit in k.encode_wide() {
            if unit == 0 || unit == b'=' as u16 {
                return Err(OsSandboxError::InvalidPolicy(
                    "Windows sandbox environment key contains invalid NUL or '=' character".into(),
                ));
            }
            block.push(unit);
        }
        block.push(b'=' as u16);
        for unit in v.encode_wide() {
            if unit == 0 {
                return Err(OsSandboxError::InvalidPolicy(
                    "Windows sandbox environment value contains interior NUL character".into(),
                ));
            }
            block.push(unit);
        }
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn build_windows_command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    let mut line = Vec::new();
    let program_units: Vec<u16> = program.encode_wide().collect();
    crate::append_windows_escaped_arg(&mut line, &program_units);
    for arg in args {
        line.push(b' ' as u16);
        let units: Vec<u16> = arg.encode_wide().collect();
        crate::append_windows_escaped_arg(&mut line, &units);
    }
    line.push(0);
    line
}

fn to_wide_null(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::sandbox::OsSandboxNetwork;

    async fn run_cmd(policy: &OsSandboxPolicy, script: &str) -> (ExitStatus, String, String) {
        let spec = SandboxCommandSpec {
            program: OsString::from("powershell.exe"),
            args: vec![
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from(script),
            ],
            cwd: policy.working_dir.clone(),
            env: std::env::vars_os().collect(),
            stdin_piped: false,
        };
        let mut child = spawn_sandboxed(policy, &spec)
            .await
            .expect("spawn sandboxed powershell");
        let mut out_pipe = child.take_stdout().expect("stdout pipe");
        let mut err_pipe = child.take_stderr().expect("stderr pipe");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let read_fut = async {
            tokio::try_join!(
                out_pipe.read_to_end(&mut stdout),
                err_pipe.read_to_end(&mut stderr),
            )
        };
        tokio::time::timeout(Duration::from_secs(10), read_fut)
            .await
            .expect("pipe read timed out")
            .expect("read pipes");
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("child wait timed out")
            .expect("wait child");
        (
            status,
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        )
    }

    #[tokio::test]
    async fn windows_restricted_token_blocks_all_writes_in_readonly_mode() {
        let workspace = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Disabled,
            working_dir: workspace.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };

        let (status, stdout, stderr) = run_cmd(&policy, "Write-Output 'readonly-ok'").await;
        assert!(
            status.success(),
            "exit={:?} hex={:#x} stdout={stdout:?} stderr={stderr:?}",
            status.code(),
            status.code().unwrap_or(0)
        );
        assert!(stdout.contains("readonly-ok"), "stdout: {stdout}");

        let target_in = workspace.path().join("blocked.txt");
        let (status, _, stderr) = run_cmd(
            &policy,
            &format!(
                "Set-Content -Path '{}' -Value 'hacked' -ErrorAction Stop",
                target_in.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "read-only mode must block workspace write"
        );
        assert!(!target_in.exists(), "file must not be created: {stderr}");

        let target_out = outside.path().join("escaped.txt");
        let (status, _, _) = run_cmd(
            &policy,
            &format!(
                "Set-Content -Path '{}' -Value 'hacked' -ErrorAction Stop",
                target_out.display()
            ),
        )
        .await;
        assert!(!status.success(), "read-only mode must block outside write");
        assert!(!target_out.exists());
    }

    #[tokio::test]
    async fn windows_workspace_write_allows_workspace_blocks_outside_and_protected_subpaths() {
        let workspace = tempdir().unwrap();
        let other_workspace = tempdir().unwrap();
        let protected_dir = workspace.path().join(".git").join("hooks");
        std::fs::create_dir_all(&protected_dir).unwrap();
        let protected_file = protected_dir.join("pre-commit");
        std::fs::write(&protected_file, "original-hook").unwrap();

        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: workspace.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: vec![protected_dir.clone()],
            denied_read_paths: Vec::new(),
        };

        // 1. Writing inside workspace (including newly created subdirectories) succeeds.
        let allowed_file = workspace.path().join("nested").join("hello.txt");
        let (status, _, stderr) = run_cmd(
            &policy,
            &format!(
                "New-Item -ItemType Directory -Force -Path '{}' | Out-Null; Set-Content -Path \
                 '{}' -Value 'inside-ok' -ErrorAction Stop",
                workspace.path().join("nested").display(),
                allowed_file.display()
            ),
        )
        .await;
        assert!(status.success(), "workspace write failed: {stderr}");
        assert!(
            std::fs::read_to_string(&allowed_file)
                .unwrap()
                .contains("inside-ok")
        );

        // 2. Writing outside workspace fails with Access Denied.
        let outside_file = other_workspace.path().join("escape.txt");
        let (status, _, stderr) = run_cmd(
            &policy,
            &format!(
                "Set-Content -Path '{}' -Value 'escape' -ErrorAction Stop",
                outside_file.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "write outside workspace must fail: {stderr}"
        );
        assert!(!outside_file.exists());

        // 3. Writing to protected `.git/hooks/pre-commit` inside workspace fails.
        let (status, _, stderr) = run_cmd(
            &policy,
            &format!(
                "Set-Content -Path '{}' -Value 'pwned' -ErrorAction Stop",
                protected_file.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "write to protected .git/hooks must fail: {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(&protected_file).unwrap(),
            "original-hook"
        );

        // 4. Per-workspace SID isolation: even if other_workspace was sandboxed under its OWN
        //    policy, workspace's sandboxed process still cannot write to other_workspace.
        let other_policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: other_workspace.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };
        let init_file = other_workspace.path().join("init.txt");
        let (status, _, stderr) = run_cmd(
            &other_policy,
            &format!(
                "Set-Content -Path '{}' -Value 'init' -ErrorAction Stop",
                init_file.display()
            ),
        )
        .await;
        assert!(status.success(), "other workspace init failed: {stderr}");

        let cross_file = other_workspace.path().join("cross.txt");
        let (status, _, _) = run_cmd(
            &policy,
            &format!(
                "Set-Content -Path '{}' -Value 'cross' -ErrorAction Stop",
                cross_file.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "workspace A process must not write into workspace B"
        );
        assert!(!cross_file.exists());
    }

    #[tokio::test]
    async fn windows_sandbox_supports_piped_stdin_and_job_termination() {
        let workspace = tempdir().unwrap();
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Disabled,
            working_dir: workspace.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };

        // 1. Piped stdin round-trip.
        let spec = SandboxCommandSpec {
            program: OsString::from("cmd.exe"),
            args: vec![OsString::from("/C"), OsString::from("findstr .*")],
            cwd: workspace.path().to_path_buf(),
            env: std::env::vars_os().collect(),
            stdin_piped: true,
        };
        let mut child = spawn_sandboxed(&policy, &spec)
            .await
            .expect("spawn sandboxed cmd");
        let mut stdin = child.take_stdin().expect("stdin pipe");
        let mut stdout_pipe = child.take_stdout().expect("stdout pipe");
        stdin
            .write_all(b"hello-sandbox-stdin\r\n")
            .await
            .expect("write stdin");
        stdin.shutdown().await.expect("shutdown stdin");
        drop(stdin);

        let mut stdout = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stdout_pipe.read_to_end(&mut stdout))
            .await
            .expect("stdout timed out")
            .expect("read stdout");
        let status = child.wait().await.expect("wait");
        assert!(status.success(), "stdin echo failed: {status:?}");
        assert!(
            String::from_utf8_lossy(&stdout).contains("hello-sandbox-stdin"),
            "stdout was {:?}",
            String::from_utf8_lossy(&stdout)
        );

        // 2. JobObject termination kills a sleeping child promptly.
        let sleep_spec = SandboxCommandSpec {
            program: OsString::from("powershell.exe"),
            args: vec![
                OsString::from("-NoProfile"),
                OsString::from("-Command"),
                OsString::from("Start-Sleep -Seconds 30"),
            ],
            cwd: workspace.path().to_path_buf(),
            env: std::env::vars_os().collect(),
            stdin_piped: false,
        };
        let mut sleeper = spawn_sandboxed(&policy, &sleep_spec)
            .await
            .expect("spawn sleeper");
        let killed = tokio::time::timeout(
            Duration::from_secs(5),
            sleeper.terminate(Duration::from_millis(200)),
        )
        .await
        .expect("terminate timed out")
        .expect("terminate sleeper");
        assert!(!killed.success(), "terminated process must exit non-zero");
    }

    #[tokio::test]
    async fn windows_sandbox_hardens_everyone_writable_workspace_and_nested_denied_paths() {
        let workspace = tempdir().unwrap();
        let world_sid = allocate_world_sid().expect("allocate world sid");
        // Simulate a workspace explicitly granted `Everyone` write access.
        apply_sid_ace(
            workspace.path(),
            &world_sid,
            GRANT_ACCESS,
            FILE_ALL_ACCESS,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )
        .expect("grant Everyone write on workspace");

        let ro_policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Disabled,
            working_dir: workspace.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };

        // 1. `cmd.exe > NUL` and `powershell.exe` both succeed cleanly.
        let spec_nul = SandboxCommandSpec {
            program: OsString::from("cmd.exe"),
            args: vec![
                OsString::from("/C"),
                OsString::from("echo ok > NUL && echo nul-ok"),
            ],
            cwd: workspace.path().to_path_buf(),
            env: std::env::vars_os().collect(),
            stdin_piped: false,
        };
        let mut child = spawn_sandboxed(&ro_policy, &spec_nul)
            .await
            .expect("spawn cmd");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut op = child.take_stdout().unwrap();
        let mut ep = child.take_stderr().unwrap();
        let _ = tokio::try_join!(op.read_to_end(&mut out), ep.read_to_end(&mut err));
        let st = child.wait().await.unwrap();
        assert!(
            st.success(),
            "cmd NUL failed: code={:?} out={:?} err={:?}",
            st.code(),
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );

        // 2. Even though `workspace` carries an `Everyone: Full` ACE, `ReadOnly` installs an
        //    explicit DENY ACE for the read-only SID and blocks writes.
        let ro_target = workspace.path().join("everyone-bypass.txt");
        let (status, _, stderr) = run_cmd(
            &ro_policy,
            &format!(
                "Set-Content -Path '{}' -Value 'pwn' -ErrorAction Stop",
                ro_target.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "ReadOnly must block writes to Everyone-writable workspace: {stderr}"
        );
        assert!(!ro_target.exists());

        // 3. In `WorkspaceWrite`, existing `denied_read_paths` nested inside `working_dir` (e.g.
        //    `$HOME` workspace containing `.ssh`) are explicitly write-denied.
        let ws2 = tempdir().unwrap();
        let nested_secret = ws2.path().join(".ssh");
        std::fs::create_dir_all(&nested_secret).unwrap();
        let secret_file = nested_secret.join("authorized_keys");
        std::fs::write(&secret_file, "trusted-key").unwrap();

        let ww_policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: ws2.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: vec![nested_secret.clone()],
        };
        let (status, _, stderr) = run_cmd(
            &ww_policy,
            &format!(
                "Set-Content -Path '{}' -Value 'attacker-key' -ErrorAction Stop",
                secret_file.display()
            ),
        )
        .await;
        assert!(
            !status.success(),
            "WorkspaceWrite must block writes to nested denied_read_paths: {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(&secret_file).unwrap(),
            "trusted-key"
        );
    }
}
