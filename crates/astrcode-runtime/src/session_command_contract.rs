use astrcode_core::types::TurnId;
use astrcode_extension_sdk::extension::CommandAvailability;

use crate::{session_manager::SessionManagerError, turn_scheduler::TurnScheduleError};

/// Source identifier emitted on wire DTOs for host built-in session commands.
pub const HOST_COMMAND_SOURCE: &str = "host";

/// Fixed priority for host built-in session commands (`/compact`, `/recap`).
/// Extensions registering the same command name with a strictly higher priority
/// shadow the built-in command.
pub const HOST_SESSION_COMMAND_PRIORITY: i32 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommandSource {
    Host,
    Extension(String),
}

impl SessionCommandSource {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Host => HOST_COMMAND_SOURCE,
            Self::Extension(id) => id.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionCommandEntry {
    pub name: String,
    pub source: SessionCommandSource,
    pub description: String,
    pub args_schema: Option<serde_json::Value>,
    pub requires_idle: bool,
    pub argument_completions: bool,
    pub priority: i32,
    pub availability: CommandAvailability,
}

#[derive(Clone)]
pub struct CommandList {
    pub commands: Vec<SessionCommandEntry>,
    pub keybindings: Vec<astrcode_extension_sdk::extension::Keybinding>,
    pub status_items: Vec<astrcode_extension_sdk::extension::StatusItem>,
}

/// Transport- and SDK-independent summary of a slash command for direct runtime consumers (e.g.
/// CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandSummary {
    pub name: String,
    pub description: String,
    pub needs_argument: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingSummary {
    pub key: String,
    pub command: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusItemSummary {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractiveCommandSurface {
    pub commands: Vec<SlashCommandSummary>,
    pub keybindings: Vec<KeybindingSummary>,
    pub status_items: Vec<StatusItemSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableModelsSnapshot {
    pub active_profile: String,
    pub active_model: String,
    /// Configured `profile/model` entries with the active model ordered first when present.
    pub models: Vec<String>,
}

/// 用户输入提交结果：被接受进入 Turn，或被斜杠命令处理。
#[derive(Debug)]
pub enum PromptSubmission {
    Accepted { turn_id: TurnId },
    Handled { message: String },
}

/// 跟踪式输入提交结果（供 ACP 等需等待单轮完成信号的协议使用）。
#[derive(Debug)]
pub enum TrackedPromptSubmission {
    Started {
        turn_id: TurnId,
        completion: tokio::sync::oneshot::Receiver<crate::turn_scheduler::TurnCompletion>,
    },
    Handled {
        message: String,
        is_error: bool,
    },
}

#[derive(Debug)]
pub enum CommandInvocation {
    Display { content: String, is_error: bool },
    Handled { message: String },
    Started { turn_id: TurnId },
}

impl CommandInvocation {
    pub fn into_prompt_submission(self) -> PromptSubmission {
        match self {
            Self::Display { content, is_error } => PromptSubmission::Handled {
                message: if is_error {
                    format!("Error: {content}")
                } else {
                    content
                },
            },
            Self::Handled { message } => PromptSubmission::Handled { message },
            Self::Started { turn_id } => PromptSubmission::Accepted { turn_id },
        }
    }
}

/// Session command application error.
#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    #[error("A turn is already running")]
    TurnAlreadyRunning,
    #[error("No active turn")]
    NoActiveTurn,
    #[error("No active session")]
    NoActiveSession,
    #[error("Session not found: {0}")]
    SessionNotFound(String),
    #[error("Unknown command: /{0}")]
    UnknownCommand(String),
    #[error("Cannot compact while a turn is running")]
    CompactBlocked,
    #[error("Approval unavailable: {0}")]
    ApprovalUnavailable(String),
    #[error(transparent)]
    SessionManager(SessionManagerError),
    #[error(transparent)]
    Session(astrcode_session::SessionError),
    #[error(transparent)]
    Turn(astrcode_session::TurnError),
    #[error("LLM error: {0}")]
    Llm(#[source] astrcode_core::llm::LlmError),
    #[error(transparent)]
    Extension(astrcode_extension_sdk::extension::ExtensionError),
    #[error("Session close failed: {0}")]
    SessionClose(String),
    #[error("Config publication failed: {0}")]
    ConfigPublication(String),
    /// 验证失败或状态不满足前置条件。
    #[error("Invalid request: {0}")]
    InvalidRequest(String),
}

impl From<SessionManagerError> for HandlerError {
    fn from(error: SessionManagerError) -> Self {
        match error {
            error if error.is_not_found() => Self::SessionNotFound(error.to_string()),
            SessionManagerError::InvalidCursor(message)
            | SessionManagerError::InvalidRequest(message) => Self::InvalidRequest(message),
            error => Self::SessionManager(error),
        }
    }
}

impl From<TurnScheduleError> for HandlerError {
    fn from(error: TurnScheduleError) -> Self {
        match error {
            TurnScheduleError::TurnAlreadyRunning => Self::TurnAlreadyRunning,
            TurnScheduleError::NoActiveTurn => Self::NoActiveTurn,
            TurnScheduleError::QueueFull { .. }
            | TurnScheduleError::EmptyInput
            | TurnScheduleError::InputTooLarge { .. } => Self::InvalidRequest(error.to_string()),
            TurnScheduleError::SessionNotFound(message) => Self::SessionNotFound(message),
            TurnScheduleError::SessionManager(error) => Self::from(error),
            TurnScheduleError::Session(error) | TurnScheduleError::EventEmit(error) => {
                Self::Session(error)
            },
            TurnScheduleError::Turn(error) => Self::Turn(error),
            error @ (TurnScheduleError::RecycleRelationRollbackFailed { .. }
            | TurnScheduleError::DeleteRelationUpdateFailed { .. }
            | TurnScheduleError::ChildRelationConflict { .. }
            | TurnScheduleError::CompletionOwnershipLost { .. }
            | TurnScheduleError::BackgroundTasksClosed) => Self::SessionClose(error.to_string()),
        }
    }
}

/// 解析后的斜杠命令。
pub struct ParsedSlashCommand {
    pub name: String,
    pub arguments: String,
}

impl ParsedSlashCommand {
    pub fn has_name(&self) -> bool {
        !self.name.trim().trim_start_matches('/').is_empty()
    }
}

/// 解析斜杠命令，如 "/compact arg1 arg2"。
/// 返回 None 表示不是斜杠命令。
pub fn parse_slash_command(text: &str) -> Option<ParsedSlashCommand> {
    let trimmed = text.trim();
    let body = trimmed.strip_prefix('/')?.trim();
    if body.is_empty() {
        return Some(ParsedSlashCommand {
            name: String::new(),
            arguments: String::new(),
        });
    }

    let (name, arguments) = body
        .split_once(char::is_whitespace)
        .map(|(name, arguments)| (name, arguments.trim()))
        .unwrap_or((body, ""));

    Some(ParsedSlashCommand {
        name: name.to_ascii_lowercase(),
        arguments: arguments.to_string(),
    })
}
