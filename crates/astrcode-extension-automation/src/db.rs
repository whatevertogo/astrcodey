//! Authoritative SQLite storage for automation rules and execution history.

use std::path::Path;

use jiff::Timestamp;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cron::CronSchedule;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutomationRule {
    pub id: String,
    pub name: String,
    pub cron_expr: String,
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
    pub next_run_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutomationRun {
    pub id: String,
    pub rule_id: String,
    pub rule_name: String,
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
pub(crate) struct CreateRuleInput {
    pub name: String,
    pub cron_expr: String,
    pub working_dir: String,
    pub prompt: String,
    pub model_preference: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UpdateRuleInput {
    pub name: Option<String>,
    pub cron_expr: Option<String>,
    pub working_dir: Option<String>,
    pub prompt: Option<String>,
    pub model_preference: Option<Option<String>>,
    pub enabled: Option<bool>,
}

pub(crate) struct AutomationDb {
    conn: Mutex<Connection>,
}

impl AutomationDb {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("create automation db directory: {err}"))?;
        }
        let conn = Connection::open(path).map_err(|err| format!("open automation db: {err}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS automation_rules (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 cron_expr TEXT NOT NULL,
                 working_dir TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 model_preference TEXT,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 last_run_at TEXT,
                 next_run_at TEXT
             );
             CREATE TABLE IF NOT EXISTS automation_runs (
                 id TEXT PRIMARY KEY,
                 rule_id TEXT NOT NULL,
                 rule_name TEXT NOT NULL,
                 session_id TEXT,
                 trigger TEXT NOT NULL,
                 status TEXT NOT NULL,
                 error TEXT,
                 started_at TEXT NOT NULL,
                 finished_at TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_automation_runs_started
                 ON automation_runs (started_at DESC);",
        )
        .map_err(|err| format!("init automation schema: {err}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn list_rules(&self) -> Result<Vec<AutomationRule>, String> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, cron_expr, working_dir, prompt, model_preference,
                        enabled, created_at, updated_at, last_run_at, next_run_at
                 FROM automation_rules
                 ORDER BY updated_at DESC",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], row_to_rule)
            .map_err(|err| err.to_string())?;
        let mut rules = Vec::new();
        for row in rows {
            rules.push(row.map_err(|err| err.to_string())?);
        }
        Ok(rules)
    }

    pub(crate) fn get_rule(&self, id: &str) -> Result<Option<AutomationRule>, String> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT id, name, cron_expr, working_dir, prompt, model_preference,
                    enabled, created_at, updated_at, last_run_at, next_run_at
             FROM automation_rules WHERE id = ?1",
            params![id],
            row_to_rule,
        )
        .optional()
        .map_err(|err| err.to_string())
    }

    pub(crate) fn create_rule(&self, input: CreateRuleInput) -> Result<AutomationRule, String> {
        let schedule = CronSchedule::parse(&input.cron_expr)?;
        let now = Timestamp::now();
        let now_str = now.to_string();
        let next_run_at = if input.enabled {
            schedule.next_fire_after(now).map(|ts| ts.to_string())
        } else {
            None
        };
        let rule = AutomationRule {
            id: Uuid::new_v4().to_string(),
            name: input.name,
            cron_expr: input.cron_expr,
            working_dir: input.working_dir,
            prompt: input.prompt,
            model_preference: input.model_preference,
            enabled: input.enabled,
            created_at: now_str.clone(),
            updated_at: now_str,
            last_run_at: None,
            next_run_at,
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO automation_rules (
                id, name, cron_expr, working_dir, prompt, model_preference,
                enabled, created_at, updated_at, last_run_at, next_run_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                rule.id,
                rule.name,
                rule.cron_expr,
                rule.working_dir,
                rule.prompt,
                rule.model_preference,
                i32::from(rule.enabled),
                rule.created_at,
                rule.updated_at,
                rule.last_run_at,
                rule.next_run_at,
            ],
        )
        .map_err(|err| err.to_string())?;
        Ok(rule)
    }

    pub(crate) fn update_rule(
        &self,
        id: &str,
        patch: UpdateRuleInput,
    ) -> Result<Option<AutomationRule>, String> {
        let Some(mut rule) = self.get_rule(id)? else {
            return Ok(None);
        };
        if let Some(name) = patch.name {
            rule.name = name;
        }
        if let Some(cron_expr) = patch.cron_expr {
            CronSchedule::parse(&cron_expr)?;
            rule.cron_expr = cron_expr;
        }
        if let Some(working_dir) = patch.working_dir {
            rule.working_dir = working_dir;
        }
        if let Some(prompt) = patch.prompt {
            rule.prompt = prompt;
        }
        if let Some(model_preference) = patch.model_preference {
            rule.model_preference = model_preference;
        }
        if let Some(enabled) = patch.enabled {
            rule.enabled = enabled;
        }
        let now = Timestamp::now();
        rule.updated_at = now.to_string();
        let schedule = CronSchedule::parse(&rule.cron_expr)?;
        rule.next_run_at = if rule.enabled {
            schedule.next_fire_after(now).map(|ts| ts.to_string())
        } else {
            None
        };

        let conn = self.conn.lock();
        conn.execute(
            "UPDATE automation_rules
             SET name = ?2, cron_expr = ?3, working_dir = ?4, prompt = ?5,
                 model_preference = ?6, enabled = ?7, updated_at = ?8, next_run_at = ?9
             WHERE id = ?1",
            params![
                rule.id,
                rule.name,
                rule.cron_expr,
                rule.working_dir,
                rule.prompt,
                rule.model_preference,
                i32::from(rule.enabled),
                rule.updated_at,
                rule.next_run_at,
            ],
        )
        .map_err(|err| err.to_string())?;
        Ok(Some(rule))
    }

    pub(crate) fn delete_rule(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.lock();
        let affected = conn
            .execute("DELETE FROM automation_rules WHERE id = ?1", params![id])
            .map_err(|err| err.to_string())?;
        Ok(affected > 0)
    }

    /// Atomically claim due rules whose `next_run_at <= now` and advance their `next_run_at`.
    pub(crate) fn claim_due_rules(&self, now: Timestamp) -> Result<Vec<AutomationRule>, String> {
        let now_str = now.to_string();
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, cron_expr, working_dir, prompt, model_preference,
                        enabled, created_at, updated_at, last_run_at, next_run_at
                 FROM automation_rules
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![now_str], row_to_rule)
            .map_err(|err| err.to_string())?;
        let mut due = Vec::new();
        for row in rows {
            due.push(row.map_err(|err| err.to_string())?);
        }
        drop(stmt);

        for rule in &mut due {
            let next = CronSchedule::parse(&rule.cron_expr)
                .ok()
                .and_then(|s| s.next_fire_after(now))
                .map(|ts| ts.to_string());
            conn.execute(
                "UPDATE automation_rules SET last_run_at = ?2, next_run_at = ?3 WHERE id = ?1",
                params![rule.id, now_str, next],
            )
            .map_err(|err| err.to_string())?;
            rule.last_run_at = Some(now_str.clone());
            rule.next_run_at = next;
        }
        Ok(due)
    }

    pub(crate) fn record_run_started(
        &self,
        rule: &AutomationRule,
        trigger: &str,
    ) -> Result<AutomationRun, String> {
        let now = Timestamp::now().to_string();
        let run = AutomationRun {
            id: Uuid::new_v4().to_string(),
            rule_id: rule.id.clone(),
            rule_name: rule.name.clone(),
            session_id: None,
            trigger: trigger.to_owned(),
            status: "running".to_owned(),
            error: None,
            started_at: now.clone(),
            finished_at: None,
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO automation_runs (
                id, rule_id, rule_name, session_id, trigger, status, error, started_at, finished_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                run.id,
                run.rule_id,
                run.rule_name,
                run.session_id,
                run.trigger,
                run.status,
                run.error,
                run.started_at,
                run.finished_at,
            ],
        )
        .map_err(|err| err.to_string())?;
        conn.execute(
            "UPDATE automation_rules SET last_run_at = ?2 WHERE id = ?1",
            params![rule.id, now],
        )
        .map_err(|err| err.to_string())?;
        Ok(run)
    }

    pub(crate) fn attach_run_session(&self, run_id: &str, session_id: &str) -> Result<(), String> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE automation_runs SET session_id = ?2 WHERE id = ?1",
            params![run_id, session_id],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub(crate) fn finish_run(
        &self,
        run_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), String> {
        let now = Timestamp::now().to_string();
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE automation_runs SET status = ?2, error = ?3, finished_at = ?4 WHERE id = ?1",
            params![run_id, status, error, now],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    pub(crate) fn list_runs(&self, limit: usize) -> Result<Vec<AutomationRun>, String> {
        let limit = limit.clamp(1, 200) as i64;
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, rule_id, rule_name, session_id, trigger, status, error,
                        started_at, finished_at
                 FROM automation_runs
                 ORDER BY started_at DESC
                 LIMIT ?1",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map(params![limit], |row| {
                Ok(AutomationRun {
                    id: row.get(0)?,
                    rule_id: row.get(1)?,
                    rule_name: row.get(2)?,
                    session_id: row.get(3)?,
                    trigger: row.get(4)?,
                    status: row.get(5)?,
                    error: row.get(6)?,
                    started_at: row.get(7)?,
                    finished_at: row.get(8)?,
                })
            })
            .map_err(|err| err.to_string())?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row.map_err(|err| err.to_string())?);
        }
        Ok(runs)
    }
}

fn row_to_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationRule> {
    Ok(AutomationRule {
        id: row.get(0)?,
        name: row.get(1)?,
        cron_expr: row.get(2)?,
        working_dir: row.get(3)?,
        prompt: row.get(4)?,
        model_preference: row.get(5)?,
        enabled: row.get::<_, i32>(6)? != 0,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        last_run_at: row.get(9)?,
        next_run_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_and_run_history_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let db = AutomationDb::open(&temp.path().join("automation.db")).unwrap();

        let created = db
            .create_rule(CreateRuleInput {
                name: "Nightly review".into(),
                cron_expr: "0 9 * * *".into(),
                working_dir: "/repo".into(),
                prompt: "Check CI status".into(),
                model_preference: None,
                enabled: true,
            })
            .unwrap();
        assert!(created.next_run_at.is_some());
        assert_eq!(db.list_rules().unwrap().len(), 1);

        let updated = db
            .update_rule(
                &created.id,
                UpdateRuleInput {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(!updated.enabled);
        assert!(updated.next_run_at.is_none());

        let run = db.record_run_started(&updated, "manual").unwrap();
        db.attach_run_session(&run.id, "sess-123").unwrap();
        db.finish_run(&run.id, "completed", None).unwrap();
        let runs = db.list_runs(10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].session_id.as_deref(), Some("sess-123"));
        assert_eq!(runs[0].status, "completed");

        assert!(db.delete_rule(&created.id).unwrap());
        assert!(db.list_rules().unwrap().is_empty());
    }
}
