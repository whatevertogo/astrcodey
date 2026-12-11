//! Authoritative SQLite storage for Future Tasks and execution history.

use std::{path::Path, time::Duration};

use jiff::Timestamp;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::schedule::{
    CronSchedule, ScheduleError, format_utc_second, parse_run_at, resolve_timezone,
    truncate_to_second,
};

#[derive(Debug, Clone)]
pub(crate) enum DbError {
    InvalidInput(String),
    NotFound(String),
    Storage(String),
}

impl From<ScheduleError> for DbError {
    fn from(err: ScheduleError) -> Self {
        Self::InvalidInput(err.to_string())
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::NotFound(msg) | Self::Storage(msg) => f.write_str(msg),
        }
    }
}

pub(crate) const RUN_STATUS_RUNNING: &str = "running";
pub(crate) const RUN_STATUS_COMPLETED: &str = "completed";
pub(crate) const RUN_STATUS_FAILED: &str = "failed";
pub(crate) const RUN_STATUS_CANCELLED: &str = "cancelled";

const INTERRUPTED_RUN_ERROR: &str = "interrupted before completion";
const NO_NEXT_FIRE_ERROR: &str = "schedule has no upcoming fire time; task disabled";
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RETAINED_RUNS: usize = 500;
const TASK_SELECT_COLS: &str = "\
    id, name, run_once, cron_expr, run_at, timezone, working_dir, prompt,
    model_preference, enabled, created_at, updated_at, last_run_at,
    last_status, last_error, next_run_at";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FutureTask {
    pub id: String,
    pub name: String,
    pub run_once: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub working_dir: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preference: Option<String>,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FutureTaskRun {
    pub id: String,
    pub task_id: String,
    pub task_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub trigger: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CreateTaskInput {
    pub name: String,
    #[serde(default)]
    pub run_once: bool,
    #[serde(default, alias = "cronExpression")]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub run_at: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    pub working_dir: String,
    #[serde(alias = "note")]
    pub prompt: String,
    #[serde(default)]
    pub model_preference: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpdateTaskInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub run_once: Option<bool>,
    #[serde(
        default,
        alias = "cronExpression",
        deserialize_with = "deserialize_double_option"
    )]
    pub cron_expr: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub run_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub timezone: Option<Option<String>>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default, alias = "note")]
    pub prompt: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub model_preference: Option<Option<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

fn default_enabled() -> bool {
    true
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

pub(crate) struct FutureTaskDb {
    conn: Mutex<Connection>,
}

impl FutureTaskDb {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("create future tasks db directory: {err}"))?;
        }
        let mut conn =
            Connection::open(path).map_err(|err| format!("open future tasks db: {err}"))?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)
            .map_err(|err| format!("set future tasks db busy_timeout: {err}"))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS future_tasks (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 run_once INTEGER NOT NULL DEFAULT 0,
                 cron_expr TEXT,
                 run_at TEXT,
                 timezone TEXT,
                 working_dir TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 model_preference TEXT,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 last_run_at TEXT,
                 last_status TEXT,
                 last_error TEXT,
                 next_run_at TEXT
             );
             CREATE TABLE IF NOT EXISTS future_task_runs (
                 id TEXT PRIMARY KEY,
                 task_id TEXT NOT NULL,
                 task_name TEXT NOT NULL,
                 session_id TEXT,
                 trigger TEXT NOT NULL,
                 status TEXT NOT NULL,
                 error TEXT,
                 started_at TEXT NOT NULL,
                 finished_at TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_future_tasks_next_run
                 ON future_tasks (enabled, next_run_at);
             CREATE INDEX IF NOT EXISTS idx_future_task_runs_started
                 ON future_task_runs (started_at DESC);",
        )
        .map_err(|err| format!("init future tasks schema: {err}"))?;

        // Runs cannot outlive the process that owns them, so anything still marked `running`
        // here was interrupted by a crash or restart and must not stay pending forever.
        let now = format_utc_second(Timestamp::now());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| format!("begin future tasks startup transaction: {err}"))?;
        tx.execute(
            "UPDATE future_task_runs
             SET status = ?1, error = ?2, finished_at = ?3
             WHERE status = ?4",
            params![
                RUN_STATUS_FAILED,
                INTERRUPTED_RUN_ERROR,
                now,
                RUN_STATUS_RUNNING
            ],
        )
        .map_err(|err| format!("reclaim interrupted future task runs: {err}"))?;
        tx.execute(
            "UPDATE future_tasks
             SET last_status = ?1, last_error = ?2
             WHERE last_status = ?3",
            params![RUN_STATUS_FAILED, INTERRUPTED_RUN_ERROR, RUN_STATUS_RUNNING],
        )
        .map_err(|err| format!("reclaim interrupted future task states: {err}"))?;
        prune_old_runs_tx(&tx, MAX_RETAINED_RUNS)
            .map_err(|err| format!("prune old future task runs: {err}"))?;
        tx.commit()
            .map_err(|err| format!("commit future tasks startup transaction: {err}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn list_tasks(&self) -> Result<Vec<FutureTask>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {TASK_SELECT_COLS}
                 FROM future_tasks
                 ORDER BY enabled DESC,
                          CASE WHEN next_run_at IS NULL THEN 1 ELSE 0 END ASC,
                          next_run_at ASC,
                          updated_at DESC"
            ))
            .map_err(storage_err)?;
        stmt.query_map([], row_to_task)
            .map_err(storage_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage_err)
    }

    pub(crate) fn get_task(&self, id: &str) -> Result<Option<FutureTask>, DbError> {
        let conn = self.conn.lock();
        conn.query_row(
            &format!("SELECT {TASK_SELECT_COLS} FROM future_tasks WHERE id = ?1"),
            params![id],
            row_to_task,
        )
        .optional()
        .map_err(storage_err)
    }

    pub(crate) fn create_task(
        &self,
        input: CreateTaskInput,
        now: Timestamp,
    ) -> Result<FutureTask, DbError> {
        let now = truncate_to_second(now);
        let name = require_non_empty(&input.name, "name")?;
        let working_dir = require_non_empty(&input.working_dir, "workingDir")?;
        let prompt = require_non_empty(&input.prompt, "prompt")?;
        let timezone = normalize_optional(input.timezone);
        let model_preference = normalize_optional(input.model_preference);

        let resolved = resolve_schedule(
            input.run_once,
            normalize_optional(input.cron_expr),
            normalize_optional(input.run_at),
            timezone.as_deref(),
            input.enabled,
            input.enabled,
            now,
        )?;

        let now_str = format_utc_second(now);
        let task = FutureTask {
            id: Uuid::new_v4().to_string(),
            name,
            run_once: input.run_once,
            cron_expr: resolved.cron_expr,
            run_at: resolved.run_at,
            timezone,
            working_dir,
            prompt,
            model_preference,
            enabled: input.enabled,
            created_at: now_str.clone(),
            updated_at: now_str,
            last_run_at: None,
            last_status: None,
            last_error: None,
            next_run_at: resolved.next_run_at,
        };

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO future_tasks (
                id, name, run_once, cron_expr, run_at, timezone, working_dir, prompt,
                model_preference, enabled, created_at, updated_at, last_run_at,
                last_status, last_error, next_run_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                task.id,
                task.name,
                i32::from(task.run_once),
                task.cron_expr,
                task.run_at,
                task.timezone,
                task.working_dir,
                task.prompt,
                task.model_preference,
                i32::from(task.enabled),
                task.created_at,
                task.updated_at,
                task.last_run_at,
                task.last_status,
                task.last_error,
                task.next_run_at,
            ],
        )
        .map_err(storage_err)?;
        Ok(task)
    }

    pub(crate) fn update_task(
        &self,
        id: &str,
        patch: UpdateTaskInput,
        now: Timestamp,
    ) -> Result<FutureTask, DbError> {
        let now = truncate_to_second(now);
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;

        let Some(existing) = tx
            .query_row(
                &format!("SELECT {TASK_SELECT_COLS} FROM future_tasks WHERE id = ?1"),
                params![id],
                row_to_task,
            )
            .optional()
            .map_err(storage_err)?
        else {
            return Err(DbError::NotFound(format!("future task `{id}` not found")));
        };

        // Recomputing the schedule from `now` on an edit that does not touch it would move
        // `next_run_at` past a run that is already due, silently dropping that occurrence.
        let schedule_touched = patch.run_once.is_some()
            || patch.cron_expr.is_some()
            || patch.run_at.is_some()
            || patch.timezone.is_some()
            || matches!(patch.enabled, Some(value) if value != existing.enabled);

        let name = patch
            .name
            .map(|value| require_non_empty(&value, "name"))
            .transpose()?
            .unwrap_or(existing.name);
        let working_dir = patch
            .working_dir
            .map(|value| require_non_empty(&value, "workingDir"))
            .transpose()?
            .unwrap_or(existing.working_dir);
        let prompt = patch
            .prompt
            .map(|value| require_non_empty(&value, "prompt"))
            .transpose()?
            .unwrap_or(existing.prompt);
        let run_once = patch.run_once.unwrap_or(existing.run_once);
        let timezone = patch.timezone.map_or(existing.timezone, normalize_optional);
        let model_preference = patch
            .model_preference
            .map_or(existing.model_preference, normalize_optional);
        let enabled = patch.enabled.unwrap_or(existing.enabled);

        let raw_cron = patch
            .cron_expr
            .map_or(existing.cron_expr, normalize_optional);
        let run_at_patched = patch.run_at.is_some();
        let raw_run_at = patch.run_at.map_or(existing.run_at, normalize_optional);

        let resolved = if schedule_touched {
            let require_future_run_at = enabled
                && (run_at_patched
                    || patch.run_once == Some(true)
                    || (patch.enabled == Some(true) && !existing.enabled));
            resolve_schedule(
                run_once,
                raw_cron,
                raw_run_at,
                timezone.as_deref(),
                enabled,
                require_future_run_at,
                now,
            )?
        } else {
            ResolvedSchedule {
                cron_expr: raw_cron,
                run_at: raw_run_at,
                next_run_at: existing.next_run_at,
            }
        };

        let updated = FutureTask {
            id: existing.id,
            name,
            run_once,
            cron_expr: resolved.cron_expr,
            run_at: resolved.run_at,
            timezone,
            working_dir,
            prompt,
            model_preference,
            enabled,
            created_at: existing.created_at,
            updated_at: format_utc_second(now),
            last_run_at: existing.last_run_at,
            last_status: existing.last_status,
            last_error: existing.last_error,
            next_run_at: resolved.next_run_at,
        };

        let affected = tx
            .execute(
                "UPDATE future_tasks
                 SET name = ?2, run_once = ?3, cron_expr = ?4, run_at = ?5, timezone = ?6,
                     working_dir = ?7, prompt = ?8, model_preference = ?9, enabled = ?10,
                     updated_at = ?11, next_run_at = ?12
                 WHERE id = ?1",
                params![
                    updated.id,
                    updated.name,
                    i32::from(updated.run_once),
                    updated.cron_expr,
                    updated.run_at,
                    updated.timezone,
                    updated.working_dir,
                    updated.prompt,
                    updated.model_preference,
                    i32::from(updated.enabled),
                    updated.updated_at,
                    updated.next_run_at,
                ],
            )
            .map_err(storage_err)?;
        if affected == 0 {
            return Err(DbError::NotFound(format!("future task `{id}` not found")));
        }
        tx.commit().map_err(storage_err)?;
        Ok(updated)
    }

    pub(crate) fn delete_task(&self, id: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock();
        let affected = conn
            .execute("DELETE FROM future_tasks WHERE id = ?1", params![id])
            .map_err(storage_err)?;
        Ok(affected > 0)
    }

    /// Atomically claim due tasks (`next_run_at <= now`) in one transaction, advancing recurring
    /// schedules and disabling one-time tasks so no task fires twice.
    pub(crate) fn claim_due_tasks(&self, now: Timestamp) -> Result<Vec<FutureTask>, DbError> {
        let now = truncate_to_second(now);
        let now_str = format_utc_second(now);
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;

        let due = {
            let mut stmt = tx
                .prepare(&format!(
                    "SELECT {TASK_SELECT_COLS}
                     FROM future_tasks
                     WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1"
                ))
                .map_err(storage_err)?;
            stmt.query_map(params![now_str], row_to_task)
                .map_err(storage_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(storage_err)?
        };

        let mut claimed = Vec::with_capacity(due.len());
        for mut task in due {
            if task.run_once {
                tx.execute(
                    "UPDATE future_tasks
                     SET enabled = 0, last_run_at = ?2, next_run_at = NULL, updated_at = ?2
                     WHERE id = ?1",
                    params![task.id, now_str],
                )
                .map_err(storage_err)?;
                task.enabled = false;
                task.last_run_at = Some(now_str.clone());
                task.next_run_at = None;
                task.updated_at = now_str.clone();
                claimed.push(task);
                continue;
            }

            match next_recurring_fire(&task, now) {
                Some(next) => {
                    tx.execute(
                        "UPDATE future_tasks
                         SET last_run_at = ?2, next_run_at = ?3
                         WHERE id = ?1",
                        params![task.id, now_str, next],
                    )
                    .map_err(storage_err)?;
                    task.last_run_at = Some(now_str.clone());
                    task.next_run_at = Some(next);
                    claimed.push(task);
                },
                None => {
                    // Leaving the task enabled with `next_run_at = NULL` would make it an
                    // unreachable zombie: never due, never reported. Disable it with the
                    // reason instead of surfacing it as a run that always "succeeds".
                    tx.execute(
                        "UPDATE future_tasks
                         SET enabled = 0, next_run_at = NULL, last_status = ?2, last_error = ?3,
                             updated_at = ?4
                         WHERE id = ?1",
                        params![task.id, RUN_STATUS_FAILED, NO_NEXT_FIRE_ERROR, now_str],
                    )
                    .map_err(storage_err)?;
                },
            }
        }

        tx.commit().map_err(storage_err)?;
        Ok(claimed)
    }

    pub(crate) fn record_run_started(
        &self,
        task: &FutureTask,
        trigger: &str,
    ) -> Result<FutureTaskRun, DbError> {
        let now = format_utc_second(Timestamp::now());
        let run = FutureTaskRun {
            id: Uuid::new_v4().to_string(),
            task_id: task.id.clone(),
            task_name: task.name.clone(),
            session_id: None,
            trigger: trigger.to_owned(),
            status: RUN_STATUS_RUNNING.to_owned(),
            error: None,
            started_at: now.clone(),
            finished_at: None,
        };
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        tx.execute(
            "INSERT INTO future_task_runs (
                id, task_id, task_name, session_id, trigger, status, error, started_at, finished_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                run.id,
                run.task_id,
                run.task_name,
                run.session_id,
                run.trigger,
                run.status,
                run.error,
                run.started_at,
                run.finished_at,
            ],
        )
        .map_err(storage_err)?;
        tx.execute(
            "UPDATE future_tasks SET last_run_at = ?2, last_status = ?3 WHERE id = ?1",
            params![task.id, now, RUN_STATUS_RUNNING],
        )
        .map_err(storage_err)?;
        tx.commit().map_err(storage_err)?;
        Ok(run)
    }

    pub(crate) fn attach_run_session(&self, run_id: &str, session_id: &str) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE future_task_runs SET session_id = ?2 WHERE id = ?1",
            params![run_id, session_id],
        )
        .map_err(storage_err)?;
        Ok(())
    }

    pub(crate) fn finish_run(
        &self,
        run_id: &str,
        task_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), DbError> {
        let now = format_utc_second(Timestamp::now());
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        // A run reclaimed at startup (see `open`) is already terminal; a late finisher must not
        // resurrect it as `completed`.
        let updated = tx
            .execute(
                "UPDATE future_task_runs SET status = ?2, error = ?3, finished_at = ?4
                 WHERE id = ?1 AND status = ?5",
                params![run_id, status, error, now, RUN_STATUS_RUNNING],
            )
            .map_err(storage_err)?;
        if updated == 0 {
            return Ok(());
        }
        tx.execute(
            "UPDATE future_tasks SET last_status = ?2, last_error = ?3 WHERE id = ?1",
            params![task_id, status, error],
        )
        .map_err(storage_err)?;
        prune_old_runs_tx(&tx, MAX_RETAINED_RUNS)?;
        tx.commit().map_err(storage_err)?;
        Ok(())
    }

    pub(crate) fn list_runs(&self, limit: usize) -> Result<Vec<FutureTaskRun>, DbError> {
        let limit = limit.clamp(1, 200) as i64;
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, task_id, task_name, session_id, trigger, status, error,
                        started_at, finished_at
                 FROM future_task_runs
                 ORDER BY started_at DESC
                 LIMIT ?1",
            )
            .map_err(storage_err)?;
        stmt.query_map(params![limit], |row| {
            Ok(FutureTaskRun {
                id: row.get(0)?,
                task_id: row.get(1)?,
                task_name: row.get(2)?,
                session_id: row.get(3)?,
                trigger: row.get(4)?,
                status: row.get(5)?,
                error: row.get(6)?,
                started_at: row.get(7)?,
                finished_at: row.get(8)?,
            })
        })
        .map_err(storage_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage_err)
    }
}

struct ResolvedSchedule {
    cron_expr: Option<String>,
    run_at: Option<String>,
    next_run_at: Option<String>,
}

fn resolve_schedule(
    run_once: bool,
    cron_expr: Option<String>,
    run_at: Option<String>,
    timezone: Option<&str>,
    enabled: bool,
    require_future_run_at: bool,
    now: Timestamp,
) -> Result<ResolvedSchedule, DbError> {
    let tz = resolve_timezone(timezone)?;

    if run_once {
        let raw_run_at = run_at.ok_or_else(|| {
            DbError::InvalidInput("runAt is required when runOnce is true".into())
        })?;
        let ts = parse_run_at(&raw_run_at, timezone)?;
        if require_future_run_at && ts <= now {
            return Err(DbError::InvalidInput(
                "runAt must be in the future for an enabled one-time task".into(),
            ));
        }
        let normalized = format_utc_second(ts);
        let next_run_at = enabled.then(|| normalized.clone());
        Ok(ResolvedSchedule {
            cron_expr: None,
            run_at: Some(normalized),
            next_run_at,
        })
    } else {
        let expr = cron_expr.ok_or_else(|| {
            DbError::InvalidInput("cronExpr is required when runOnce is false".into())
        })?;
        let schedule = CronSchedule::parse(&expr)?;
        let next_run_at = if enabled {
            Some(
                schedule
                    .next_fire_after(now, &tz)
                    .map(format_utc_second)
                    .ok_or_else(|| {
                        DbError::InvalidInput(format!(
                            "cron expression `{expr}` has no upcoming fire time within 4 years"
                        ))
                    })?,
            )
        } else {
            None
        };
        Ok(ResolvedSchedule {
            cron_expr: Some(expr),
            run_at: None,
            next_run_at,
        })
    }
}

/// Returns the next fire time after `now` for a claimed recurring task, or `None` when the
/// stored schedule can no longer produce one.
fn next_recurring_fire(task: &FutureTask, now: Timestamp) -> Option<String> {
    let tz = match resolve_timezone(task.timezone.as_deref()) {
        Ok(tz) => tz,
        Err(error) => {
            tracing::warn!(task_id = %task.id, %error, "future task timezone is invalid");
            return None;
        },
    };
    let Some(expr) = task.cron_expr.as_deref() else {
        tracing::warn!(task_id = %task.id, "recurring future task has no cron expression");
        return None;
    };
    let schedule = match CronSchedule::parse(expr) {
        Ok(schedule) => schedule,
        Err(error) => {
            tracing::warn!(task_id = %task.id, %error, "future task cron expression is invalid");
            return None;
        },
    };
    let next = schedule.next_fire_after(now, &tz).map(format_utc_second);
    if next.is_none() {
        tracing::warn!(
            task_id = %task.id,
            cron = %expr,
            "future task cron has no upcoming fire time"
        );
    }
    next
}

fn prune_old_runs_tx(
    tx: &rusqlite::Transaction<'_>,
    max_retained: usize,
) -> Result<usize, DbError> {
    // Keep the newest `max_retained` runs and never prune rows that are still `running`.
    let deleted = tx
        .execute(
            "DELETE FROM future_task_runs
             WHERE status != ?1
               AND id NOT IN (
                   SELECT id FROM future_task_runs
                   ORDER BY started_at DESC, rowid DESC
                   LIMIT ?2
               )",
            params![RUN_STATUS_RUNNING, max_retained as i64],
        )
        .map_err(storage_err)?;
    Ok(deleted)
}

fn require_non_empty(raw: &str, field: &str) -> Result<String, DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(format!("{field} cannot be empty")));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn normalize_optional(value: Option<String>) -> Option<String> {
    astrcode_extension_sdk::config::non_empty_trimmed(value.as_deref())
}

fn storage_err(err: impl std::fmt::Display) -> DbError {
    DbError::Storage(err.to_string())
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<FutureTask> {
    Ok(FutureTask {
        id: row.get(0)?,
        name: row.get(1)?,
        run_once: row.get::<_, i32>(2)? != 0,
        cron_expr: row.get(3)?,
        run_at: row.get(4)?,
        timezone: row.get(5)?,
        working_dir: row.get(6)?,
        prompt: row.get(7)?,
        model_preference: row.get(8)?,
        enabled: row.get::<_, i32>(9)? != 0,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        last_run_at: row.get(12)?,
        last_status: row.get(13)?,
        last_error: row.get(14)?,
        next_run_at: row.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recurring_and_one_time_tasks_round_trip_and_claim_due() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let t0: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let recurring = db
            .create_task(
                CreateTaskInput {
                    name: "Weekday CI check".into(),
                    run_once: false,
                    cron_expr: Some("0 9 * * mon-fri".into()),
                    run_at: None,
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Inspect CI health".into(),
                    model_preference: None,
                    enabled: true,
                },
                t0,
            )
            .unwrap();
        assert_eq!(
            recurring.next_run_at.as_deref(),
            Some("2026-12-10T09:00:00Z")
        );

        let one_time = db
            .create_task(
                CreateTaskInput {
                    name: "Release reminder".into(),
                    run_once: true,
                    cron_expr: None,
                    run_at: Some("2026-12-10T08:30:00Z".into()),
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Cut release notes".into(),
                    model_preference: None,
                    enabled: true,
                },
                t0,
            )
            .unwrap();
        assert!(one_time.run_once);
        assert_eq!(
            one_time.next_run_at.as_deref(),
            Some("2026-12-10T08:30:00Z")
        );

        // Validation-before-mutation: invalid edit preserves existing task untouched.
        let invalid_edit = db.update_task(
            &recurring.id,
            UpdateTaskInput {
                cron_expr: Some(Some("bad cron".into())),
                ..Default::default()
            },
            t0,
        );
        assert!(matches!(invalid_edit, Err(DbError::InvalidInput(_))));
        assert_eq!(
            db.get_task(&recurring.id)
                .unwrap()
                .unwrap()
                .cron_expr
                .as_deref(),
            Some("0 9 * * mon-fri")
        );

        // At 08:30 only the one-time task is due and auto-disables itself.
        let t_due: Timestamp = "2026-12-10T08:30:00Z".parse().unwrap();
        let claimed = db.claim_due_tasks(t_due).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, one_time.id);
        let refreshed_one_time = db.get_task(&one_time.id).unwrap().unwrap();
        assert!(!refreshed_one_time.enabled);
        assert!(refreshed_one_time.next_run_at.is_none());

        // Second claim at the same timestamp must not re-fire the one-time task.
        assert!(db.claim_due_tasks(t_due).unwrap().is_empty());

        // Run lifecycle updates both run history and task last_status / last_error.
        let run = db
            .record_run_started(&refreshed_one_time, "schedule")
            .unwrap();
        db.attach_run_session(&run.id, "sess-42").unwrap();
        db.finish_run(&run.id, &one_time.id, "failed", Some("model timeout"))
            .unwrap();
        let after_run = db.get_task(&one_time.id).unwrap().unwrap();
        assert_eq!(after_run.last_status.as_deref(), Some("failed"));
        assert_eq!(after_run.last_error.as_deref(), Some("model timeout"));
        let runs = db.list_runs(10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].session_id.as_deref(), Some("sess-42"));

        assert!(db.delete_task(&recurring.id).unwrap());
    }

    #[test]
    fn rejects_past_run_at_for_enabled_one_time_task() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let now: Timestamp = "2026-12-10T10:00:00Z".parse().unwrap();

        let err = db.create_task(
            CreateTaskInput {
                name: "Stale reminder".into(),
                run_once: true,
                cron_expr: None,
                run_at: Some("2026-12-10T09:59:00Z".into()),
                timezone: Some("UTC".into()),
                working_dir: "/repo".into(),
                prompt: "Too late".into(),
                model_preference: None,
                enabled: true,
            },
            now,
        );
        assert!(matches!(err, Err(DbError::InvalidInput(_))));
    }

    #[test]
    fn exhausted_recurring_schedule_is_disabled_instead_of_left_pending() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let t0: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let task = db
            .create_task(
                CreateTaskInput {
                    name: "Impossible schedule".into(),
                    run_once: false,
                    cron_expr: Some("0 9 * * mon-fri".into()),
                    run_at: None,
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Never fires".into(),
                    model_preference: None,
                    enabled: true,
                },
                t0,
            )
            .unwrap();
        assert_eq!(task.next_run_at.as_deref(), Some("2026-12-10T09:00:00Z"));

        // `create_task` rejects a schedule with no upcoming fire time, so inject the row shape
        // that a cron value written by an older build (or a corrupt row) can still produce.
        db.conn
            .lock()
            .execute(
                "UPDATE future_tasks SET cron_expr = ?2 WHERE id = ?1",
                params![task.id, "0 0 31 2 *"],
            )
            .unwrap();

        let t_due: Timestamp = "2026-12-10T09:00:00Z".parse().unwrap();
        assert!(db.claim_due_tasks(t_due).unwrap().is_empty());

        let stored = db.get_task(&task.id).unwrap().unwrap();
        assert!(!stored.enabled);
        assert!(stored.next_run_at.is_none());
        assert_eq!(stored.last_status.as_deref(), Some(RUN_STATUS_FAILED));
        assert_eq!(stored.last_error.as_deref(), Some(NO_NEXT_FIRE_ERROR));
    }

    #[test]
    fn name_only_update_preserves_an_already_due_next_run_at() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let t0: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let task = db
            .create_task(
                CreateTaskInput {
                    name: "Weekday CI check".into(),
                    run_once: false,
                    cron_expr: Some("0 9 * * mon-fri".into()),
                    run_at: None,
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Inspect CI health".into(),
                    model_preference: None,
                    enabled: true,
                },
                t0,
            )
            .unwrap();
        assert_eq!(task.next_run_at.as_deref(), Some("2026-12-10T09:00:00Z"));

        // Editing the task after its fire time must not push `next_run_at` to the next
        // occurrence: that would drop the occurrence that is already due.
        let t_after_due: Timestamp = "2026-12-10T09:30:00Z".parse().unwrap();
        let renamed = db
            .update_task(
                &task.id,
                UpdateTaskInput {
                    name: Some("Renamed CI check".into()),
                    ..Default::default()
                },
                t_after_due,
            )
            .unwrap();
        assert_eq!(renamed.next_run_at.as_deref(), Some("2026-12-10T09:00:00Z"));

        let claimed = db.claim_due_tasks(t_after_due).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, task.id);
    }

    #[test]
    fn open_reclaims_runs_interrupted_by_a_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("future_tasks.db");
        let now: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let (task_id, run_id) = {
            let db = FutureTaskDb::open(&path).unwrap();
            let task = db
                .create_task(
                    CreateTaskInput {
                        name: "Interrupted run".into(),
                        run_once: true,
                        cron_expr: None,
                        run_at: Some("2026-12-10T09:00:00Z".into()),
                        timezone: Some("UTC".into()),
                        working_dir: "/repo".into(),
                        prompt: "Long turn".into(),
                        model_preference: None,
                        enabled: true,
                    },
                    now,
                )
                .unwrap();
            let run = db.record_run_started(&task, "schedule").unwrap();
            assert_eq!(run.status, RUN_STATUS_RUNNING);
            (task.id, run.id)
        };

        let db = FutureTaskDb::open(&path).unwrap();
        let runs = db.list_runs(10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run_id);
        assert_eq!(runs[0].status, RUN_STATUS_FAILED);
        assert_eq!(runs[0].error.as_deref(), Some(INTERRUPTED_RUN_ERROR));
        assert!(runs[0].finished_at.is_some());

        let task = db.get_task(&task_id).unwrap().unwrap();
        assert_eq!(task.last_status.as_deref(), Some(RUN_STATUS_FAILED));
        assert_eq!(task.last_error.as_deref(), Some(INTERRUPTED_RUN_ERROR));

        // A finisher from the process that crashed must not resurrect a reclaimed run.
        db.finish_run(&run_id, &task_id, RUN_STATUS_COMPLETED, None)
            .unwrap();
        let runs = db.list_runs(10).unwrap();
        assert_eq!(runs[0].status, RUN_STATUS_FAILED);
    }

    #[test]
    fn update_task_is_atomic_and_returns_not_found_for_missing_or_deleted_task() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let now: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let err = db
            .update_task(
                "missing-task-id",
                UpdateTaskInput {
                    name: Some("New Name".into()),
                    ..Default::default()
                },
                now,
            )
            .unwrap_err();
        assert!(matches!(err, DbError::NotFound(_)));

        let task = db
            .create_task(
                CreateTaskInput {
                    name: "One-time task".into(),
                    run_once: true,
                    cron_expr: None,
                    run_at: Some("2026-12-10T08:30:00Z".into()),
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Run once".into(),
                    model_preference: None,
                    enabled: true,
                },
                now,
            )
            .unwrap();

        // After claiming a one-time task, a metadata-only update must keep it disabled.
        let due: Timestamp = "2026-12-10T08:30:00Z".parse().unwrap();
        assert_eq!(db.claim_due_tasks(due).unwrap().len(), 1);
        let renamed = db
            .update_task(
                &task.id,
                UpdateTaskInput {
                    name: Some("Renamed after fire".into()),
                    ..Default::default()
                },
                due,
            )
            .unwrap();
        assert!(!renamed.enabled);
        assert!(renamed.next_run_at.is_none());

        assert!(db.delete_task(&task.id).unwrap());
        let after_del = db
            .update_task(
                &task.id,
                UpdateTaskInput {
                    name: Some("Ghost update".into()),
                    ..Default::default()
                },
                due,
            )
            .unwrap_err();
        assert!(matches!(after_del, DbError::NotFound(_)));
    }

    #[test]
    fn future_task_runs_prunes_oldest_terminal_runs_while_keeping_running_rows() {
        let temp = tempfile::tempdir().unwrap();
        let db = FutureTaskDb::open(&temp.path().join("future_tasks.db")).unwrap();
        let now: Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();

        let task = db
            .create_task(
                CreateTaskInput {
                    name: "Retention task".into(),
                    run_once: false,
                    cron_expr: Some("0 * * * *".into()),
                    run_at: None,
                    timezone: Some("UTC".into()),
                    working_dir: "/repo".into(),
                    prompt: "Check".into(),
                    model_preference: None,
                    enabled: true,
                },
                now,
            )
            .unwrap();

        // Start one active running row that must never be pruned.
        let running = db.record_run_started(&task, "manual").unwrap();

        // Insert 5 terminal runs with explicit ordered timestamps, then prune with cap = 3.
        for idx in 0..5 {
            let run = db.record_run_started(&task, "schedule").unwrap();
            db.finish_run(&run.id, &task.id, RUN_STATUS_COMPLETED, None)
                .unwrap();
            db.conn
                .lock()
                .execute(
                    "UPDATE future_task_runs SET started_at = ?2 WHERE id = ?1",
                    params![run.id, format!("2026-12-10T08:00:0{idx}Z")],
                )
                .unwrap();
        }
        // Make the active running row appear oldest so we verify status != 'running' protection.
        db.conn
            .lock()
            .execute(
                "UPDATE future_task_runs SET started_at = '2026-12-09T00:00:00Z' WHERE id = ?1",
                params![running.id],
            )
            .unwrap();

        let deleted = {
            let mut conn = db.conn.lock();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let deleted = prune_old_runs_tx(&tx, 3).unwrap();
            tx.commit().unwrap();
            deleted
        };
        assert_eq!(deleted, 2);

        let remaining = db.list_runs(20).unwrap();
        // 3 newest terminal runs + 1 preserved running row = 4.
        assert_eq!(remaining.len(), 4);
        assert!(
            remaining.iter().any(|r| r.id == running.id),
            "active running row must never be pruned"
        );
        assert!(
            remaining
                .iter()
                .all(|r| r.started_at != "2026-12-10T08:00:00Z"
                    && r.started_at != "2026-12-10T08:00:01Z"),
            "oldest terminal runs should have been pruned"
        );
    }
}
