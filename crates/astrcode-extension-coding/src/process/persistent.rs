//! Stateful persistent shell sessions backed by `HostProcessLifetime::Session`.
//!
//! Each named session (`sessionName`) keeps a single shell process alive across tool calls so
//! working directory changes, environment variables, and activated virtualenvs persist.
//! Commands are delimited by a unique per-invocation exit-code sentinel written to stdout.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    host::{
        HOST_PROCESS_MAX_WAIT_MS, HostProcessLifetime, HostProcessReadRequest,
        HostProcessStartRequest, HostProcessTargetRequest,
    },
    shell::{ShellFamily, ShellInfo, resolve_shell},
    tool::{HostResource, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult},
};
use base64::Engine as _;
use serde::Deserialize;

use super::shell::{
    BoundedOutput, PipelineSemantics, normalized_shell_executable, prepare_shell_command,
};
use crate::invalid_input;

const SENTINEL_PREFIX: &str = "__ASTRCODE_SHELL_DONE_";
const POLL_SLICE_MS: u64 = 250;
const MAX_SESSION_NAME_CHARS: usize = 64;
const DEFAULT_SESSION_NAME: &str = "default";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShellSessionArgs {
    command: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    reset: bool,
}

pub(super) struct ShellSessionHandler {
    default_timeout_secs: Arc<AtomicU64>,
    pool: Arc<PersistentShellPool>,
}

impl ShellSessionHandler {
    pub(super) fn new(
        default_timeout_secs: Arc<AtomicU64>,
        pool: Arc<PersistentShellPool>,
    ) -> Self {
        Self {
            default_timeout_secs,
            pool,
        }
    }
}

#[async_trait::async_trait]
impl ToolHandler for ShellSessionHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: ShellSessionArgs = context.arguments()?;
        validate_shell_session(&args)?;
        Ok(ToolPlan::host(HostResource::Process))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: ShellSessionArgs = context.arguments()?;
        validate_shell_session(&args)?;
        let session_name = args
            .session
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_SESSION_NAME);
        let shell = resolve_shell();
        let configured_timeout = self.default_timeout_secs.load(Ordering::Acquire);
        let timeout_secs = args
            .timeout
            .or((configured_timeout != 0).then_some(configured_timeout));

        let (mut result, pipeline) = self
            .pool
            .execute(
                &context,
                PersistentRunRequest {
                    session_name,
                    reset_session: args.reset,
                    command: &args.command,
                    cwd: args.cwd.as_deref(),
                    timeout_secs,
                    shell: &shell,
                },
            )
            .await?;
        result
            .metadata
            .insert("command".into(), serde_json::json!(args.command));
        result
            .metadata
            .insert("shell".into(), serde_json::json!(shell.name));
        result.metadata.insert(
            "pipelinePolicyEnforced".into(),
            serde_json::json!(pipeline.enforced),
        );
        Ok(result.into())
    }
}

fn validate_shell_session(args: &ShellSessionArgs) -> Result<(), ExtensionError> {
    if args.command.trim().is_empty() {
        return Err(invalid_input(
            "command cannot be empty",
            "provide a command to execute in the persistent shell session",
        ));
    }
    if let Some(session) = &args.session {
        let trimmed = session.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_SESSION_NAME_CHARS {
            return Err(invalid_input(
                format!("session must be 1..={MAX_SESSION_NAME_CHARS} non-whitespace characters"),
                "use a short name like 'default' or 'venv'",
            ));
        }
    }
    if args
        .timeout
        .is_some_and(|timeout| !(1..=crate::MAX_SHELL_TIMEOUT_SECS).contains(&timeout))
    {
        return Err(invalid_input(
            "timeout must be between 1 and 600 seconds",
            "set timeout to a valid number of seconds",
        ));
    }
    Ok(())
}

pub(super) fn session_definition() -> ToolDefinition {
    let shell = resolve_shell();
    ToolDefinition {
        name: "shell_session".into(),
        description: format!(
            "Run a command in a persistent stateful {shell} session that preserves cwd, \
             environment variables, and activated virtualenvs across calls.\n\nWhen NOT to \
             use:\n- Stateless one-off commands or long-running background daemons → `shell` + \
             `shell_poll`\n- File search or reading files → `grep`/`glob`/`read`\n\nTips:\n- \
             Commands sharing the same `session` name (default `\"default\"`) reuse one live \
             shell process.\n- Pass `reset=true` to kill and restart the named shell cleanly.",
            shell = shell.name,
        ),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to run in the persistent session." },
                "session": { "type": "string", "description": "Named persistent session (default 'default')." },
                "cwd": { "type": "string", "description": "Optional directory to switch into before running command." },
                "timeout": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Per-command timeout in seconds (resets the shell if exceeded)." },
                "reset": { "type": "boolean", "description": "Kill and recreate the named persistent shell before running command." }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    }
}

type PersistentShellKey = (String, String);
type SharedPersistentShell = Arc<tokio::sync::Mutex<PersistentShellState>>;

#[derive(Default)]
pub(super) struct PersistentShellPool {
    sessions: Mutex<HashMap<PersistentShellKey, SharedPersistentShell>>,
}

struct PersistentShellState {
    process_id: Option<String>,
    /// True between writing a command and observing its clean sentinel completion.
    /// If a call future is cancelled mid-command, the next call kills and discards the shell
    /// instead of reading stale/interleaved output.
    in_flight: bool,
}

pub(super) struct PersistentRunRequest<'a> {
    pub session_name: &'a str,
    pub reset_session: bool,
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub timeout_secs: Option<u64>,
    pub shell: &'a ShellInfo,
}

impl PersistentShellPool {
    fn entry(
        &self,
        owner_session_id: &str,
        shell_name: &str,
    ) -> Arc<tokio::sync::Mutex<PersistentShellState>> {
        let key = (owner_session_id.to_owned(), shell_name.to_owned());
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(guard.entry(key).or_insert_with(|| {
            Arc::new(tokio::sync::Mutex::new(PersistentShellState {
                process_id: None,
                in_flight: false,
            }))
        }))
    }

    pub(super) fn forget_owner_session(&self, owner_session_id: &str) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|(owner, _), _| owner != owner_session_id);
    }

    pub(super) async fn execute(
        &self,
        context: &ToolContext,
        request: PersistentRunRequest<'_>,
    ) -> Result<(ToolResult, PipelineSemantics), ExtensionError> {
        let owner_session_id = context.session_id().as_str();
        let entry = self.entry(owner_session_id, request.session_name);
        let mut state = entry.lock().await;
        let process = context.host().process()?;

        if (request.reset_session || state.in_flight)
            && let Some(old_id) = state.process_id.take()
        {
            let _ = process.kill(HostProcessTargetRequest { id: old_id }).await;
        }
        state.in_flight = false;

        // Reuse existing running shell process or start a fresh session-scoped one.
        let mut started_fresh = false;
        let process_id = match state.process_id.clone() {
            Some(existing_id) => match process
                .read(HostProcessReadRequest {
                    id: existing_id.clone(),
                    wait_ms: Some(0),
                })
                .await
            {
                Ok(probe) if probe.state.is_running() => existing_id,
                _ => {
                    state.process_id = None;
                    started_fresh = true;
                    start_persistent_process(context, request.shell, request.cwd).await?
                },
            },
            None => {
                started_fresh = true;
                start_persistent_process(context, request.shell, request.cwd).await?
            },
        };
        state.process_id = Some(process_id.clone());

        let (prepared_cmd, pipeline_semantics) =
            prepare_shell_command(request.shell, request.command);
        let command_with_cwd = if !started_fresh {
            if let Some(cwd) = request.cwd {
                prepend_cd(request.shell.family, cwd, &prepared_cmd)?
            } else {
                prepared_cmd
            }
        } else {
            prepared_cmd
        };

        let token = next_sentinel_token();
        let sentinel_marker = format!("{SENTINEL_PREFIX}{token}__:");
        let wrapped =
            wrap_command_with_sentinel(request.shell.family, &command_with_cwd, &sentinel_marker);
        state.in_flight = true;
        if let Err(error) = process.write(process_id.clone(), wrapped).await {
            state.process_id = None;
            state.in_flight = false;
            let _ = process
                .kill(HostProcessTargetRequest { id: process_id })
                .await;
            return Err(error.into());
        }

        let deadline = request
            .timeout_secs
            .map(|secs| Instant::now() + Duration::from_millis(secs.saturating_mul(1_000)));

        let mut bounded = BoundedOutput::default();
        let mut sentinel_detector = SentinelDetector::new(&sentinel_marker);
        let mut stdout_bytes = 0usize;
        let mut stderr_bytes = 0usize;
        let mut dropped_bytes = 0usize;

        let outcome = loop {
            let wait_ms = if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    let _ = process
                        .kill(HostProcessTargetRequest {
                            id: process_id.clone(),
                        })
                        .await;
                    state.process_id = None;
                    state.in_flight = false;
                    break PersistentOutcome::TimedOut;
                }
                deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .max(1)
                    .min(u128::from(POLL_SLICE_MS))
                    .min(u128::from(HOST_PROCESS_MAX_WAIT_MS)) as u64
            } else {
                POLL_SLICE_MS.min(HOST_PROCESS_MAX_WAIT_MS)
            };
            let chunk = match process
                .read(HostProcessReadRequest {
                    id: process_id.clone(),
                    wait_ms: Some(wait_ms),
                })
                .await
            {
                Ok(chunk) => chunk,
                Err(error) => {
                    let _ = process
                        .kill(HostProcessTargetRequest { id: process_id })
                        .await;
                    state.process_id = None;
                    state.in_flight = false;
                    return Err(error.into());
                },
            };
            stdout_bytes = stdout_bytes.saturating_add(chunk.stdout.len());
            stderr_bytes = stderr_bytes.saturating_add(chunk.stderr.len());
            dropped_bytes = dropped_bytes.saturating_add(chunk.dropped_bytes);
            if !chunk.combined.is_empty() {
                bounded.push(&chunk.combined);
                if let Some(exit_code) = sentinel_detector.push(&chunk.combined) {
                    state.in_flight = false;
                    break PersistentOutcome::Completed { exit_code };
                }
            }
            if !chunk.state.is_running() {
                state.process_id = None;
                state.in_flight = false;
                break PersistentOutcome::Exited {
                    status: chunk.state.status(),
                };
            }
        };

        let total_dropped = dropped_bytes.saturating_add(bounded.dropped_bytes());
        let result = render_persistent_result(
            request.session_name,
            outcome,
            bounded,
            &sentinel_marker,
            stdout_bytes,
            stderr_bytes,
            total_dropped,
        );
        Ok((result, pipeline_semantics))
    }
}

enum PersistentOutcome {
    Completed { exit_code: i32 },
    Exited { status: Option<i32> },
    TimedOut,
}

/// 仅保留固定长度滑动尾窗的哨兵检测器，避免持久化 shell 的输出在内存中无界增长。
struct SentinelDetector<'a> {
    marker: &'a str,
    window: String,
    window_cap: usize,
}

impl<'a> SentinelDetector<'a> {
    fn new(marker: &'a str) -> Self {
        let window_cap = marker.len().saturating_add(128);
        Self {
            marker,
            window: String::with_capacity(window_cap.min(512)),
            window_cap,
        }
    }

    fn push(&mut self, chunk: &str) -> Option<i32> {
        let keep_bytes = self.window_cap;
        if chunk.len() >= keep_bytes {
            // 先扫描 chunk 本身（匹配末次哨兵），再扫描旧尾窗 + chunk
            // 前缀的跨块边界，最后仅保留尾窗。
            let mut exit_code = parse_sentinel_exit_code(chunk, self.marker);
            if exit_code.is_none() && !self.window.is_empty() {
                self.window.push_str(char_aligned_prefix(chunk, keep_bytes));
                exit_code = parse_sentinel_exit_code(&self.window, self.marker);
            }
            self.window.clear();
            self.window.push_str(char_aligned_tail(chunk, keep_bytes));
            return exit_code;
        }

        self.window.push_str(chunk);
        let exit_code = parse_sentinel_exit_code(&self.window, self.marker);
        if self.window.len() > keep_bytes {
            let mut discard = self.window.len() - keep_bytes;
            while discard < self.window.len() && !self.window.is_char_boundary(discard) {
                discard += 1;
            }
            self.window.drain(..discard);
        }
        exit_code
    }
}

fn char_aligned_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    &text[..end]
}

fn char_aligned_tail(text: &str, keep_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(keep_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn parse_sentinel_exit_code(text: &str, sentinel_marker: &str) -> Option<i32> {
    let idx = text.rfind(sentinel_marker)?;
    let after = &text[idx + sentinel_marker.len()..];
    let newline_pos = after.find('\n')?;
    after[..newline_pos].trim().parse::<i32>().ok()
}

fn strip_sentinel_suffix(mut text: String, sentinel_marker: &str) -> String {
    if let Some(idx) = text.rfind(sentinel_marker) {
        text.truncate(idx);
        let trimmed_len = text.trim_end_matches(['\r', '\n']).len();
        text.truncate(trimmed_len);
    }
    text
}

async fn start_persistent_process(
    context: &ToolContext,
    shell: &ShellInfo,
    cwd: Option<&str>,
) -> Result<String, ExtensionError> {
    let process = context.host().process()?;
    let mut request = HostProcessStartRequest::new(shell.path.clone());
    request.args = persistent_shell_args(shell);
    request.cwd = cwd.map(str::to_owned);
    request.lifetime = HostProcessLifetime::Session;
    request.timeout_ms = None;
    let handle = process.start(request).await?;
    Ok(handle.id)
}

fn persistent_shell_args(shell: &ShellInfo) -> Vec<String> {
    match shell.family {
        ShellFamily::Posix => {
            let exe = normalized_shell_executable(shell);
            if exe == "bash" || exe.starts_with("bash ") {
                vec!["--noprofile".into(), "--norc".into()]
            } else if exe == "zsh" || exe.starts_with("zsh ") {
                vec!["-f".into()]
            } else {
                Vec::new()
            }
        },
        ShellFamily::PowerShell => vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            "-".into(),
        ],
        ShellFamily::Cmd => vec!["/Q".into(), "/D".into(), "/K".into()],
        ShellFamily::Wsl => vec![
            "--".into(),
            "bash".into(),
            "--noprofile".into(),
            "--norc".into(),
        ],
    }
}

fn prepend_cd(family: ShellFamily, cwd: &str, command: &str) -> Result<String, ExtensionError> {
    match family {
        ShellFamily::Posix | ShellFamily::Wsl => {
            let escaped = cwd.replace('\'', "'\\''");
            Ok(format!("if cd -- '{escaped}'; then\n{command}\nfi"))
        },
        ShellFamily::PowerShell => {
            let escaped = cwd.replace('\'', "''");
            Ok(format!(
                "$__astrcode_cd_ok = $true\ntry {{ Set-Location -LiteralPath '{escaped}' \
                 -ErrorAction Stop }} catch {{ Write-Error $_; $__astrcode_cd_ok = $false; \
                 $global:LASTEXITCODE = 1 }}\nif ($__astrcode_cd_ok) {{\n{command}\n}}"
            ))
        },
        ShellFamily::Cmd => {
            if cwd.contains(['"', '\r', '\n', '\0']) {
                return Err(invalid_input(
                    "cwd cannot contain quotes, newlines, or NUL characters in cmd.exe",
                    "pass a valid Windows directory path",
                ));
            }
            // Never wrap `command` in `if not errorlevel 1 (...)`: any unescaped `)` inside
            // `command` would prematurely close the parenthesized block in cmd.exe.
            if !command.contains(['\r', '\n']) {
                Ok(format!("cd /d \"{cwd}\"\r\nif not errorlevel 1 {command}"))
            } else {
                let mut script = format!(
                    "set \"__astrcode_cd_ok=\"\r\ncd /d \"{cwd}\" && set \"__astrcode_cd_ok=1\""
                );
                for line in command.lines() {
                    if !line.trim().is_empty() {
                        script.push_str("\r\nif defined __astrcode_cd_ok ");
                        script.push_str(line);
                    }
                }
                Ok(script)
            }
        },
    }
}

pub(super) fn wrap_command_with_sentinel(
    family: ShellFamily,
    command: &str,
    sentinel_marker: &str,
) -> String {
    match family {
        ShellFamily::Posix | ShellFamily::Wsl => format!(
            "{{\n{command}\n}}\n__astrcode_rc=$?\nprintf '\\n{sentinel_marker}%d\\n' \
             \"$__astrcode_rc\"\n"
        ),
        ShellFamily::PowerShell => {
            // `pwsh -Command -` reads piped stdin block-by-block and waits for a trailing blank
            // line (`\n\n`) before committing input. Encoding the user command as UTF-8 Base64 and
            // running it via `Invoke-Expression` executes on one line in the current scope (so
            // `Set-Location`, `$env:*`, and shell variables persist) while avoiding multi-line
            // block/quoting parser ambiguities. `Write-Output` shares the PowerShell success
            // stream so cmdlet output flushes strictly before the sentinel line.
            let encoded = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
            format!(
                "$global:LASTEXITCODE = 0; try {{ Invoke-Expression \
                 ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))); \
                 $__astrcode_ok = $?; if ($null -ne $global:LASTEXITCODE -and \
                 $global:LASTEXITCODE -ne 0) {{ $__astrcode_rc = [int]$global:LASTEXITCODE }} \
                 elseif (-not $__astrcode_ok) {{ $__astrcode_rc = 1 }} else {{ $__astrcode_rc = 0 \
                 }} }} catch {{ [Console]::Error.WriteLine($_); $__astrcode_rc = 1 }}; \
                 Write-Output (\"{sentinel_marker}\" + $__astrcode_rc)\n\n"
            )
        },
        ShellFamily::Cmd => format!("{command}\r\n@echo {sentinel_marker}%ERRORLEVEL%\r\n"),
    }
}

fn next_sentinel_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{}_{}_{seq}", std::process::id(), nanos)
}

fn render_persistent_result(
    session_name: &str,
    outcome: PersistentOutcome,
    bounded: BoundedOutput,
    sentinel_marker: &str,
    stdout_bytes: usize,
    stderr_bytes: usize,
    dropped_bytes: usize,
) -> ToolResult {
    let (execution_status, exit_code, timed_out, status_line, output_text, is_success) =
        match outcome {
            PersistentOutcome::Completed { exit_code } => {
                let succeeded = exit_code == 0;
                (
                    if succeeded { "succeeded" } else { "failed" },
                    Some(exit_code),
                    false,
                    format!(
                        "Persistent shell '{session_name}' finished command with exit code \
                         {exit_code}."
                    ),
                    strip_sentinel_suffix(bounded.into_string(), sentinel_marker),
                    succeeded,
                )
            },
            PersistentOutcome::Exited { status } => {
                let code = status.unwrap_or(-1);
                (
                    "failed",
                    status,
                    false,
                    format!(
                        "Persistent shell '{session_name}' exited unexpectedly with code {code}; \
                         the next call will start a fresh shell."
                    ),
                    bounded.into_string(),
                    false,
                )
            },
            PersistentOutcome::TimedOut => (
                "timed_out",
                None,
                true,
                format!(
                    "Persistent shell '{session_name}' timed out and was reset; the next call \
                     will start a fresh shell."
                ),
                bounded.into_string(),
                false,
            ),
        };

    let display_output = if output_text.is_empty() {
        "(no output)".to_owned()
    } else {
        output_text
    };
    let content = format!("{status_line}\nOutput:\n{display_output}");
    let metadata = BTreeMap::from([
        ("shellId".into(), serde_json::Value::Null),
        ("sessionName".into(), serde_json::json!(session_name)),
        ("persistent".into(), serde_json::json!(true)),
        (
            "executionStatus".into(),
            serde_json::json!(execution_status),
        ),
        ("exitCode".into(), serde_json::json!(exit_code)),
        ("timedOut".into(), serde_json::json!(timed_out)),
        ("stdoutBytes".into(), serde_json::json!(stdout_bytes)),
        ("stderrBytes".into(), serde_json::json!(stderr_bytes)),
        ("droppedBytes".into(), serde_json::json!(dropped_bytes)),
        ("intent".into(), serde_json::Value::Null),
    ]);

    if is_success {
        ToolResult::success(content).with_metadata(metadata)
    } else {
        ToolResult::error(content).with_metadata(metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_formats_posix_and_powershell_sentinels() {
        let marker = "__ASTRCODE_SHELL_DONE_abc__:";
        let posix = wrap_command_with_sentinel(ShellFamily::Posix, "cd /tmp && pwd", marker);
        assert!(posix.contains("__astrcode_rc=$?"));
        assert!(posix.contains(marker));

        let ps = wrap_command_with_sentinel(ShellFamily::PowerShell, "Get-Location", marker);
        assert!(ps.contains("$global:LASTEXITCODE"));
        assert!(ps.contains(marker));
        assert!(ps.contains(&base64::engine::general_purpose::STANDARD.encode("Get-Location")));
    }

    #[test]
    fn cmd_prepend_cd_avoids_parenthesized_blocks_and_rejects_unsafe_cwd() {
        let single = prepend_cd(ShellFamily::Cmd, r"C:\work\proj", "echo (hello)").unwrap();
        assert_eq!(
            single,
            "cd /d \"C:\\work\\proj\"\r\nif not errorlevel 1 echo (hello)"
        );
        assert!(!single.contains("if not errorlevel 1 ("));

        let multi = prepend_cd(ShellFamily::Cmd, r"C:\work\proj", "echo a)\necho b)").unwrap();
        assert!(multi.contains("if defined __astrcode_cd_ok echo a)"));
        assert!(multi.contains("if defined __astrcode_cd_ok echo b)"));

        assert!(prepend_cd(ShellFamily::Cmd, r#"C:\work" & calc"#, "echo ok").is_err());
        assert!(prepend_cd(ShellFamily::Cmd, "C:\\work\necho hi", "echo ok").is_err());
    }

    #[test]
    fn sentinel_detector_handles_split_chunks_crlf_and_large_prefix_with_bounded_window() {
        let marker = "__ASTRCODE_SHELL_DONE_999__:";

        // Must wait for trailing newline before reporting completion, and strip `\r\n` + marker.
        let mut short = SentinelDetector::new(marker);
        assert!(
            short
                .push("line 1\nline 2\r\n__ASTRCODE_SHELL_DONE_999__:42")
                .is_none(),
            "must wait for trailing newline to ensure complete exit code"
        );
        assert_eq!(short.push("\r\n"), Some(42));
        assert_eq!(
            strip_sentinel_suffix(
                "line 1\nline 2\r\n__ASTRCODE_SHELL_DONE_999__:42\r\n".into(),
                marker,
            ),
            "line 1\nline 2"
        );

        let mut detector = SentinelDetector::new(marker);
        let mut bounded = BoundedOutput::default();
        let big_chunk = "x".repeat(4096);
        for _ in 0..4 {
            bounded.push(&big_chunk);
            assert!(detector.push(&big_chunk).is_none());
            assert!(detector.window.len() <= detector.window_cap);
        }

        let part1 = "\n__ASTRCODE_SHELL_";
        let part2 = "DONE_999__:7\r\n";
        bounded.push(part1);
        assert!(detector.push(part1).is_none());
        bounded.push(part2);
        assert_eq!(detector.push(part2), Some(7));

        let output = strip_sentinel_suffix(bounded.into_string(), marker);
        assert_eq!(output.len(), 4096 * 4);
        assert!(!output.contains(marker));

        // Sentinel followed by > window_cap trailing stderr in the same chunk must not be dropped.
        let mut trailing_same_chunk = SentinelDetector::new(marker);
        let trailing_noise = "stderr-noise-".repeat(80);
        assert_eq!(
            trailing_same_chunk.push(&format!("ok\n{marker}0\n{trailing_noise}")),
            Some(0)
        );
        assert!(trailing_same_chunk.window.len() <= trailing_same_chunk.window_cap);

        // Sentinel split across window boundary into a large chunk (>= window_cap) with trailing
        // output.
        let mut split_large = SentinelDetector::new(marker);
        assert!(split_large.push("prefix\n__ASTRCODE_SHELL_").is_none());
        assert_eq!(
            split_large.push(&format!("DONE_999__:19\n{trailing_noise}")),
            Some(19)
        );
        assert!(split_large.window.len() <= split_large.window_cap);
    }
}
