//! Strict-schema model tools (`sandbox_exec`, `sandbox_python`, `sandbox_files`) executing inside
//! the session's isolated container (dual-world Option A).

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::ExtensionToolDefinition,
    extension::{ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    tool::{
        HostResource, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan,
        ToolPromptMetadata, ToolPromptTag, ToolResult, tool_metadata,
    },
};
use serde::Deserialize;
use serde_json::json;

use crate::driver::{ContainerError, ContainerExecRequest, ContainerPool};

pub(crate) const TOOL_SANDBOX_EXEC: &str = "sandbox_exec";
pub(crate) const TOOL_SANDBOX_PYTHON: &str = "sandbox_python";
pub(crate) const TOOL_SANDBOX_FILES: &str = "sandbox_files";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SandboxExecArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SandboxPythonArgs {
    code: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SandboxFileAction {
    Read,
    Write,
    List,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SandboxFilesArgs {
    action: SandboxFileAction,
    path: String,
    #[serde(default)]
    content: Option<String>,
}

pub(crate) fn sandbox_exec_definition() -> ExtensionToolDefinition {
    ExtensionToolDefinition::from_definition(ToolDefinition {
        name: TOOL_SANDBOX_EXEC.into(),
        description: "Execute a shell command inside the session's isolated container sandbox \
                      (Docker or Shipyard). State inside the container persists for the duration \
                      of the session."
            .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "POSIX shell command to execute inside the isolated container."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory inside the container (defaults to container workdir)."
                },
                "timeoutSecs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Optional execution timeout in seconds (1-600)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    })
    .with_prompt(ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::System))
}

pub(crate) fn sandbox_python_definition() -> ExtensionToolDefinition {
    ExtensionToolDefinition::from_definition(ToolDefinition {
        name: TOOL_SANDBOX_PYTHON.into(),
        description: "Run a Python 3 snippet inside the session's isolated container sandbox \
                      (useful for data analysis, math, parsing, or untrusted code execution)."
            .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Python 3 source code passed to `python3 -` inside the container."
                },
                "timeoutSecs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Optional execution timeout in seconds (1-600)."
                }
            },
            "required": ["code"],
            "additionalProperties": false
        }),
    })
    .with_prompt(ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::System))
}

pub(crate) fn sandbox_files_definition() -> ExtensionToolDefinition {
    ExtensionToolDefinition::from_definition(ToolDefinition {
        name: TOOL_SANDBOX_FILES.into(),
        description: "Read, write, or list files inside the session's isolated container sandbox."
            .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["read", "write", "list"],
                    "description": "File operation inside the container: 'read', 'write', or 'list'."
                },
                "path": {
                    "type": "string",
                    "description": "Path inside the container (relative to container workdir or absolute POSIX path)."
                },
                "content": {
                    "type": "string",
                    "description": "UTF-8 file content to write (required when action is 'write')."
                }
            },
            "required": ["action", "path"],
            "additionalProperties": false
        }),
    })
    .with_prompt(ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::Filesystem))
}

pub(crate) struct SandboxToolHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ToolHandler for SandboxToolHandler {
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        match ctx.tool_name() {
            TOOL_SANDBOX_EXEC => {
                let args: SandboxExecArgs = ctx.arguments()?;
                if args.command.trim().is_empty() {
                    return Err(invalid_tool_arg("`command` must not be empty"));
                }
                if let Some(secs) = args.timeout_secs
                    && !(1..=600).contains(&secs)
                {
                    return Err(invalid_tool_arg("`timeoutSecs` must be between 1 and 600"));
                }
            },
            TOOL_SANDBOX_PYTHON => {
                let args: SandboxPythonArgs = ctx.arguments()?;
                if args.code.trim().is_empty() {
                    return Err(invalid_tool_arg("`code` must not be empty"));
                }
                if let Some(secs) = args.timeout_secs
                    && !(1..=600).contains(&secs)
                {
                    return Err(invalid_tool_arg("`timeoutSecs` must be between 1 and 600"));
                }
            },
            TOOL_SANDBOX_FILES => {
                let args: SandboxFilesArgs = ctx.arguments()?;
                if args.path.trim().is_empty() {
                    return Err(invalid_tool_arg("`path` must not be empty"));
                }
                if args.action == SandboxFileAction::Write && args.content.is_none() {
                    return Err(invalid_tool_arg(
                        "`content` is required when `action` is `write`",
                    ));
                }
            },
            other => return Err(ExtensionError::NotFound(other.into())),
        }
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let session_id = ctx.session_id().to_string();
        let workspace = ctx.working_dir().to_path_buf();
        let result = match ctx.tool_name() {
            TOOL_SANDBOX_EXEC => {
                let args: SandboxExecArgs = ctx.arguments()?;
                self.run_exec(&session_id, &workspace, args).await
            },
            TOOL_SANDBOX_PYTHON => {
                let args: SandboxPythonArgs = ctx.arguments()?;
                self.run_python(&session_id, &workspace, args).await
            },
            TOOL_SANDBOX_FILES => {
                let args: SandboxFilesArgs = ctx.arguments()?;
                self.run_files(&session_id, &workspace, args).await
            },
            other => return Err(ExtensionError::NotFound(other.into())),
        };
        Ok(result.into())
    }
}

impl SandboxToolHandler {
    async fn run_exec(
        &self,
        session_id: &str,
        workspace: &std::path::Path,
        args: SandboxExecArgs,
    ) -> ToolResult {
        match self
            .pool
            .exec(
                session_id,
                Some(workspace),
                ContainerExecRequest {
                    command: args.command,
                    cwd: args.cwd,
                    timeout_secs: args.timeout_secs,
                    stdin: None,
                },
            )
            .await
        {
            Ok((handle, out)) => render_exec_tool_result(&handle.id, handle.backend.as_str(), out),
            Err(error) => container_error_to_tool_result(error),
        }
    }

    async fn run_python(
        &self,
        session_id: &str,
        workspace: &std::path::Path,
        args: SandboxPythonArgs,
    ) -> ToolResult {
        match self
            .pool
            .exec(
                session_id,
                Some(workspace),
                ContainerExecRequest {
                    command: "python3 -".to_owned(),
                    cwd: None,
                    timeout_secs: args.timeout_secs,
                    stdin: Some(args.code),
                },
            )
            .await
        {
            Ok((handle, out)) => render_exec_tool_result(&handle.id, handle.backend.as_str(), out),
            Err(error) => container_error_to_tool_result(error),
        }
    }

    async fn run_files(
        &self,
        session_id: &str,
        workspace: &std::path::Path,
        args: SandboxFilesArgs,
    ) -> ToolResult {
        match args.action {
            SandboxFileAction::Read => match self
                .pool
                .read_file(session_id, Some(workspace), &args.path)
                .await
            {
                Ok((handle, path, content)) => {
                    ToolResult::success(content).with_metadata(tool_metadata([
                        ("containerId", json!(handle.id)),
                        ("backend", json!(handle.backend.as_str())),
                        ("path", json!(path)),
                    ]))
                },
                Err(error) => container_error_to_tool_result(error),
            },
            SandboxFileAction::Write => {
                let Some(content) = args.content else {
                    return ToolResult::error("`content` is required when `action` is `write`");
                };
                match self
                    .pool
                    .write_file(session_id, Some(workspace), &args.path, &content)
                    .await
                {
                    Ok((handle, path, bytes)) => ToolResult::success(format!(
                        "Wrote {bytes} bytes to `{path}` in container `{}`.",
                        handle.id
                    ))
                    .with_metadata(tool_metadata([
                        ("containerId", json!(handle.id)),
                        ("backend", json!(handle.backend.as_str())),
                        ("path", json!(path)),
                        ("bytesWritten", json!(bytes)),
                    ])),
                    Err(error) => container_error_to_tool_result(error),
                }
            },
            SandboxFileAction::List => match self
                .pool
                .list_files(session_id, Some(workspace), &args.path)
                .await
            {
                Ok((handle, path, entries)) => {
                    let body = if entries.is_empty() {
                        format!("Directory `{path}` is empty.")
                    } else {
                        entries
                            .iter()
                            .map(|entry| {
                                if entry.is_dir {
                                    format!("{}/", entry.name)
                                } else {
                                    entry.name.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    ToolResult::success(body).with_metadata(tool_metadata([
                        ("containerId", json!(handle.id)),
                        ("backend", json!(handle.backend.as_str())),
                        ("path", json!(path)),
                        ("entryCount", json!(entries.len())),
                    ]))
                },
                Err(error) => container_error_to_tool_result(error),
            },
        }
    }
}

fn render_exec_tool_result(
    container_id: &str,
    backend: &str,
    out: crate::driver::ContainerExecOutput,
) -> ToolResult {
    let mut parts = Vec::new();
    if out.timed_out {
        parts.push("Container command timed out.".to_owned());
    } else {
        parts.push(format!("Exit code: {}", out.exit_code));
    }
    if !out.stdout.is_empty() {
        parts.push(format!("Stdout:\n{}", out.stdout));
    }
    if !out.stderr.is_empty() {
        parts.push(format!("Stderr:\n{}", out.stderr));
    }
    if out.stdout.is_empty() && out.stderr.is_empty() {
        parts.push("(no output)".to_owned());
    }
    if out.truncated {
        parts.push("[output truncated]".to_owned());
    }
    let text = parts.join("\n");
    let metadata = tool_metadata([
        ("containerId", json!(container_id)),
        ("backend", json!(backend)),
        ("exitCode", json!(out.exit_code)),
        ("timedOut", json!(out.timed_out)),
        ("truncated", json!(out.truncated)),
    ]);
    if out.timed_out || out.exit_code != 0 {
        ToolResult::error(text).with_metadata(metadata)
    } else {
        ToolResult::success(text).with_metadata(metadata)
    }
}

fn container_error_to_tool_result(error: ContainerError) -> ToolResult {
    ToolResult::error(error.to_string())
}

fn invalid_tool_arg(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message.into(),
        "check tool parameters against schema".to_owned(),
    )
}
