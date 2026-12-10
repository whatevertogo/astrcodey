//! Lifecycle-owned scheduler and bounded task runner backed by `ExtensionTasks`
//! and `ExtensionHost::session_control()`.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks},
    host::ExtensionHost,
    wire::session::{HostCreateRootSessionRequest, HostRootSubmitTurnRequest},
};
use jiff::Timestamp;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::db::{
    DbError, FutureTask, FutureTaskDb, FutureTaskRun, RUN_STATUS_CANCELLED, RUN_STATUS_COMPLETED,
    RUN_STATUS_FAILED,
};

const SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_RUNS: usize = 2;

type ActiveRunTokens = Arc<Mutex<HashMap<String, Vec<(String, CancellationToken)>>>>;

#[derive(Clone)]
pub(crate) struct FutureTaskRuntime {
    db: Arc<RwLock<Option<Arc<FutureTaskDb>>>>,
    host: Arc<RwLock<Option<ExtensionHost>>>,
    tasks: Arc<RwLock<Option<ExtensionTasks>>>,
    wakeup: Arc<Notify>,
    concurrency: Arc<Semaphore>,
    deleting_tasks: Arc<Mutex<HashSet<String>>>,
    active_tokens: ActiveRunTokens,
}

impl Default for FutureTaskRuntime {
    fn default() -> Self {
        Self {
            db: Arc::new(RwLock::new(None)),
            host: Arc::new(RwLock::new(None)),
            tasks: Arc::new(RwLock::new(None)),
            wakeup: Arc::new(Notify::new()),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_RUNS)),
            deleting_tasks: Arc::new(Mutex::new(HashSet::new())),
            active_tokens: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl FutureTaskRuntime {
    #[cfg(test)]
    pub(crate) fn with_db_for_test(db: Arc<FutureTaskDb>) -> Self {
        let runtime = Self::default();
        *runtime.db.write() = Some(db);
        runtime
    }

    pub(crate) fn start(
        &self,
        db: Arc<FutureTaskDb>,
        host: ExtensionHost,
        tasks: ExtensionTasks,
    ) -> Result<(), ExtensionError> {
        *self.db.write() = Some(db);
        *self.host.write() = Some(host);
        *self.tasks.write() = Some(tasks.clone());

        let runtime = self.clone();
        let cancellation = tasks.cancellation();
        tasks.spawn("future-tasks-scheduler", async move {
            let mut interval = tokio::time::interval(SCHEDULER_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => break,
                    _ = interval.tick() => {},
                    _ = runtime.wakeup.notified() => {},
                }
                runtime.dispatch_due_tasks().await;
            }
        });
        Ok(())
    }

    pub(crate) fn stop(&self) {
        let tokens: Vec<CancellationToken> = {
            let mut guard = self.active_tokens.lock();
            guard
                .drain()
                .flat_map(|(_, list)| list.into_iter().map(|(_, token)| token))
                .collect()
        };
        for token in tokens {
            token.cancel();
        }
        *self.host.write() = None;
        *self.tasks.write() = None;
        *self.db.write() = None;
    }

    fn db(&self) -> Result<Arc<FutureTaskDb>, ExtensionError> {
        self.db.read().as_ref().cloned().ok_or_else(|| {
            ExtensionError::Internal("future tasks database is not initialized".into())
        })
    }

    pub(crate) async fn with_db<T: Send + 'static>(
        &self,
        op: impl FnOnce(&FutureTaskDb) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, ExtensionError> {
        let db = self.db()?;
        tokio::task::spawn_blocking(move || op(&db))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(map_db_error)
    }

    pub(crate) fn notify_schedule_changed(&self) {
        self.wakeup.notify_one();
    }

    /// Delete a task while cancelling any queued or launching runs for that task.
    pub(crate) async fn delete_task(&self, task_id: &str) -> Result<bool, ExtensionError> {
        let task_id_owned = task_id.to_owned();

        self.deleting_tasks.lock().insert(task_id_owned.clone());
        let tokens = self
            .active_tokens
            .lock()
            .remove(task_id)
            .unwrap_or_default();
        for (_, token) in tokens {
            token.cancel();
        }

        let delete_id = task_id_owned.clone();
        let result = self.with_db(move |db| db.delete_task(&delete_id)).await;

        self.deleting_tasks.lock().remove(&task_id_owned);
        self.notify_schedule_changed();

        result
    }

    pub(crate) async fn trigger_task_now(
        &self,
        task_id: &str,
    ) -> Result<FutureTaskRun, ExtensionError> {
        if self.deleting_tasks.lock().contains(task_id) {
            return Err(ExtensionError::NotFound(format!(
                "future task `{task_id}` is being deleted"
            )));
        }
        let lookup_id = task_id.to_owned();
        let (task, run) = self
            .with_db(move |db| {
                let task = db.get_task(&lookup_id)?.ok_or_else(|| {
                    DbError::NotFound(format!("future task `{lookup_id}` not found"))
                })?;
                let run = db.record_run_started(&task, "manual")?;
                Ok((task, run))
            })
            .await?;

        if let Err(error) = self.spawn_run(task, run.clone()) {
            let message = format!("failed to start run: {error}");
            let run_id = run.id.clone();
            let task_id = run.task_id.clone();
            let _ = self
                .with_db(move |db| {
                    db.finish_run(&run_id, &task_id, RUN_STATUS_FAILED, Some(&message))
                })
                .await;
            return Err(error);
        }
        Ok(run)
    }

    async fn dispatch_due_tasks(&self) {
        let Ok(db) = self.db() else {
            return;
        };
        let due =
            match tokio::task::spawn_blocking(move || db.claim_due_tasks(Timestamp::now())).await {
                Ok(Ok(tasks)) => tasks,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to query due future tasks");
                    return;
                },
                Err(error) => {
                    tracing::warn!(%error, "future tasks due-check task panicked");
                    return;
                },
            };

        for task in due {
            if self.deleting_tasks.lock().contains(&task.id) {
                continue;
            }
            let Ok(db) = self.db() else {
                return;
            };
            let task_for_record = task.clone();
            let record_db = Arc::clone(&db);
            let recorded = tokio::task::spawn_blocking(move || {
                record_db.record_run_started(&task_for_record, "schedule")
            })
            .await;
            match recorded {
                Ok(Ok(run)) => {
                    if let Err(error) = self.spawn_run(task, run.clone()) {
                        tracing::warn!(
                            run_id = %run.id,
                            %error,
                            "failed to start scheduled future task run"
                        );
                        let message = format!("failed to start run: {error}");
                        let _ = finish_run_async(
                            &db,
                            &run.id,
                            &run.task_id,
                            RUN_STATUS_FAILED,
                            Some(&message),
                        )
                        .await;
                    }
                },
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to persist scheduled future task run");
                },
                Err(error) => {
                    tracing::warn!(%error, "future task run-record task panicked");
                },
            }
        }
    }

    fn spawn_run(&self, task: FutureTask, run: FutureTaskRun) -> Result<(), ExtensionError> {
        let tasks =
            self.tasks.read().clone().ok_or_else(|| {
                ExtensionError::Internal("future tasks runtime is stopped".into())
            })?;
        let host =
            self.host.read().clone().ok_or_else(|| {
                ExtensionError::Internal("future tasks host is unavailable".into())
            })?;
        let db = self.db()?;
        let semaphore = Arc::clone(&self.concurrency);
        let deleting = Arc::clone(&self.deleting_tasks);
        let active_tokens = Arc::clone(&self.active_tokens);

        let token = CancellationToken::new();
        active_tokens
            .lock()
            .entry(task.id.clone())
            .or_default()
            .push((run.id.clone(), token.clone()));

        let task_name = format!("future-task-run-{}", run.id);
        tasks.spawn(task_name, async move {
            let _cleanup = TokenCleanup {
                active_tokens,
                task_id: task.id.clone(),
                run_id: run.id.clone(),
            };

            let permit = tokio::select! {
                _ = token.cancelled() => {
                    let _ = finish_run_async(&db, &run.id, &task.id, RUN_STATUS_CANCELLED, Some("task deleted before execution")).await;
                    return;
                }
                permit = semaphore.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        let _ = finish_run_async(&db, &run.id, &task.id, RUN_STATUS_CANCELLED, Some("scheduler closed")).await;
                        return;
                    }
                }
            };
            let _permit = permit;

            if token.is_cancelled() || deleting.lock().contains(&task.id) {
                let _ = finish_run_async(
                    &db,
                    &run.id,
                    &task.id,
                    RUN_STATUS_CANCELLED,
                    Some("task deleted before execution"),
                )
                .await;
                return;
            }

            // The submitted turn cannot be aborted through the session wire, so an in-flight run
            // is always tracked to its real completion; only pre-execution cancellation is
            // reported as `cancelled`.
            let result = execute_task_session(&db, &host, &task, &run).await;
            match result {
                Ok(()) => {
                    if let Err(error) =
                        finish_run_async(&db, &run.id, &task.id, RUN_STATUS_COMPLETED, None).await
                    {
                        tracing::warn!(
                            run_id = %run.id,
                            %error,
                            "failed to mark future task run completed"
                        );
                    }
                },
                Err(message) => {
                    tracing::warn!(
                        run_id = %run.id,
                        task_id = %task.id,
                        error = %message,
                        "future task run failed"
                    );
                    let _ = finish_run_async(
                        &db,
                        &run.id,
                        &task.id,
                        RUN_STATUS_FAILED,
                        Some(&message),
                    )
                    .await;
                },
            }
        });
        Ok(())
    }
}

struct TokenCleanup {
    active_tokens: ActiveRunTokens,
    task_id: String,
    run_id: String,
}

impl Drop for TokenCleanup {
    fn drop(&mut self) {
        let mut guard = self.active_tokens.lock();
        if let Some(list) = guard.get_mut(&self.task_id) {
            list.retain(|(existing_id, token)| {
                existing_id != &self.run_id && !token.is_cancelled()
            });
            if list.is_empty() {
                guard.remove(&self.task_id);
            }
        }
    }
}

fn map_db_error(err: DbError) -> ExtensionError {
    match err {
        DbError::InvalidInput(msg) => ExtensionError::invalid_input(msg, None),
        DbError::NotFound(msg) => ExtensionError::NotFound(msg),
        DbError::Storage(msg) => ExtensionError::Internal(msg),
    }
}

async fn finish_run_async(
    db: &Arc<FutureTaskDb>,
    run_id: &str,
    task_id: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), String> {
    let db = Arc::clone(db);
    let run_id = run_id.to_owned();
    let task_id = task_id.to_owned();
    let status = status.to_owned();
    let error = error.map(ToOwned::to_owned);
    tokio::task::spawn_blocking(move || db.finish_run(&run_id, &task_id, &status, error.as_deref()))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
}

fn format_task_turn_prompt(task: &FutureTask, trigger: &str) -> String {
    let kind = if task.run_once {
        "one-time future task"
    } else {
        "recurring future task"
    };
    format!(
        "[Scheduled {kind}: \"{name}\" (trigger: {trigger})]\n\nExecute the following task \
         directly in the configured workspace and report the outcome clearly:\n\n{prompt}",
        name = task.name,
        prompt = task.prompt,
    )
}

async fn execute_task_session(
    db: &Arc<FutureTaskDb>,
    host: &ExtensionHost,
    task: &FutureTask,
    run: &FutureTaskRun,
) -> Result<(), String> {
    let session_client = host
        .session_control()
        .map_err(|error| format!("session_control unavailable: {error}"))?;
    let created = session_client
        .create_root(HostCreateRootSessionRequest {
            working_dir: Some(task.working_dir.clone()),
            system_prompt: None,
            model_preference: task.model_preference.clone(),
            tool_selection: None,
        })
        .await
        .map_err(|error| format!("create root session failed: {error}"))?;

    let db_attach = Arc::clone(db);
    let run_id = run.id.clone();
    let session_id_for_db = created.session_id.clone();
    tokio::task::spawn_blocking(move || db_attach.attach_run_session(&run_id, &session_id_for_db))
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;

    let turn_prompt = format_task_turn_prompt(task, &run.trigger);
    session_client
        .submit_root_turn(HostRootSubmitTurnRequest::new(
            created.session_id,
            turn_prompt,
        ))
        .await
        .map_err(|error| format!("submit turn failed: {error}"))?;
    Ok(())
}
