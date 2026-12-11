//! Process wire contracts and boundary constants.

use serde::{Deserialize, Serialize};

pub const HOST_PROCESS_DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const HOST_PROCESS_MAX_TIMEOUT_MS: u64 = 600_000;
pub const HOST_PROCESS_MAX_STDIN_BYTES: usize = 1024 * 1024;
pub const HOST_PROCESS_MAX_WAIT_MS: u64 = 600_000;

use super::{
    deserialize_bounded_utf8, deserialize_optional_bounded_utf8, serialize_bounded_utf8,
    validate_bounded_utf8, validate_optional_bounded_utf8,
};
use crate::wire::operation::ValidateHostRequest;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessRequest {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_process_stdin",
        deserialize_with = "deserialize_process_stdin"
    )]
    pub stdin: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_process_timeout_ms"
    )]
    pub timeout_ms: Option<u64>,
}

impl HostProcessRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            stdin: None,
            timeout_ms: None,
        }
    }
}

impl ValidateHostRequest for HostProcessRequest {
    fn validate(&self) -> Result<(), String> {
        validate_optional_bounded_utf8(
            self.stdin.as_deref(),
            HOST_PROCESS_MAX_STDIN_BYTES,
            "stdin",
        )?;
        validate_optional_process_timeout_ms(self.timeout_ms)
    }
}

bounded_utf8_serde_fns!(
    serialize_process_stdin,
    deserialize_process_stdin,
    Option<String>,
    HOST_PROCESS_MAX_STDIN_BYTES,
    "stdin"
);

/// Wire response for `astrcode.process.spawn`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessOutput {
    pub status: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub combined: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub combined_truncated: bool,
}

/// Lifetime owner for a process handle.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostProcessLifetime {
    /// Terminate when the current tool invocation is cancelled.
    Call,
    /// Remain available until explicitly killed or the owning session/extension is closed.
    #[default]
    Session,
}

/// Starts a process that remains owned by the current session and extension.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessStartRequest {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub lifetime: HostProcessLifetime,
    /// Optional execution deadline. Omission keeps the process alive until exit or owner cleanup.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_process_timeout_ms"
    )]
    pub timeout_ms: Option<u64>,
}

impl HostProcessStartRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            lifetime: HostProcessLifetime::Session,
            timeout_ms: None,
        }
    }
}

impl ValidateHostRequest for HostProcessStartRequest {
    fn validate(&self) -> Result<(), String> {
        validate_optional_process_timeout_ms(self.timeout_ms)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessHandleOutput {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessTargetRequest {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessReadRequest {
    pub id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_process_wait_ms"
    )]
    pub wait_ms: Option<u64>,
}

impl ValidateHostRequest for HostProcessReadRequest {
    fn validate(&self) -> Result<(), String> {
        validate_optional_process_wait_ms(self.wait_ms)
    }
}

fn validate_optional_process_timeout_ms(timeout_ms: Option<u64>) -> Result<(), String> {
    if let Some(timeout_ms) = timeout_ms
        && !(1..=HOST_PROCESS_MAX_TIMEOUT_MS).contains(&timeout_ms)
    {
        return Err(format!(
            "timeout_ms must be between 1 and {HOST_PROCESS_MAX_TIMEOUT_MS}"
        ));
    }
    Ok(())
}

fn deserialize_optional_process_timeout_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    validate_optional_process_timeout_ms(value)
        .map(|()| value)
        .map_err(serde::de::Error::custom)
}

fn validate_optional_process_wait_ms(wait_ms: Option<u64>) -> Result<(), String> {
    if let Some(wait_ms) = wait_ms
        && wait_ms > HOST_PROCESS_MAX_WAIT_MS
    {
        return Err(format!(
            "wait_ms must not exceed {HOST_PROCESS_MAX_WAIT_MS}"
        ));
    }
    Ok(())
}

fn deserialize_optional_process_wait_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<u64>::deserialize(deserializer)?;
    validate_optional_process_wait_ms(value)
        .map(|()| value)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessReadOutput {
    pub id: String,
    pub stdout: String,
    pub stderr: String,
    pub combined: String,
    pub dropped_bytes: usize,
    pub state: HostProcessState,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostProcessState {
    Running {},
    Exited { status: Option<i32> },
    TimedOut { status: Option<i32> },
    Killed { status: Option<i32> },
    Cancelled { status: Option<i32> },
}

impl Default for HostProcessState {
    fn default() -> Self {
        Self::Running {}
    }
}

impl HostProcessState {
    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running {})
    }

    pub const fn status(self) -> Option<i32> {
        match self {
            Self::Running {} => None,
            Self::Exited { status }
            | Self::TimedOut { status }
            | Self::Killed { status }
            | Self::Cancelled { status } => status,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessInputRequest {
    pub id: String,
    pub action: HostProcessInputAction,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostProcessInputAction {
    Write {
        #[serde(
            serialize_with = "serialize_process_input",
            deserialize_with = "deserialize_process_input"
        )]
        input: String,
    },
    Close,
}

impl ValidateHostRequest for HostProcessInputRequest {
    fn validate(&self) -> Result<(), String> {
        match &self.action {
            HostProcessInputAction::Write { input } => {
                validate_bounded_utf8(input, HOST_PROCESS_MAX_STDIN_BYTES, "input")
            },
            HostProcessInputAction::Close => Ok(()),
        }
    }
}

bounded_utf8_serde_fns!(
    serialize_process_input,
    deserialize_process_input,
    String,
    HOST_PROCESS_MAX_STDIN_BYTES,
    "input"
);

impl HostProcessInputRequest {
    pub fn write(id: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            action: HostProcessInputAction::Write {
                input: input.into(),
            },
        }
    }

    pub fn close(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            action: HostProcessInputAction::Close,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessStatusOutput {
    pub id: String,
    pub state: HostProcessState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostProcessListOutput {
    pub processes: Vec<HostProcessStatusOutput>,
}
