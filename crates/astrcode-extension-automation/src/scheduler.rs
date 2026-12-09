//! Lifecycle-owned cron scheduler and bounded rule runner backed by `ExtensionTasks`
//! and `ExtensionHost::session_control()`.

use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks},
    host::ExtensionHost,
    wire::session::{HostCreateRootSessionRequest, HostRootSubmitTurnRequest},
};
use jiff::Timestamp;
use parking_lot::RwLock;
use tokio::sync::{Notify, Semaphore};

use crate::db::{AutomationDb, AutomationRule, AutomationRun};

const SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_RUNS: usize = 2;

#[derive(Clone)]
pub(crate) struct AutomationRuntime {
    db: Arc<RwLock<Option<Arc<AutomationDb>>>>,
    host: Arc<RwLock<Option<ExtensionHost>>>,
    tasks: Arc<RwLock<Option<ExtensionTasks>>>,
    wakeup: Arc<Notify>,
    concurrency: Arc<Semaphore>,
}

impl Default for AutomationRuntime {
    fn default() -> Self {
        Self {
            db: Arc::new(RwLock::new(None)),
            host: Arc::new(RwLock::new(None)),
            tasks: Arc::new(RwLock::new(None)),
            wakeup: Arc::new(Notify::new()),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_RUNS)),
        }
    }
}

impl AutomationRuntime {
    pub(crate) fn start(
        &self,
        db: Arc<AutomationDb>,
        host: ExtensionHost,
        tasks: ExtensionTasks,
    ) -> Result<(), ExtensionError> {
        *self.db.write() = Some(db);
        *self.host.write() = Some(host);
        *self.tasks.write() = Some(tasks.clone());

        let runtime = self.clone();
        tasks.spawn("automation-scheduler", async move {
            let mut interval = tokio::time::interval(SCHEDULER_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = interval.tick() => {},
                    _ = runtime.wakeup.notified() => {},
                }
                runtime.dispatch_due_rules().await;
            }
        });
        Ok(())
    }

    pub(crate) fn stop(&self) {
        *self.host.write() = None;
        *self.tasks.write() = None;
        *self.db.write() = None;
    }

    pub(crate) fn db(&self) -> Result<Arc<AutomationDb>, ExtensionError> {
        self.db.read().as_ref().cloned().ok_or_else(|| {
            ExtensionError::Internal("automation database is not initialized".into())
        })
    }

    pub(crate) fn notify_schedule_changed(&self) {
        self.wakeup.notify_one();
    }

    pub(crate) fn trigger_rule_now(&self, rule_id: &str) -> Result<AutomationRun, ExtensionError> {
        let db = self.db()?;
        let rule = db
            .get_rule(rule_id)
            .map_err(ExtensionError::Internal)?
            .ok_or_else(|| {
                ExtensionError::invalid_input(
                    format!("automation rule `{rule_id}` not found"),
                    None,
                )
            })?;
        let run = db
            .record_run_started(&rule, "manual")
            .map_err(ExtensionError::Internal)?;
        self.spawn_run(rule, run.clone())?;
        Ok(run)
    }

    async fn dispatch_due_rules(&self) {
        let Ok(db) = self.db() else {
            return;
        };
        let due =
            match tokio::task::spawn_blocking(move || db.claim_due_rules(Timestamp::now())).await {
                Ok(Ok(rules)) => rules,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to query due automation rules");
                    return;
                },
                Err(error) => {
                    tracing::warn!(%error, "automation due-rule task panicked");
                    return;
                },
            };
        for rule in due {
            let Ok(db) = self.db() else {
                return;
            };
            match db.record_run_started(&rule, "schedule") {
                Ok(run) => {
                    if let Err(error) = self.spawn_run(rule, run) {
                        tracing::warn!(%error, "failed to spawn scheduled automation run");
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, "failed to persist scheduled automation run");
                },
            }
        }
    }

    fn spawn_run(&self, rule: AutomationRule, run: AutomationRun) -> Result<(), ExtensionError> {
        let tasks = self
            .tasks
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("automation runtime is stopped".into()))?;
        let host = self
            .host
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("automation host is unavailable".into()))?;
        let db = self.db()?;
        let semaphore = Arc::clone(&self.concurrency);
        let task_name = format!("automation-run-{}", run.id);

        tasks.spawn(task_name, async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                let _ = db.finish_run(&run.id, "failed", Some("scheduler closed"));
                return;
            };

            let result = execute_rule_session(&db, &host, &rule, &run.id).await;
            match result {
                Ok(()) => {
                    if let Err(error) = db.finish_run(&run.id, "completed", None) {
                        tracing::warn!(run_id = %run.id, %error, "failed to mark automation run completed");
                    }
                },
                Err(message) => {
                    tracing::warn!(run_id = %run.id, rule_id = %rule.id, error = %message, "automation run failed");
                    let _ = db.finish_run(&run.id, "failed", Some(&message));
                },
            }
        });
        Ok(())
    }
}

async fn execute_rule_session(
    db: &Arc<AutomationDb>,
    host: &ExtensionHost,
    rule: &AutomationRule,
    run_id: &str,
) -> Result<(), String> {
    let session_client = host
        .session_control()
        .map_err(|error| format!("session_control unavailable: {error}"))?;
    let created = session_client
        .create_root(HostCreateRootSessionRequest {
            working_dir: Some(rule.working_dir.clone()),
            system_prompt: None,
            model_preference: rule.model_preference.clone(),
            tool_selection: None,
        })
        .await
        .map_err(|error| format!("create root session failed: {error}"))?;

    db.attach_run_session(run_id, &created.session_id)?;

    session_client
        .submit_root_turn(HostRootSubmitTurnRequest::new(
            created.session_id,
            rule.prompt.clone(),
        ))
        .await
        .map_err(|error| format!("submit turn failed: {error}"))?;
    Ok(())
}
