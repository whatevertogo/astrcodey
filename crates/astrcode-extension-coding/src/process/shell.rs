use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    host::{
        HOST_PROCESS_MAX_STDIN_BYTES, HOST_PROCESS_MAX_WAIT_MS, HostError, HostProcessLifetime,
        HostProcessReadRequest, HostProcessStartRequest, HostProcessState,
        HostProcessTargetRequest,
    },
    shell::{ShellFamily, ShellInfo, resolve_shell},
    tool::{ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult},
    wire::WireErrorCode,
};
use serde::Deserialize;

use crate::invalid_input;

const DEFAULT_YIELD_TIME_MS: u64 = 10_000;
const MAX_RESPONSE_OUTPUT_BYTES: usize = 1024 * 1024;
const HEAD_RESPONSE_OUTPUT_BYTES: usize = 256 * 1024;
const TAIL_RESPONSE_OUTPUT_BYTES: usize = MAX_RESPONSE_OUTPUT_BYTES - HEAD_RESPONSE_OUTPUT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EffectiveWait {
    wait_ms: u64,
    clamped_from_ms: Option<u64>,
}

fn resolve_wait_ms(requested: Option<u64>) -> EffectiveWait {
    let requested_ms = requested.unwrap_or(DEFAULT_YIELD_TIME_MS);
    if requested_ms > HOST_PROCESS_MAX_WAIT_MS {
        EffectiveWait {
            wait_ms: HOST_PROCESS_MAX_WAIT_MS,
            clamped_from_ms: Some(requested_ms),
        }
    } else {
        EffectiveWait {
            wait_ms: requested_ms,
            clamped_from_ms: None,
        }
    }
}

#[derive(Default)]
pub(super) struct BoundedOutput {
    head: String,
    tail: VecDeque<u8>,
    dropped_bytes: usize,
}

struct ProcessPresentation {
    id: String,
    content: String,
    stdout_bytes: usize,
    stderr_bytes: usize,
    dropped_bytes: usize,
    state: HostProcessState,
    killed_by_request: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PipelineSemantics {
    pub(super) enforced: bool,
}

impl BoundedOutput {
    pub(super) fn push(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.tail.is_empty()
            && self.dropped_bytes == 0
            && self.head.len() < HEAD_RESPONSE_OUTPUT_BYTES
        {
            let room = HEAD_RESPONSE_OUTPUT_BYTES - self.head.len();
            if chunk.len() <= room {
                self.head.push_str(chunk);
                return;
            }
            let mut split = room;
            while split > 0 && !chunk.is_char_boundary(split) {
                split -= 1;
            }
            self.head.push_str(&chunk[..split]);
            self.push_tail(&chunk[split..]);
        } else {
            self.push_tail(chunk);
        }
    }

    fn push_tail(&mut self, chunk: &str) {
        let bytes = chunk.as_bytes();
        if bytes.len() >= TAIL_RESPONSE_OUTPUT_BYTES {
            let mut discard = bytes.len() - TAIL_RESPONSE_OUTPUT_BYTES;
            while discard < bytes.len() && !chunk.is_char_boundary(discard) {
                discard += 1;
            }
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(self.tail.len())
                .saturating_add(discard);
            self.tail.clear();
            self.tail.extend(&bytes[discard..]);
            return;
        }
        self.tail.extend(bytes);
        if self.tail.len() <= TAIL_RESPONSE_OUTPUT_BYTES {
            return;
        }
        let mut discard = self.tail.len() - TAIL_RESPONSE_OUTPUT_BYTES;
        while discard < self.tail.len() && (self.tail[discard] & 0b1100_0000) == 0b1000_0000 {
            discard += 1;
        }
        self.tail.drain(..discard);
        self.dropped_bytes = self.dropped_bytes.saturating_add(discard);
    }

    fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    pub(super) fn dropped_bytes(&self) -> usize {
        self.dropped_bytes
    }

    pub(super) fn into_string(mut self) -> String {
        let tail_slice = self.tail.make_contiguous();
        let tail_text = String::from_utf8_lossy(tail_slice);
        if self.dropped_bytes == 0 {
            self.head.push_str(&tail_text);
            return self.head;
        }
        format!(
            "{}\n... [omitted {} bytes from middle] ...\n{}",
            self.head, self.dropped_bytes, tail_text
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShellStartArgs {
    command: String,
    #[serde(default)]
    intent: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default)]
    keep_stdin_open: bool,
    #[serde(default)]
    run_in_background: bool,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    sandbox_permissions: Option<String>,
    #[serde(default)]
    justification: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ShellPollAction {
    #[default]
    Poll,
    CloseStdin,
    Kill,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShellPollArgs {
    shell_id: String,
    #[serde(default)]
    block_until_ms: Option<u64>,
    #[serde(default)]
    stdin: Option<String>,
    #[serde(default)]
    action: ShellPollAction,
}

pub(super) struct ShellHandler {
    default_timeout_secs: Arc<AtomicU64>,
}

#[derive(Default)]
pub(super) struct ShellPollHandler {
    active: Mutex<BTreeSet<String>>,
}

struct ActivePoll<'a> {
    active: &'a Mutex<BTreeSet<String>>,
    id: &'a str,
}

impl Drop for ActivePoll<'_> {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(self.id);
    }
}

impl ShellPollHandler {
    fn claim<'a>(&'a self, id: &'a str) -> Result<ActivePoll<'a>, ExtensionError> {
        // A poll drains shared output and may retire the handle on its final read.
        if !self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.to_owned())
        {
            return Err(HostError::new(
                WireErrorCode::PeerBusy,
                "another shell_poll is already reading this process",
            )
            .with_hint("wait for the active poll to finish before polling this shellId again")
            .retryable(true)
            .into());
        }
        Ok(ActivePoll {
            active: &self.active,
            id,
        })
    }
}

impl ShellHandler {
    pub(super) fn new(default_timeout_secs: Arc<AtomicU64>) -> Self {
        Self {
            default_timeout_secs,
        }
    }
}

#[async_trait::async_trait]
impl ToolHandler for ShellHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: ShellStartArgs = context.arguments()?;
        validate_start(&args)?;
        Ok(ToolPlan::host(
            astrcode_extension_sdk::tool::HostResource::Process,
        ))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: ShellStartArgs = context.arguments()?;
        validate_start(&args)?;
        let process = context.host().process()?;

        let shell = resolve_shell();
        let (command, pipeline_semantics) = prepare_shell_command(&shell, &args.command);
        let display_cwd = args
            .cwd
            .clone()
            .unwrap_or_else(|| context.working_dir().display().to_string());
        let mut request = HostProcessStartRequest::new(shell.path.clone());
        request.args = shell_args(shell.family, &command);
        request.cwd = args.cwd.clone();
        let configured_timeout = self.default_timeout_secs.load(Ordering::Acquire);
        let timeout_secs = args
            .timeout
            .or((configured_timeout != 0).then_some(configured_timeout));
        request.timeout_ms = timeout_secs.map(|timeout| timeout * 1_000);
        request.lifetime = HostProcessLifetime::Call;
        let handle = process.start(request).await?;
        if let Some(input) = &args.stdin {
            process.write(handle.id.clone(), input.clone()).await?;
        }
        if !args.keep_stdin_open {
            process.close_stdin(handle.id.clone()).await?;
        }

        let wait = if args.run_in_background {
            EffectiveWait {
                wait_ms: 0,
                clamped_from_ms: None,
            }
        } else {
            resolve_wait_ms(args.yield_time_ms)
        };
        let output = collect_output(&context, &handle.id, wait.wait_ms).await?;
        if output.state.is_running() {
            process
                .promote(HostProcessTargetRequest { id: handle.id })
                .await?;
        }
        let mut result = render_process_result(output, args.intent.clone(), wait);
        add_invocation_metadata(
            &mut result,
            &args,
            &shell,
            &display_cwd,
            timeout_secs,
            pipeline_semantics,
        );
        Ok(result.into())
    }
}

#[async_trait::async_trait]
impl ToolHandler for ShellPollHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: ShellPollArgs = context.arguments()?;
        validate_poll(&args)?;
        Ok(ToolPlan::host(
            astrcode_extension_sdk::tool::HostResource::Process,
        ))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: ShellPollArgs = context.arguments()?;
        validate_poll(&args)?;
        let shell_id = args.shell_id.trim();
        let _active = self.claim(shell_id)?;
        let process = context.host().process()?;

        if args.action == ShellPollAction::Kill {
            let drained = process
                .read(HostProcessReadRequest {
                    id: shell_id.to_owned(),
                    wait_ms: Some(0),
                })
                .await?;
            let (state, killed_by_request) = if drained.state.is_running() {
                process
                    .kill(HostProcessTargetRequest {
                        id: shell_id.to_owned(),
                    })
                    .await?;
                (HostProcessState::Killed { status: None }, true)
            } else {
                (drained.state, false)
            };
            let presentation = ProcessPresentation {
                id: drained.id,
                content: drained.combined,
                stdout_bytes: drained.stdout.len(),
                stderr_bytes: drained.stderr.len(),
                dropped_bytes: drained.dropped_bytes,
                state,
                killed_by_request,
            };
            return Ok(render_completed(presentation, None).into());
        }

        if let Some(input) = &args.stdin {
            process.write(shell_id.to_owned(), input.clone()).await?;
        }
        if args.action == ShellPollAction::CloseStdin {
            process.close_stdin(shell_id.to_owned()).await?;
        }

        let wait = resolve_wait_ms(args.block_until_ms);
        let output = collect_output(&context, shell_id, wait.wait_ms).await?;
        Ok(render_process_result(output, None, wait).into())
    }
}

async fn collect_output(
    context: &ToolContext,
    id: &str,
    wait_ms: u64,
) -> Result<ProcessPresentation, ExtensionError> {
    let process = context.host().process()?;
    let deadline = Instant::now() + std::time::Duration::from_millis(wait_ms);
    let mut combined = BoundedOutput::default();
    let mut stdout_bytes = 0usize;
    let mut stderr_bytes = 0usize;
    let mut dropped_bytes = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_chunk_ms = remaining
            .as_millis()
            .min(u128::from(HOST_PROCESS_MAX_WAIT_MS)) as u64;
        let output = match process
            .read(HostProcessReadRequest {
                id: id.to_owned(),
                wait_ms: Some(wait_chunk_ms),
            })
            .await
        {
            Ok(output) => output,
            Err(mut error) => {
                if !combined.is_empty() {
                    error
                        .message
                        .push_str("\nOutput collected before interruption:\n");
                    error.message.push_str(&combined.into_string());
                }
                return Err(error.into());
            },
        };
        stdout_bytes = stdout_bytes.saturating_add(output.stdout.len());
        stderr_bytes = stderr_bytes.saturating_add(output.stderr.len());
        dropped_bytes = dropped_bytes.saturating_add(output.dropped_bytes);
        combined.push(&output.combined);
        if !output.state.is_running() || Instant::now() >= deadline {
            let total_dropped = dropped_bytes.saturating_add(combined.dropped_bytes);
            return Ok(ProcessPresentation {
                id: output.id,
                content: combined.into_string(),
                stdout_bytes,
                stderr_bytes,
                dropped_bytes: total_dropped,
                state: output.state,
                killed_by_request: false,
            });
        }
    }
}

fn validate_start(args: &ShellStartArgs) -> Result<(), ExtensionError> {
    if args.command.trim().is_empty() {
        return Err(invalid_input(
            "command cannot be empty",
            "provide a command to start; use shell_poll with shellId for an existing process",
        ));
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
    if args
        .stdin
        .as_ref()
        .is_some_and(|input| input.len() > HOST_PROCESS_MAX_STDIN_BYTES)
    {
        return Err(invalid_input(
            format!("stdin must not exceed {HOST_PROCESS_MAX_STDIN_BYTES} bytes"),
            "pass a smaller stdin payload or write the input to a file",
        ));
    }
    if let Some(mode) = args.sandbox_permissions.as_deref()
        && !matches!(mode, "use_default" | "require_escalated")
    {
        return Err(invalid_input(
            format!("unsupported sandboxPermissions `{mode}`"),
            "set sandboxPermissions to 'use_default' or 'require_escalated'",
        ));
    }
    if args
        .justification
        .as_ref()
        .is_some_and(|text| text.len() > 2_000)
    {
        return Err(invalid_input(
            "justification must not exceed 2000 bytes",
            "provide a brief explanation for sandbox escalation",
        ));
    }
    Ok(())
}

fn validate_poll(args: &ShellPollArgs) -> Result<(), ExtensionError> {
    if args.shell_id.trim().is_empty() {
        return Err(invalid_input(
            "shellId cannot be empty",
            "pass the shellId returned by a running shell command",
        ));
    }
    if args.action == ShellPollAction::Kill && args.stdin.is_some() {
        return Err(invalid_input(
            "action='kill' cannot be combined with stdin",
            "call shell_poll with action='kill' alone to terminate the process",
        ));
    }
    if args
        .stdin
        .as_ref()
        .is_some_and(|input| input.len() > HOST_PROCESS_MAX_STDIN_BYTES)
    {
        return Err(invalid_input(
            format!("stdin must not exceed {HOST_PROCESS_MAX_STDIN_BYTES} bytes"),
            "pass a smaller stdin payload",
        ));
    }
    Ok(())
}

pub(super) fn prepare_shell_command(
    shell: &ShellInfo,
    command: &str,
) -> (String, PipelineSemantics) {
    let command = preprocess_shell_command(command, shell);
    let has_pipeline = has_pipeline_operator(shell, &command);
    let pipefail = supports_pipefail(shell);
    let command = if pipefail {
        format!("set -o pipefail\n{command}")
    } else {
        command
    };
    (
        command,
        PipelineSemantics {
            enforced: !has_pipeline || pipefail,
        },
    )
}

pub(super) fn normalized_shell_executable(shell: &ShellInfo) -> String {
    shell
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell.name.as_str())
        .trim_end_matches(".exe")
        .to_ascii_lowercase()
}

fn supports_pipefail(shell: &ShellInfo) -> bool {
    if shell.family == ShellFamily::Wsl {
        return true;
    }
    if shell.family != ShellFamily::Posix {
        return false;
    }
    let executable = normalized_shell_executable(shell);
    executable == "bash"
        || executable.starts_with("bash ")
        || executable == "zsh"
        || executable.starts_with("zsh ")
        || matches!(executable.as_str(), "ksh" | "mksh")
}

fn has_pipeline_operator(shell: &ShellInfo, command: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Quote {
        Single,
        Double,
    }

    let mut quote = None;
    let mut escaped = false;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some(Quote::Single) if character == '\'' => quote = None,
            Some(Quote::Single) => {},
            Some(Quote::Double) if character == '"' => quote = None,
            Some(Quote::Double) if is_escape_character(shell, character) => escaped = true,
            Some(Quote::Double) => {},
            None if character == '\'' && shell.family != ShellFamily::Cmd => {
                quote = Some(Quote::Single);
            },
            None if character == '"' => quote = Some(Quote::Double),
            None if is_escape_character(shell, character) => escaped = true,
            None if character == '|' && chars.peek() == Some(&'|') => {
                chars.next();
            },
            None if character == '|' => return true,
            None => {},
        }
    }
    false
}

fn is_escape_character(shell: &ShellInfo, character: char) -> bool {
    match shell.family {
        ShellFamily::Posix | ShellFamily::Wsl => character == '\\',
        ShellFamily::PowerShell => character == '`',
        ShellFamily::Cmd => character == '^',
    }
}

#[cfg(windows)]
fn preprocess_shell_command(command: &str, shell: &ShellInfo) -> String {
    if shell.family != ShellFamily::Posix {
        return command.into();
    }
    static NUL_REDIRECT: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    let regex = NUL_REDIRECT
        .get_or_init(|| regex::Regex::new(r"(\d?&?>+\s*)[Nn][Uu][Ll](\s|$|[|&;)\n\r])").ok());
    regex.as_ref().map_or_else(
        || command.into(),
        |regex| regex.replace_all(command, "${1}/dev/null${2}").into_owned(),
    )
}

#[cfg(not(windows))]
fn preprocess_shell_command(command: &str, _shell: &ShellInfo) -> String {
    command.into()
}

fn shell_args(family: ShellFamily, command: &str) -> Vec<String> {
    match family {
        ShellFamily::Posix => vec!["-c".into(), command.into()],
        ShellFamily::PowerShell => vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            command.into(),
        ],
        ShellFamily::Cmd => vec!["/D".into(), "/S".into(), "/C".into(), command.into()],
        ShellFamily::Wsl => vec!["--".into(), "bash".into(), "-lc".into(), command.into()],
    }
}

fn add_invocation_metadata(
    result: &mut ToolResult,
    args: &ShellStartArgs,
    shell: &ShellInfo,
    cwd: &str,
    timeout_secs: Option<u64>,
    pipeline: PipelineSemantics,
) {
    result
        .metadata
        .insert("command".into(), serde_json::json!(args.command));
    result.metadata.insert("cwd".into(), serde_json::json!(cwd));
    result
        .metadata
        .insert("shell".into(), serde_json::json!(shell.name));
    result
        .metadata
        .insert("shellPath".into(), serde_json::json!(shell.path));
    result
        .metadata
        .insert("timeoutSecs".into(), serde_json::json!(timeout_secs));
    result
        .metadata
        .insert("pipelinePolicy".into(), serde_json::json!("strict"));
    result.metadata.insert(
        "pipelinePolicyEnforced".into(),
        serde_json::json!(pipeline.enforced),
    );
    result.metadata.insert(
        "pipelineStatusScope".into(),
        serde_json::json!(if pipeline.enforced {
            "allPipelineStages"
        } else {
            "lastPipelineStage"
        }),
    );
}

fn sudo_authentication_failed(output: &str) -> bool {
    const NEEDLES: &[&[u8]] = &[
        b"sudo: a terminal is required",
        b"sudo: a password is required",
        b"sudo: no tty present",
        b"sudo: sorry, you must have a tty",
        b"sudo: no askpass program specified",
    ];
    let bytes = output.as_bytes();
    NEEDLES
        .iter()
        .any(|needle| contains_ascii_ignore_case(bytes, needle))
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let Some(end) = haystack.len().checked_sub(needle.len()) else {
        return false;
    };
    let first_lower = first.to_ascii_lowercase();
    let first_upper = first.to_ascii_uppercase();
    for i in 0..=end {
        let byte = haystack[i];
        if (byte == first_lower || byte == first_upper)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return true;
        }
    }
    false
}

fn render_process_result(
    output: ProcessPresentation,
    intent: Option<String>,
    wait: EffectiveWait,
) -> ToolResult {
    if output.state.is_running() {
        background_result(
            output.id,
            intent,
            output.content,
            output.stdout_bytes,
            output.stderr_bytes,
            output.dropped_bytes,
            wait,
        )
    } else {
        render_completed(output, intent)
    }
}

fn render_completed(output: ProcessPresentation, intent: Option<String>) -> ToolResult {
    let ProcessPresentation {
        id: _,
        content: combined,
        stdout_bytes,
        stderr_bytes,
        dropped_bytes,
        state,
        killed_by_request,
    } = output;
    let status = state.status();
    let timed_out = matches!(state, HostProcessState::TimedOut { .. });
    let semantic_error = !killed_by_request
        && !matches!(state, HostProcessState::Exited { status: Some(0) })
        && sudo_authentication_failed(&combined);
    let execution_status = if killed_by_request {
        "killed"
    } else {
        match state {
            HostProcessState::Running {} => "running",
            HostProcessState::TimedOut { .. } => "timed_out",
            HostProcessState::Killed { .. } | HostProcessState::Cancelled { .. } => "cancelled",
            HostProcessState::Exited { status: Some(0) } => "succeeded",
            HostProcessState::Exited { .. } => "failed",
        }
    };
    let mut metadata = BTreeMap::from([
        ("shellId".into(), serde_json::Value::Null),
        (
            "executionStatus".into(),
            serde_json::json!(execution_status),
        ),
        ("exitCode".into(), serde_json::json!(status)),
        ("timedOut".into(), serde_json::json!(timed_out)),
        ("stdoutBytes".into(), serde_json::json!(stdout_bytes)),
        ("stderrBytes".into(), serde_json::json!(stderr_bytes)),
        ("droppedBytes".into(), serde_json::json!(dropped_bytes)),
        ("intent".into(), serde_json::json!(intent)),
    ]);
    if semantic_error {
        metadata.insert(
            "semanticError".into(),
            serde_json::json!("sudo_authentication_required"),
        );
    }
    let process_status = if killed_by_request {
        "Process was terminated as requested".into()
    } else {
        match state {
            HostProcessState::TimedOut { .. } => "Process timed out".into(),
            HostProcessState::Killed { .. } => "Process was killed".into(),
            HostProcessState::Cancelled { .. } => "Process was cancelled".into(),
            HostProcessState::Exited { .. } => {
                format!("Process exited with code {}", status.unwrap_or(-1))
            },
            HostProcessState::Running {} => "Process is still running".into(),
        }
    };
    let diagnostic = semantic_error.then_some(
        "Command output indicates sudo authentication failed. Do not retry with sudo; report the \
         missing privilege or dependency as blocked.",
    );
    let output = if combined.is_empty() {
        "(no output)".into()
    } else if let Some(diagnostic) = diagnostic {
        format!("{diagnostic}\n\n{combined}")
    } else {
        combined
    };
    let content = format!(
        "{process_status}. This process has finished; do not poll it again.\nOutput:\n{output}"
    );
    if matches!(execution_status, "succeeded" | "killed") {
        ToolResult::success(content).with_metadata(metadata)
    } else {
        ToolResult::error(content).with_metadata(metadata)
    }
}

fn background_result(
    id: String,
    intent: Option<String>,
    output: String,
    stdout_bytes: usize,
    stderr_bytes: usize,
    dropped_bytes: usize,
    wait: EffectiveWait,
) -> ToolResult {
    let status = match (wait.wait_ms, wait.clamped_from_ms) {
        (0, _) => "Process is still running.".into(),
        (waited_ms, Some(requested_ms)) => {
            format!(
                "Process is still running after {waited_ms}ms (wait clamped from \
                 {requested_ms}ms)."
            )
        },
        (waited_ms, None) => format!("Process is still running after {waited_ms}ms."),
    };
    let content = if output.is_empty() {
        format!("{status} Continue with shell_poll using shellId: {id}")
    } else {
        format!("{status} Continue with shell_poll using shellId: {id}\nOutput so far:\n{output}")
    };
    ToolResult::success(content).with_metadata(BTreeMap::from([
        ("shellId".into(), serde_json::json!(id)),
        ("executionStatus".into(), serde_json::json!("running")),
        ("timedOut".into(), serde_json::json!(false)),
        ("stdoutBytes".into(), serde_json::json!(stdout_bytes)),
        ("stderrBytes".into(), serde_json::json!(stderr_bytes)),
        ("droppedBytes".into(), serde_json::json!(dropped_bytes)),
        ("intent".into(), serde_json::json!(intent)),
    ]))
}

pub(super) fn definition() -> ToolDefinition {
    let shell = resolve_shell();
    ToolDefinition {
        name: "shell".into(),
        description: format!(
            concat!(
                "Executes a {shell} command and returns output. Each call starts a fresh shell; \
                 set cwd explicitly.\n\n",
                "When NOT to use:\n- File search or reading files → `grep`/`glob`/`read`\n",
                "- Interactive commands that require a TTY are not supported\n\n",
                "Tips:\n- yieldTimeMs controls how long this call waits (default 10000ms, capped \
                 at 600000ms). Commands that finish sooner return immediately; omit it for \
                 ordinary commands and estimate conservatively to avoid blocking on commands that \
                 might hang.\n",
                "- A running command returns shellId; continue, feed input, or stop it with \
                 `shell_poll`. Do not rerun it.\n",
                "- Set keepStdinOpen=true only when you plan to send follow-up input via \
                 `shell_poll`; otherwise stdin closes immediately after optional initial \
                 `stdin`.\n",
                "- runInBackground returns immediately (equivalent to yieldTimeMs=0). It does not \
                 set an execution timeout.\n",
                "- timeout is an optional 1-600s execution deadline that terminates the process, \
                 independent of yieldTimeMs and polling. Without timeout or configured \
                 shellTimeoutSecs, the process runs until exit or session cleanup.\n",
                "- Set cwd instead of using cd. Shell state does not persist between calls; use \
                 `shell_session` when you need persistent cwd, env vars, or activated \
                 virtualenvs.\n",
                "- Terminal results have no usable shellId; stop polling after exit, timeout, \
                 kill or cancellation.\n",
                "- Non-zero exit codes are errors."
            ),
            shell = shell.name,
        ),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute."
                },
                "intent": {
                    "type": "string",
                    "description": "Brief summary of why this command is run (shown in UI and approval prompts)."
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory for the command. Defaults to the session working directory."
                },
                "timeout": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Optional execution deadline in seconds (1-600s). Terminates the process if exceeded; independent of yieldTimeMs."
                },
                "stdin": {
                    "type": "string",
                    "description": "Optional text to write to the process stdin after startup."
                },
                "keepStdinOpen": {
                    "type": "boolean",
                    "description": "Keep stdin pipe open after startup so subsequent shell_poll calls can send input."
                },
                "runInBackground": {
                    "type": "boolean",
                    "description": "Return a shellId immediately without waiting (equivalent to yieldTimeMs=0). Does not set an execution timeout."
                },
                "yieldTimeMs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": HOST_PROCESS_MAX_WAIT_MS,
                    "description": "Wait budget in milliseconds for this response only (default 10000ms, capped at 600000ms). Commands that finish sooner return immediately; omit for ordinary commands and estimate conservatively to avoid blocking on hanging commands. Expiry returns shellId for shell_poll and does not terminate the process."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    }
}

pub(super) fn poll_definition() -> ToolDefinition {
    ToolDefinition {
        name: "shell_poll".into(),
        description: "Interact with a running shell process returned by `shell`: read incremental \
                      output, optionally send `stdin`, close stdin (`action='close_stdin'`), or \
                      terminate it (`action='kill'`). Stop polling once the process is terminal."
            .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "shellId": { "type": "string", "description": "Process ID returned by shell." },
                "blockUntilMs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": HOST_PROCESS_MAX_WAIT_MS,
                    "description": "Wait budget in milliseconds to collect output until exit or expiry (default 10000ms, capped at 600000ms). Does not change the command execution deadline."
                },
                "stdin": {
                    "type": "string",
                    "description": "Optional text to write to the running process stdin (requires keepStdinOpen=true on shell)."
                },
                "action": {
                    "type": "string",
                    "enum": ["poll", "close_stdin", "kill"],
                    "description": "Lifecycle action: 'poll' (default), 'close_stdin' (signal EOF after optional stdin), or 'kill' (terminate process)."
                }
            },
            "required": ["shellId"],
            "additionalProperties": false
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_start_and_poll_contracts_are_disjoint() {
        let cases = [
            (
                "start accepts only command fields",
                serde_json::json!({"command": "cargo test", "timeout": 30}),
                true,
                false,
            ),
            (
                "poll accepts only process fields",
                serde_json::json!({"shellId": "process-1", "blockUntilMs": 1_000}),
                false,
                true,
            ),
            (
                "mixed calls are rejected by both contracts",
                serde_json::json!({"command": "true", "shellId": "process-1"}),
                false,
                false,
            ),
        ];

        for (name, arguments, start_ok, poll_ok) in cases {
            assert_eq!(
                serde_json::from_value::<ShellStartArgs>(arguments.clone()).is_ok(),
                start_ok,
                "{name}"
            );
            assert_eq!(
                serde_json::from_value::<ShellPollArgs>(arguments).is_ok(),
                poll_ok,
                "{name}"
            );
        }

        let empty_poll = ShellPollArgs {
            shell_id: " ".into(),
            block_until_ms: None,
            stdin: None,
            action: ShellPollAction::Poll,
        };
        assert!(validate_poll(&empty_poll).is_err());
        let conflicting_kill = ShellPollArgs {
            shell_id: "process-1".into(),
            block_until_ms: None,
            stdin: Some("hi\n".into()),
            action: ShellPollAction::Kill,
        };
        assert!(validate_poll(&conflicting_kill).is_err());
        let valid_kill = ShellPollArgs {
            shell_id: "process-1".into(),
            block_until_ms: None,
            stdin: None,
            action: ShellPollAction::Kill,
        };
        assert!(validate_poll(&valid_kill).is_ok());
        for wait in [
            0,
            30_000,
            45_000,
            HOST_PROCESS_MAX_WAIT_MS,
            HOST_PROCESS_MAX_WAIT_MS + 1,
        ] {
            let start: ShellStartArgs = serde_json::from_value(serde_json::json!({
                "command": "true", "yieldTimeMs": wait,
            }))
            .unwrap();
            assert!(
                validate_start(&start).is_ok(),
                "wait={wait} should clamp instead of failing"
            );

            let poll: ShellPollArgs = serde_json::from_value(serde_json::json!({
                "shellId": "process-1", "blockUntilMs": wait,
            }))
            .unwrap();
            assert!(
                validate_poll(&poll).is_ok(),
                "blockUntilMs={wait} should clamp instead of failing"
            );
        }
        assert_eq!(
            resolve_wait_ms(None),
            EffectiveWait {
                wait_ms: DEFAULT_YIELD_TIME_MS,
                clamped_from_ms: None,
            }
        );
        assert_eq!(
            resolve_wait_ms(Some(45_000)),
            EffectiveWait {
                wait_ms: 45_000,
                clamped_from_ms: None,
            }
        );
        assert_eq!(
            resolve_wait_ms(Some(HOST_PROCESS_MAX_WAIT_MS + 5_000)),
            EffectiveWait {
                wait_ms: HOST_PROCESS_MAX_WAIT_MS,
                clamped_from_ms: Some(HOST_PROCESS_MAX_WAIT_MS + 5_000),
            }
        );
    }

    #[test]
    fn bounded_output_keeps_valid_utf8_head_and_tail_and_marks_omission() {
        let mut output = BoundedOutput::default();
        output.push("HEAD-ERR\n");
        output.push(&"x".repeat(MAX_RESPONSE_OUTPUT_BYTES));
        output.push("界界");

        assert!(output.dropped_bytes > 0);
        let rendered = output.into_string();
        assert!(rendered.starts_with("HEAD-ERR\n"));
        assert!(rendered.contains("bytes from middle"));
        assert!(rendered.ends_with("界界"));
    }

    #[test]
    fn shell_semantics_enforce_pipefail_where_supported_and_allow_powershell_pipelines() {
        let bash = ShellInfo {
            family: ShellFamily::Posix,
            name: "bash".into(),
            path: "/bin/bash".into(),
        };
        let powershell = ShellInfo {
            family: ShellFamily::PowerShell,
            name: "pwsh".into(),
            path: "pwsh".into(),
        };

        let (pipeline, policy) = prepare_shell_command(&bash, "printf x | cat");
        assert_eq!(pipeline, "set -o pipefail\nprintf x | cat");
        assert!(policy.enforced);

        let (pwsh_pipeline, pwsh_policy) =
            prepare_shell_command(&powershell, "Get-Item . | Format-List");
        assert_eq!(pwsh_pipeline, "Get-Item . | Format-List");
        assert!(!pwsh_policy.enforced);
        assert!(!has_pipeline_operator(&powershell, "Write-Output 'a|b'"));
        assert!(!has_pipeline_operator(
            &bash,
            "printf 'a|b' || printf fallback"
        ));
        assert!(sudo_authentication_failed(
            "sudo: a terminal is required to read the password"
        ));
    }

    #[test]
    fn rendered_process_results_leave_timing_to_the_session() {
        let succeeded = render_completed(
            ProcessPresentation {
                id: "success".into(),
                content: "done".into(),
                stdout_bytes: 4,
                stderr_bytes: 0,
                dropped_bytes: 0,
                state: HostProcessState::Exited { status: Some(0) },
                killed_by_request: false,
            },
            Some("verify".into()),
        );
        let failed = render_completed(
            ProcessPresentation {
                id: "failure".into(),
                content: "broken".into(),
                stdout_bytes: 0,
                stderr_bytes: 6,
                dropped_bytes: 0,
                state: HostProcessState::Exited { status: Some(2) },
                killed_by_request: false,
            },
            None,
        );
        let killed = render_completed(
            ProcessPresentation {
                id: "killed".into(),
                content: "server started".into(),
                stdout_bytes: 14,
                stderr_bytes: 0,
                dropped_bytes: 0,
                state: HostProcessState::Killed { status: None },
                killed_by_request: true,
            },
            Some("stop server".into()),
        );
        let running = background_result(
            "running".into(),
            None,
            "partial".into(),
            7,
            0,
            0,
            EffectiveWait {
                wait_ms: 0,
                clamped_from_ms: None,
            },
        );
        let running_waited = background_result(
            "running-waited".into(),
            None,
            String::new(),
            0,
            0,
            0,
            EffectiveWait {
                wait_ms: 45_000,
                clamped_from_ms: None,
            },
        );
        let running_clamped = background_result(
            "running-clamped".into(),
            None,
            String::new(),
            0,
            0,
            0,
            EffectiveWait {
                wait_ms: HOST_PROCESS_MAX_WAIT_MS,
                clamped_from_ms: Some(HOST_PROCESS_MAX_WAIT_MS + 10_000),
            },
        );

        assert!(!succeeded.is_error);
        assert_eq!(succeeded.error, None);
        assert_eq!(succeeded.metadata["executionStatus"], "succeeded");
        assert!(succeeded.metadata["shellId"].is_null());
        assert!(succeeded.content.contains("do not poll"));
        assert!(failed.is_error);
        assert_eq!(failed.error.as_deref(), Some(failed.content.as_str()));
        assert_eq!(failed.metadata["executionStatus"], "failed");
        assert!(!killed.is_error);
        assert_eq!(killed.metadata["executionStatus"], "killed");
        assert!(killed.metadata["shellId"].is_null());
        assert!(killed.content.contains("terminated as requested"));
        assert_eq!(running.metadata["executionStatus"], "running");
        assert!(
            running
                .content
                .starts_with("Process is still running. Continue")
        );
        assert!(
            running_waited
                .content
                .starts_with("Process is still running after 45000ms.")
        );
        assert!(
            running_clamped.content.starts_with(
                "Process is still running after 600000ms (wait clamped from 610000ms)."
            )
        );
        assert!(
            [
                &succeeded,
                &failed,
                &killed,
                &running,
                &running_waited,
                &running_clamped
            ]
            .into_iter()
            .all(|result| result.duration_ms.is_none())
        );
    }

    #[test]
    fn shell_args_accept_proactive_sandbox_escalation_fields() {
        // Static schema stays within Anthropic's strict coding-tool parameter budget;
        // `astrcode-session` dynamically injects `sandboxPermissions` only when confined with
        // `escalation = "on_request"`. `ShellStartArgs` always accepts and validates both fields.
        let def = definition();
        assert!(
            def.parameters["properties"]
                .get("sandboxPermissions")
                .is_none()
        );

        let escalated: ShellStartArgs = serde_json::from_value(serde_json::json!({
            "command": "docker ps",
            "sandboxPermissions": "require_escalated",
            "justification": "Query host Docker daemon"
        }))
        .expect("shell start args should accept sandboxPermissions and justification");
        assert!(validate_start(&escalated).is_ok());

        let invalid: ShellStartArgs = serde_json::from_value(serde_json::json!({
            "command": "docker ps",
            "sandboxPermissions": "root"
        }))
        .expect("deserializes unknown enum string for validation");
        assert!(validate_start(&invalid).is_err());
    }
}
