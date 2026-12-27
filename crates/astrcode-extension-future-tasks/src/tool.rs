//! Agent-facing `future_task` tool for creating, editing, listing, and deleting Future Tasks.

use std::{path::Path, sync::Arc};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    hostpaths::is_path_within,
    tool::{
        HostResource, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan,
        ToolPromptMetadata, ToolPromptTag, ToolResult, tool_metadata,
    },
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;

use crate::{
    db::{CreateTaskInput, FutureTask, UpdateTaskInput, normalize_optional},
    scheduler::FutureTaskRuntime,
};

pub(crate) const FUTURE_TASK_TOOL_NAME: &str = "future_task";

pub(crate) fn future_task_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: FUTURE_TASK_TOOL_NAME.into(),
        description: ("Manage Future Tasks (scheduled recurring cron tasks and one-time future \
                       tasks) that automatically start an AstrCode session in a workspace at the \
                       scheduled time.\n- action='create': schedule a recurring cron task \
                       (runOnce=false with cronExpression) or a one-time task (runOnce=true with \
                       runAt). Defaults workingDir to the current workspace.\n- action='edit': \
                       update an existing task by taskId.\n- action='list': list all future \
                       tasks and their schedules.\n- action='delete': remove a task by taskId.")
            .into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "edit", "delete", "list"],
                    "description": "Action to perform. 'list' needs no extra fields. 'delete' requires taskId. 'edit' requires taskId plus fields to update."
                },
                "taskId": {
                    "type": "string",
                    "description": "Task ID. Required for action='edit' and action='delete'."
                },
                "name": {
                    "type": "string",
                    "description": "Short descriptive title for the task."
                },
                "prompt": {
                    "type": "string",
                    "description": "Detailed instructions the future agent will execute when triggered."
                },
                "runOnce": {
                    "type": "boolean",
                    "description": "When true, run once at runAt and disable automatically after firing. Default false."
                },
                "cronExpression": {
                    "type": "string",
                    "description": "5-field cron expression (min hour dom mon dow) for recurring tasks, e.g. '0 9 * * *' or '0 9 * * mon-fri'."
                },
                "runAt": {
                    "type": "string",
                    "description": "ISO-8601 datetime for one-time tasks, e.g. '2026-12-10T09:00:00+08:00' or local '2026-12-10T09:00'."
                },
                "timezone": {
                    "type": "string",
                    "description": "Optional IANA timezone name (e.g. 'Asia/Shanghai', 'UTC'). Defaults to host system timezone."
                },
                "workingDir": {
                    "type": "string",
                    "description": "Workspace directory for the launched session. Defaults to the current session workspace on create."
                },
                "modelPreference": {
                    "type": "string",
                    "description": "Optional model override for this task."
                },
                "enabled": {
                    "type": "boolean",
                    "description": "Whether the task is active. Default true on create."
                }
            },
            "required": ["action"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn future_task_tool_prompt() -> ToolPromptMetadata {
    ToolPromptMetadata::new(
        "Use `future_task` whenever the user asks to schedule, remind, inspect, edit, pause, or \
         cancel future recurring or one-time tasks. Prefer named weekdays like `mon-fri` or \
         `sat,sun` in cron expressions, and include explicit timezone offsets in `runAt` when \
         known.",
    )
    .prompt_tag(ToolPromptTag::Planning)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FutureTaskToolArgs {
    action: String,
    task_id: Option<String>,
    name: Option<String>,
    prompt: Option<String>,
    run_once: Option<bool>,
    cron_expression: Option<String>,
    run_at: Option<String>,
    timezone: Option<String>,
    working_dir: Option<String>,
    model_preference: Option<String>,
    enabled: Option<bool>,
}

pub(crate) struct FutureTaskToolHandler {
    pub runtime: Arc<FutureTaskRuntime>,
}

#[async_trait::async_trait]
impl ToolHandler for FutureTaskToolHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        if ctx.tool_name() != FUTURE_TASK_TOOL_NAME {
            return Err(ExtensionError::NotFound(ctx.tool_name().into()));
        }
        let args: FutureTaskToolArgs = ctx.arguments()?;
        let session_workspace = ctx.working_dir().to_path_buf();

        let result = match args.action.trim().to_ascii_lowercase().as_str() {
            "create" => self.handle_create(args, &session_workspace).await,
            "edit" => self.handle_edit(args, &session_workspace).await,
            "list" => self.handle_list().await,
            "delete" => self.handle_delete(args).await,
            other => Ok(tool_error(format!(
                "unsupported action `{other}`: expected one of create, edit, list, delete"
            ))),
        };

        match result {
            Ok(tool_result) => Ok(tool_result.into()),
            Err(ExtensionError::InvalidInput { message, .. })
            | Err(ExtensionError::NotFound(message)) => Ok(tool_error(message).into()),
            Err(err) => Err(err),
        }
    }
}

impl FutureTaskToolHandler {
    async fn handle_create(
        &self,
        args: FutureTaskToolArgs,
        session_workspace: &Path,
    ) -> Result<ToolResult, ExtensionError> {
        let prompt = args.prompt.unwrap_or_default().trim().to_owned();
        if prompt.is_empty() {
            return Ok(tool_error("prompt is required when action='create'"));
        }
        let name = normalize_optional(args.name).unwrap_or_else(|| derive_default_name(&prompt));
        let working_dir = match normalize_optional(args.working_dir) {
            Some(requested) => match resolve_scoped_working_dir(session_workspace, &requested) {
                Ok(dir) => dir,
                Err(message) => return Ok(tool_error(message)),
            },
            None => session_workspace.to_string_lossy().into_owned(),
        };
        let run_once = args.run_once.unwrap_or(false);
        let enabled = args.enabled.unwrap_or(true);

        let input = CreateTaskInput {
            name,
            run_once,
            cron_expr: args.cron_expression,
            run_at: args.run_at,
            timezone: args.timezone,
            working_dir,
            prompt,
            model_preference: args.model_preference,
            enabled,
        };
        let task = self
            .runtime
            .with_db(move |db| db.create_task(input, Timestamp::now()))
            .await?;
        self.runtime.notify_schedule_changed();

        let summary = format!(
            "Scheduled future task `{id}` ({name}) — {schedule}, workspace: {dir}, next run: \
             {next}.",
            id = task.id,
            name = task.name,
            schedule = schedule_summary(&task),
            dir = task.working_dir,
            next = task.next_run_at.as_deref().unwrap_or("disabled"),
        );
        let metadata = tool_metadata([
            ("action", json!("create")),
            ("taskId", json!(task.id)),
            ("taskName", json!(task.name)),
            ("schedule", json!(schedule_summary(&task))),
            ("nextRunAt", json!(task.next_run_at)),
            ("runOnce", json!(task.run_once)),
            ("enabled", json!(task.enabled)),
        ]);
        Ok(ToolResult::text(summary, false, metadata))
    }

    async fn handle_edit(
        &self,
        args: FutureTaskToolArgs,
        session_workspace: &Path,
    ) -> Result<ToolResult, ExtensionError> {
        let Some(task_id) = normalize_optional(args.task_id) else {
            return Ok(tool_error("taskId is required when action='edit'"));
        };

        let has_changes = args.name.is_some()
            || args.prompt.is_some()
            || args.run_once.is_some()
            || args.cron_expression.is_some()
            || args.run_at.is_some()
            || args.timezone.is_some()
            || args.working_dir.is_some()
            || args.model_preference.is_some()
            || args.enabled.is_some();
        if !has_changes {
            return Ok(tool_error(
                "no editable fields were provided for action='edit'",
            ));
        }

        let working_dir = match normalize_optional(args.working_dir) {
            Some(requested) => match resolve_scoped_working_dir(session_workspace, &requested) {
                Ok(dir) => Some(dir),
                Err(message) => return Ok(tool_error(message)),
            },
            None => None,
        };

        let patch = UpdateTaskInput {
            name: args.name,
            run_once: args.run_once,
            cron_expr: args.cron_expression.map(Some),
            run_at: args.run_at.map(Some),
            timezone: args.timezone.map(Some),
            working_dir,
            prompt: args.prompt,
            model_preference: args.model_preference.map(Some),
            enabled: args.enabled,
        };
        let task = self
            .runtime
            .with_db(move |db| db.update_task(&task_id, patch, Timestamp::now()))
            .await?;
        self.runtime.notify_schedule_changed();

        let summary = format!(
            "Updated future task `{id}` ({name}) — {schedule}, enabled: {enabled}, next run: \
             {next}.",
            id = task.id,
            name = task.name,
            schedule = schedule_summary(&task),
            enabled = task.enabled,
            next = task.next_run_at.as_deref().unwrap_or("disabled"),
        );
        let metadata = tool_metadata([
            ("action", json!("edit")),
            ("taskId", json!(task.id)),
            ("taskName", json!(task.name)),
            ("schedule", json!(schedule_summary(&task))),
            ("nextRunAt", json!(task.next_run_at)),
            ("enabled", json!(task.enabled)),
        ]);
        Ok(ToolResult::text(summary, false, metadata))
    }

    async fn handle_list(&self) -> Result<ToolResult, ExtensionError> {
        let tasks = self.runtime.with_db(|db| db.list_tasks()).await?;

        let count = tasks.len();
        let text = if tasks.is_empty() {
            "No future tasks are currently scheduled.".to_owned()
        } else {
            let mut lines = Vec::with_capacity(count + 1);
            lines.push(format!("Future tasks ({count}):"));
            for task in &tasks {
                let status = if task.enabled { "enabled" } else { "paused" };
                let next = task.next_run_at.as_deref().unwrap_or("none");
                lines.push(format!(
                    "- [{status}] `{id}` {name} | {schedule} | next: {next} | dir: {dir}",
                    id = task.id,
                    name = task.name,
                    schedule = schedule_summary(task),
                    dir = task.working_dir,
                ));
            }
            lines.join("\n")
        };

        let metadata = tool_metadata([
            ("action", json!("list")),
            ("count", json!(count)),
            ("tasks", json!(tasks)),
        ]);
        Ok(ToolResult::text(text, false, metadata))
    }

    async fn handle_delete(&self, args: FutureTaskToolArgs) -> Result<ToolResult, ExtensionError> {
        let Some(task_id) = normalize_optional(args.task_id) else {
            return Ok(tool_error("taskId is required when action='delete'"));
        };

        let deleted = self.runtime.delete_task(&task_id).await?;
        if !deleted {
            return Ok(tool_error(format!("future task `{task_id}` not found")));
        }

        let metadata = tool_metadata([("action", json!("delete")), ("taskId", json!(task_id))]);
        Ok(ToolResult::text(
            format!("Deleted future task `{task_id}`."),
            false,
            metadata,
        ))
    }
}

fn resolve_scoped_working_dir(session_workspace: &Path, requested: &str) -> Result<String, String> {
    let candidate = Path::new(requested);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        session_workspace.join(candidate)
    };
    if !is_path_within(session_workspace, &resolved) {
        return Err(format!(
            "workingDir `{requested}` must stay within the current session workspace `{}`",
            session_workspace.display()
        ));
    }
    Ok(resolved.to_string_lossy().into_owned())
}

fn tool_error(message: impl Into<String>) -> ToolResult {
    let message = message.into();
    let metadata = tool_metadata([("error", json!(&message))]);
    ToolResult::text(message, true, metadata)
}

fn derive_default_name(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or(prompt).trim();
    let out: String = first_line.chars().take(40).collect();
    if out.is_empty() {
        "Future task".to_owned()
    } else {
        out
    }
}

fn schedule_summary(task: &FutureTask) -> String {
    if task.run_once {
        format!(
            "one-time at {}",
            task.run_at.as_deref().unwrap_or("unscheduled")
        )
    } else {
        let expr = task.cron_expr.as_deref().unwrap_or("");
        match task.timezone.as_deref() {
            Some(tz) => format!("cron `{expr}` ({tz})"),
            None => format!("cron `{expr}`"),
        }
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::testing::ToolContextBuilder;

    use super::*;
    use crate::db::FutureTaskDb;

    fn test_handler() -> (tempfile::TempDir, FutureTaskToolHandler) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(FutureTaskDb::open(&dir.path().join("future_tasks.db")).unwrap());
        let runtime = Arc::new(FutureTaskRuntime::with_db_for_test(db));
        (dir, FutureTaskToolHandler { runtime })
    }

    #[tokio::test]
    async fn future_task_tool_supports_create_edit_list_and_delete() {
        let (_dir, handler) = test_handler();

        // Create recurring task inheriting workspace working_dir from ToolContext.
        let create_ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .session("test-session", "/workspace/demo", None)
            .arguments(json!({
                "action": "create",
                "name": "Morning audit",
                "prompt": "Run cargo test and summarize failures.",
                "cronExpression": "0 9 * * mon-fri",
                "timezone": "UTC"
            }))
            .build();
        let (created, _) = handler.execute(create_ctx).await.unwrap().into_parts();
        assert!(!created.is_error, "{}", created.content);
        let task_id = created.metadata["taskId"].as_str().unwrap().to_owned();

        // List returns the created task.
        let list_ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .arguments(json!({ "action": "list" }))
            .build();
        let (listed, _) = handler.execute(list_ctx).await.unwrap().into_parts();
        assert!(!listed.is_error);
        assert_eq!(listed.metadata["count"], 1);
        assert!(listed.content.contains("Morning audit"));
        assert!(listed.content.contains("/workspace/demo"));

        // Edit pauses the task.
        let edit_ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .arguments(json!({
                "action": "edit",
                "taskId": task_id,
                "enabled": false
            }))
            .build();
        let (edited, _) = handler.execute(edit_ctx).await.unwrap().into_parts();
        assert!(!edited.is_error, "{}", edited.content);
        assert_eq!(edited.metadata["enabled"], false);

        // Delete removes the task cleanly.
        let delete_ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .arguments(json!({
                "action": "delete",
                "taskId": edited.metadata["taskId"].as_str().unwrap()
            }))
            .build();
        let (deleted, _) = handler.execute(delete_ctx).await.unwrap().into_parts();
        assert!(!deleted.is_error, "{}", deleted.content);

        let (list_after, _) = handler
            .execute(
                ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
                    .arguments(json!({ "action": "list" }))
                    .build(),
            )
            .await
            .unwrap()
            .into_parts();
        assert_eq!(list_after.metadata["count"], 0);
    }

    #[tokio::test]
    async fn future_task_tool_rejects_invalid_one_time_schedule_without_crashing() {
        let (_dir, handler) = test_handler();
        let ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .arguments(json!({
                "action": "create",
                "name": "Missing time",
                "prompt": "Ping me",
                "runOnce": true
            }))
            .build();
        let (res, _) = handler.execute(ctx).await.unwrap().into_parts();
        assert!(res.is_error);
        assert!(res.content.contains("runAt"));
    }

    #[tokio::test]
    async fn future_task_tool_rejects_working_dir_outside_session_workspace() {
        let (_dir, handler) = test_handler();
        let workspace = _dir.path().join("project");
        let outside = _dir.path().join("other");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ctx = ToolContextBuilder::new("astrcode-future-tasks", FUTURE_TASK_TOOL_NAME)
            .session(
                "test-session",
                workspace.to_string_lossy().into_owned(),
                None,
            )
            .arguments(json!({
                "action": "create",
                "name": "Escape",
                "prompt": "do work",
                "cronExpression": "0 9 * * *",
                "workingDir": outside.to_string_lossy()
            }))
            .build();
        let (res, _) = handler.execute(ctx).await.unwrap().into_parts();
        assert!(res.is_error);
        assert!(res.content.contains("current session workspace"));
    }
}
