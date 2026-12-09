//! Authoritative SQLite storage for Future Tasks and execution history.

use std::path::Path;

use jiff::Timestamp;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::schedule::{
    CronSchedule, format_utc_second, parse_run_at, resolve_timezone, truncate_to_second,
};

#[derive(Debug, Clone)]
pub(crate) enum DbError {
    InvalidInput(String),
    NotFound(String),
    Storage(String),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::NotFound(msg) | Self::Storage(msg) => f.write_str(msg),
        }
    }
}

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

#[derive(Debug, Clone)]
pub(crate) struct CreateTaskInput {
    pub name: String,
    pub run_once: bool,
    pub cron_expr: Option<String>,
    pub run_at: Option<String>,
    pub timezone: Option<String>,
    pub working_dir: String,
    pub prompt: String,
    pub model_preference: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UpdateTaskInput {
    pub name: Option<String>,
    pub run_once: Option<bool>,
    pub cron_expr: Option<Option<String>>,
    pub run_at: Option<Option<String>>,
    pub timezone: Option<Option<String>>,
    pub working_dir: Option<String>,
    pub prompt: Option<String>,
    pub model_preference: Option<Option<String>>,
    pub enabled: Option<bool>,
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
        let conn = Connection::open(path).map_err(|err| format!("open future tasks db: {err}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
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
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn list_tasks(&self) -> Result<Vec<FutureTask>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, run_once, cron_expr, run_at, timezone, working_dir, prompt,
                        model_preference, enabled, created_at, updated_at, last_run_at,
                        last_status, last_error, next_run_at
                 FROM future_tasks
                 ORDER BY enabled DESC,
                          CASE WHEN next_run_at IS NULL THEN 1 ELSE 0 END ASC,
                          next_run_at ASC,
                          updated_at DESC",
            )
            .map_err(storage_err)?;
        let rows = stmt.query_map([], row_to_task).map_err(storage_err)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row.map_err(storage_err)?);
        }
        Ok(tasks)
    }

    pub(crate) fn get_task(&self, id: &str) -> Result<Option<FutureTask>, DbError> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT id, name, run_once, cron_expr, run_at, timezone, working_dir, prompt,
                    model_preference, enabled, created_at, updated_at, last_run_at,
                    last_status, last_error, next_run_at
             FROM future_tasks WHERE id = ?1",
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
        let Some(existing) = self.get_task(id)? else {
            return Err(DbError::NotFound(format!("future task `{id}` not found")));
        };

        let name = match patch.name {
            Some(value) => require_non_empty(&value, "name")?,
            None => existing.name.clone(),
        };
        let working_dir = match patch.working_dir {
            Some(value) => require_non_empty(&value, "workingDir")?,
            None => existing.working_dir.clone(),
        };
        let prompt = match patch.prompt {
            Some(value) => require_non_empty(&value, "prompt")?,
            None => existing.prompt.clone(),
        };
        let run_once = patch.run_once.unwrap_or(existing.run_once);
        let timezone = match patch.timezone {
            Some(value) => normalize_optional(value),
            None => existing.timezone.clone(),
        };
        let model_preference = match patch.model_preference {
            Some(value) => normalize_optional(value),
            None => existing.model_preference.clone(),
        };
        let enabled = patch.enabled.unwrap_or(existing.enabled);

        let raw_cron = match patch.cron_expr {
            Some(value) => normalize_optional(value),
            None => existing.cron_expr.clone(),
        };
        let run_at_patched = patch.run_at.is_some();
        let raw_run_at = match patch.run_at {
            Some(value) => normalize_optional(value),
            None => existing.run_at.clone(),
        };

        let require_future_run_at = enabled
            && (run_at_patched
                || patch.run_once == Some(true)
                || (patch.enabled == Some(true) && !existing.enabled));

        let resolved = resolve_schedule(
            run_once,
            raw_cron,
            raw_run_at,
            timezone.as_deref(),
            enabled,
            require_future_run_at,
            now,
        )?;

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

        let conn = self.conn.lock();
        conn.execute(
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
        let tx = conn.transaction().map_err(storage_err)?;

        let mut due = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, name, run_once, cron_expr, run_at, timezone, working_dir, prompt,
                            model_preference, enabled, created_at, updated_at, last_run_at,
                            last_status, last_error, next_run_at
                     FROM future_tasks
                     WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1",
                )
                .map_err(storage_err)?;
            let rows = stmt
                .query_map(params![now_str], row_to_task)
                .map_err(storage_err)?;
            for row in rows {
                due.push(row.map_err(storage_err)?);
            }
        }

        for task in &mut due {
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
            } else {
                let tz = resolve_timezone(task.timezone.as_deref())
                    .unwrap_or_else(|_| jiff::tz::TimeZone::system());
                let next = task
                    .cron_expr
                    .as_deref()
                    .and_then(|expr| CronSchedule::parse(expr).ok())
                    .and_then(|schedule| schedule.next_fire_after(now, &tz))
                    .map(format_utc_second);
                tx.execute(
                    "UPDATE future_tasks
                     SET last_run_at = ?2, next_run_at = ?3
                     WHERE id = ?1",
                    params![task.id, now_str, next],
                )
                .map_err(storage_err)?;
                task.last_run_at = Some(now_str.clone());
                task.next_run_at = next;
            }
        }

        tx.commit().map_err(storage_err)?;
        Ok(due)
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
            status: "running".to_owned(),
            error: None,
            started_at: now.clone(),
            finished_at: None,
        };
        let conn = self.conn.lock();
        conn.execute(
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
        conn.execute(
            "UPDATE future_tasks SET last_run_at = ?2, last_status = 'running' WHERE id = ?1",
            params![task.id, now],
        )
        .map_err(storage_err)?;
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
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE future_task_runs SET status = ?2, error = ?3, finished_at = ?4 WHERE id = ?1",
            params![run_id, status, error, now],
        )
        .map_err(storage_err)?;
        conn.execute(
            "UPDATE future_tasks SET last_status = ?2, last_error = ?3 WHERE id = ?1",
            params![task_id, status, error],
        )
        .map_err(storage_err)?;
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
        let rows = stmt
            .query_map(params![limit], |row| {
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
            .map_err(storage_err)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row.map_err(storage_err)?);
        }
        Ok(runs)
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
    let tz = resolve_timezone(timezone).map_err(DbError::InvalidInput)?;

    if run_once {
        let raw_run_at = run_at.ok_or_else(|| {
            DbError::InvalidInput("runAt is required when runOnce is true".into())
        })?;
        let ts = parse_run_at(&raw_run_at, timezone).map_err(DbError::InvalidInput)?;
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
        let schedule = CronSchedule::parse(&expr).map_err(DbError::InvalidInput)?;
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

fn require_non_empty(raw: &str, field: &str) -> Result<String, DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(format!("{field} cannot be empty")));
    }
    Ok(trimmed.to_owned())
}

fn normalize_optional(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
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
}
