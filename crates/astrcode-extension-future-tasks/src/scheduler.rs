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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelReason {
    Shutdown,
    TaskDeleted,
}

impl CancelReason {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Shutdown => "scheduler shutting down before execution",
            Self::TaskDeleted => "task deleted before execution",
        }
    }
}

#[derive(Clone)]
struct RunCancelHandle {
    token: CancellationToken,
    reason: Arc<Mutex<Option<CancelReason>>>,
}

impl RunCancelHandle {
    fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            reason: Arc::new(Mutex::new(None)),
        }
    }

    fn cancel(&self, reason: CancelReason) {
        let mut slot = self.reason.lock();
        if slot.is_none() {
            *slot = Some(reason);
        }
        drop(slot);
        self.token.cancel();
    }

    fn reason(&self) -> Option<CancelReason> {
        *self.reason.lock()
    }
}

#[derive(Default)]
struct ActiveRunRegistry {
    stopped: bool,
    by_task: HashMap<String, Vec<(String, RunCancelHandle)>>,
}

struct ExecutionHandle {
    host: ExtensionHost,
    tasks: ExtensionTasks,
}

struct ActiveRuntime {
    db: Arc<FutureTaskDb>,
    execution: Option<ExecutionHandle>,
    runs: Arc<Mutex<ActiveRunRegistry>>,
}

impl ActiveRuntime {
    fn new(db: Arc<FutureTaskDb>, execution: Option<ExecutionHandle>) -> Self {
        Self {
            db,
            execution,
            runs: Arc::new(Mutex::new(ActiveRunRegistry::default())),
        }
    }

    fn is_stopped(&self) -> bool {
        self.runs.lock().stopped
    }
}

#[derive(Clone)]
pub(crate) struct FutureTaskRuntime {
    active: Arc<RwLock<Option<Arc<ActiveRuntime>>>>,
    wakeup: Arc<Notify>,
    concurrency: Arc<Semaphore>,
    deleting_tasks: Arc<Mutex<HashSet<String>>>,
}

impl Default for FutureTaskRuntime {
    fn default() -> Self {
        Self {
            active: Arc::new(RwLock::new(None)),
            wakeup: Arc::new(Notify::new()),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_RUNS)),
            deleting_tasks: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl FutureTaskRuntime {
    #[cfg(test)]
    pub(crate) fn with_db_for_test(db: Arc<FutureTaskDb>) -> Self {
        let runtime = Self::default();
        *runtime.active.write() = Some(Arc::new(ActiveRuntime::new(db, None)));
        runtime
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
            .read()
            .as_ref()
            .is_some_and(|active| !active.is_stopped())
    }

    pub(crate) fn start(&self, db: Arc<FutureTaskDb>, host: ExtensionHost, tasks: ExtensionTasks) {
        let active = Arc::new(ActiveRuntime::new(
            db,
            Some(ExecutionHandle {
                host,
                tasks: tasks.clone(),
            }),
        ));
        *self.active.write() = Some(active);

        let runtime = self.clone();
        let cancellation = tasks.cancellation();
        tasks.spawn("future-tasks-scheduler", async move {
            let mut interval = tokio::time::interval(SCHEDULER_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => break,
                    _ = interval.tick() => {},
                    _ = runtime.wakeup.notified() => {},
                }
                if cancellation.is_cancelled() {
                    break;
                }
                runtime.dispatch_due_tasks().await;
            }
        });
    }

    pub(crate) fn stop(&self) {
        let previous = self.active.write().take();
        if let Some(active) = previous {
            let handles: Vec<RunCancelHandle> = {
                let mut guard = active.runs.lock();
                guard.stopped = true;
                guard
                    .by_task
                    .drain()
                    .flat_map(|(_, list)| list.into_iter().map(|(_, handle)| handle))
                    .collect()
            };
            for handle in handles {
                handle.cancel(CancelReason::Shutdown);
            }
        }
    }

    fn active_runtime(&self) -> Result<Arc<ActiveRuntime>, ExtensionError> {
        self.active
            .read()
            .as_ref()
            .filter(|active| !active.is_stopped())
            .cloned()
            .ok_or_else(|| ExtensionError::Draining {
                extension_id: crate::EXTENSION_ID.to_owned(),
            })
    }

    pub(crate) async fn with_db<T: Send + 'static>(
        &self,
        op: impl FnOnce(&FutureTaskDb) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, ExtensionError> {
        let active = self.active_runtime()?;
        run_with_db(&active.db, op).await
    }

    pub(crate) fn notify_schedule_changed(&self) {
        self.wakeup.notify_one();
    }

    /// Delete a task while cancelling any queued or launching runs for that task.
    pub(crate) async fn delete_task(&self, task_id: &str) -> Result<bool, ExtensionError> {
        let active = self.active_runtime()?;
        let task_id_owned = task_id.to_owned();

        self.deleting_tasks.lock().insert(task_id_owned.clone());
        let handles = active
            .runs
            .lock()
            .by_task
            .remove(task_id)
            .unwrap_or_default();
        for (_, handle) in handles {
            handle.cancel(CancelReason::TaskDeleted);
        }

        let delete_id = task_id_owned.clone();
        let result = run_with_db(&active.db, move |db| db.delete_task(&delete_id)).await;

        self.deleting_tasks.lock().remove(&task_id_owned);
        self.notify_schedule_changed();

        result
    }

    pub(crate) async fn trigger_task_now(
        &self,
        task_id: &str,
    ) -> Result<FutureTaskRun, ExtensionError> {
        let active = self.active_runtime()?;
        if active.execution.is_none() {
            return Err(ExtensionError::Draining {
                extension_id: crate::EXTENSION_ID.to_owned(),
            });
        }
        if self.deleting_tasks.lock().contains(task_id) {
            return Err(ExtensionError::NotFound(format!(
                "future task `{task_id}` is being deleted"
            )));
        }
        let lookup_id = task_id.to_owned();
        let (task, run) = run_with_db(&active.db, move |db| {
            let task = db
                .get_task(&lookup_id)?
                .ok_or_else(|| DbError::NotFound(format!("future task `{lookup_id}` not found")))?;
            let run = db.record_run_started(&task, "manual")?;
            Ok((task, run))
        })
        .await?;

        if let Err(error) = self.spawn_run(&active, task, run.clone()) {
            mark_spawn_failed(&active.db, &run, &error).await;
            return Err(error);
        }
        Ok(run)
    }

    async fn dispatch_due_tasks(&self) {
        let Ok(active) = self.active_runtime() else {
            return;
        };
        if active.execution.is_none() {
            return;
        }
        let due = match run_with_db(&active.db, |db| db.claim_due_tasks(Timestamp::now())).await {
            Ok(tasks) => tasks,
            Err(error) => {
                if !active.is_stopped() {
                    tracing::warn!(%error, "failed to query due future tasks");
                }
                return;
            },
        };

        for task in due {
            if self.deleting_tasks.lock().contains(&task.id) {
                continue;
            }
            let task_for_record = task.clone();
            match run_with_db(&active.db, move |db| {
                db.record_run_started(&task_for_record, "schedule")
            })
            .await
            {
                Ok(run) => {
                    if active.is_stopped() {
                        let _ = finish_run_async(
                            &active.db,
                            &run.id,
                            &task.id,
                            RUN_STATUS_CANCELLED,
                            Some(CancelReason::Shutdown.message()),
                        )
                        .await;
                        continue;
                    }
                    if let Err(error) = self.spawn_run(&active, task, run.clone()) {
                        tracing::warn!(
                            run_id = %run.id,
                            %error,
                            "failed to start scheduled future task run"
                        );
                        mark_spawn_failed(&active.db, &run, &error).await;
                    }
                },
                Err(error) => {
                    if active.is_stopped() {
                        return;
                    }
                    tracing::warn!(%error, "failed to persist scheduled future task run");
                },
            }
        }
    }

    fn spawn_run(
        &self,
        active: &Arc<ActiveRuntime>,
        task: FutureTask,
        run: FutureTaskRun,
    ) -> Result<(), ExtensionError> {
        let Some(execution) = active.execution.as_ref() else {
            return Err(ExtensionError::Draining {
                extension_id: crate::EXTENSION_ID.to_owned(),
            });
        };
        let db = Arc::clone(&active.db);
        let host = execution.host.clone();
        let tasks = execution.tasks.clone();
        let semaphore = Arc::clone(&self.concurrency);
        let deleting = Arc::clone(&self.deleting_tasks);
        let runs = Arc::clone(&active.runs);

        let cancel_handle = RunCancelHandle::new();
        {
            let mut registry = runs.lock();
            if registry.stopped {
                return Err(ExtensionError::Draining {
                    extension_id: crate::EXTENSION_ID.to_owned(),
                });
            }
            registry
                .by_task
                .entry(task.id.clone())
                .or_default()
                .push((run.id.clone(), cancel_handle.clone()));
        }

        let task_name = format!("future-task-run-{}", run.id);
        tasks.spawn(task_name, async move {
            let _cleanup = TokenCleanup {
                runs,
                task_id: task.id.clone(),
                run_id: run.id.clone(),
            };

            let permit = tokio::select! {
                biased;
                _ = cancel_handle.token.cancelled() => {
                    let reason = cancel_handle.reason().unwrap_or(CancelReason::Shutdown);
                    let _ = finish_run_async(
                        &db,
                        &run.id,
                        &task.id,
                        RUN_STATUS_CANCELLED,
                        Some(reason.message()),
                    )
                    .await;
                    return;
                }
                permit = semaphore.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        let _ = finish_run_async(
                            &db,
                            &run.id,
                            &task.id,
                            RUN_STATUS_CANCELLED,
                            Some(CancelReason::Shutdown.message()),
                        )
                        .await;
                        return;
                    }
                }
            };
            let _permit = permit;

            if let Some(reason) = cancel_handle.reason() {
                let _ = finish_run_async(
                    &db,
                    &run.id,
                    &task.id,
                    RUN_STATUS_CANCELLED,
                    Some(reason.message()),
                )
                .await;
                return;
            }
            if cancel_handle.token.is_cancelled() {
                let _ = finish_run_async(
                    &db,
                    &run.id,
                    &task.id,
                    RUN_STATUS_CANCELLED,
                    Some(CancelReason::Shutdown.message()),
                )
                .await;
                return;
            }
            if deleting.lock().contains(&task.id) {
                let _ = finish_run_async(
                    &db,
                    &run.id,
                    &task.id,
                    RUN_STATUS_CANCELLED,
                    Some(CancelReason::TaskDeleted.message()),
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
                    let _ =
                        finish_run_async(&db, &run.id, &task.id, RUN_STATUS_FAILED, Some(&message))
                            .await;
                },
            }
        });
        Ok(())
    }
}

async fn run_with_db<T: Send + 'static>(
    db: &Arc<FutureTaskDb>,
    op: impl FnOnce(&FutureTaskDb) -> Result<T, DbError> + Send + 'static,
) -> Result<T, ExtensionError> {
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || op(&db))
        .await
        .map_err(|err| ExtensionError::Internal(err.to_string()))?
        .map_err(map_db_error)
}

async fn mark_spawn_failed(db: &Arc<FutureTaskDb>, run: &FutureTaskRun, error: &ExtensionError) {
    let (status, message) = match error {
        ExtensionError::Draining { .. } => (
            RUN_STATUS_CANCELLED,
            CancelReason::Shutdown.message().to_owned(),
        ),
        _ => (RUN_STATUS_FAILED, format!("failed to start run: {error}")),
    };
    let _ = finish_run_async(db, &run.id, &run.task_id, status, Some(&message)).await;
}

struct TokenCleanup {
    runs: Arc<Mutex<ActiveRunRegistry>>,
    task_id: String,
    run_id: String,
}

impl Drop for TokenCleanup {
    fn drop(&mut self) {
        let mut guard = self.runs.lock();
        if let Some(list) = guard.by_task.get_mut(&self.task_id) {
            list.retain(|(existing_id, handle)| {
                existing_id != &self.run_id && !handle.token.is_cancelled()
            });
            if list.is_empty() {
                guard.by_task.remove(&self.task_id);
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use astrcode_extension_sdk::{
        WireErrorCode,
        extension::{ExtensionCapability, internal::extension_tasks},
        host::{
            HostError, HostOperation,
            internal::{HostInvoker, HostScope, extension_host},
        },
        wire::session::HostSubmitTurnOutput,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::db::CreateTaskInput;

    struct GatedSessionHost {
        creates: AtomicUsize,
        active_turns: AtomicUsize,
        max_concurrent_turns: AtomicUsize,
        started_turns: AtomicUsize,
        release: Notify,
        released: std::sync::atomic::AtomicBool,
    }

    impl GatedSessionHost {
        fn new() -> Self {
            Self {
                creates: AtomicUsize::new(0),
                active_turns: AtomicUsize::new(0),
                max_concurrent_turns: AtomicUsize::new(0),
                started_turns: AtomicUsize::new(0),
                release: Notify::new(),
                released: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn release_all(&self) {
            self.released.store(true, Ordering::SeqCst);
            self.release.notify_waiters();
        }
    }

    #[async_trait::async_trait]
    impl HostInvoker for GatedSessionHost {
        async fn invoke(
            &self,
            operation: HostOperation,
            _input: Value,
        ) -> Result<Value, HostError> {
            match operation {
                HostOperation::SessionRootCreate => {
                    let id = self.creates.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(json!({ "session_id": format!("ft-session-{id}") }))
                },
                HostOperation::SessionRootSubmitTurn => {
                    let active = self.active_turns.fetch_add(1, Ordering::SeqCst) + 1;
                    self.max_concurrent_turns
                        .fetch_max(active, Ordering::SeqCst);
                    self.started_turns.fetch_add(1, Ordering::SeqCst);
                    while !self.released.load(Ordering::SeqCst) {
                        self.release.notified().await;
                    }
                    self.active_turns.fetch_sub(1, Ordering::SeqCst);
                    serde_json::to_value(HostSubmitTurnOutput::Completed {
                        content: "done".to_owned(),
                        user_message_id: None,
                        assistant_message_id: None,
                    })
                    .map_err(|err| {
                        HostError::new(WireErrorCode::SerializationFailed, err.to_string())
                    })
                },
                other => Err(HostError::new(
                    WireErrorCode::InternalError,
                    format!("unexpected op: {}", other.wire_name()),
                )),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn make_host(invoker: Arc<GatedSessionHost>) -> ExtensionHost {
        extension_host(
            invoker,
            HostScope::new(
                [ExtensionCapability::InputDelivery],
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootSubmitTurn,
                ],
                false,
                true,
            ),
        )
    }

    fn make_task(db: &FutureTaskDb, name: &str) -> FutureTask {
        db.create_task(
            CreateTaskInput {
                name: name.to_owned(),
                run_once: false,
                cron_expr: Some("0 9 * * *".to_owned()),
                run_at: None,
                timezone: Some("UTC".to_owned()),
                working_dir: "/repo".to_owned(),
                prompt: format!("execute {name}"),
                model_preference: None,
                enabled: true,
            },
            Timestamp::now(),
        )
        .unwrap()
    }

    async fn wait_for(deadline_ms: u64, mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
        while !cond() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for scheduler test condition"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn scheduler_bounds_concurrent_runs_and_completes_queued_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(FutureTaskDb::open(&dir.path().join("future_tasks.db")).unwrap());
        let task = make_task(&db, "bounded-task");

        let invoker = Arc::new(GatedSessionHost::new());
        let host = make_host(Arc::clone(&invoker));
        let tasks = extension_tasks("future-tasks-concurrency-test");
        let runtime = FutureTaskRuntime::default();
        runtime.start(Arc::clone(&db), host, tasks.clone());

        for _ in 0..4 {
            runtime.trigger_task_now(&task.id).await.unwrap();
        }

        wait_for(3000, || {
            invoker.started_turns.load(Ordering::SeqCst) == MAX_CONCURRENT_RUNS
        })
        .await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            invoker.max_concurrent_turns.load(Ordering::SeqCst),
            MAX_CONCURRENT_RUNS
        );

        invoker.release_all();
        wait_for(3000, || {
            db.list_runs(10)
                .unwrap()
                .iter()
                .filter(|r| r.status == RUN_STATUS_COMPLETED)
                .count()
                == 4
        })
        .await;
        assert_eq!(
            invoker.max_concurrent_turns.load(Ordering::SeqCst),
            MAX_CONCURRENT_RUNS
        );

        runtime.stop();
        tasks.cancellation().cancel();
    }

    #[tokio::test]
    async fn scheduler_distinguishes_shutdown_from_task_deleted_for_queued_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(FutureTaskDb::open(&dir.path().join("future_tasks.db")).unwrap());
        let task_a = make_task(&db, "blocker");
        let task_b = make_task(&db, "to-delete");
        let task_c = make_task(&db, "to-shutdown");

        let invoker = Arc::new(GatedSessionHost::new());
        let host = make_host(Arc::clone(&invoker));
        let tasks = extension_tasks("future-tasks-cancel-reason-test");
        let runtime = FutureTaskRuntime::default();
        runtime.start(Arc::clone(&db), host, tasks.clone());

        // Saturate MAX_CONCURRENT_RUNS = 2 slots with task_a.
        runtime.trigger_task_now(&task_a.id).await.unwrap();
        runtime.trigger_task_now(&task_a.id).await.unwrap();
        wait_for(3000, || {
            invoker.started_turns.load(Ordering::SeqCst) == MAX_CONCURRENT_RUNS
        })
        .await;

        // Queue one run for task_b (will be deleted) and one for task_c (will hit shutdown).
        let run_b = runtime.trigger_task_now(&task_b.id).await.unwrap();
        let run_c = runtime.trigger_task_now(&task_c.id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Delete task_b -> must record TaskDeleted reason.
        assert!(runtime.delete_task(&task_b.id).await.unwrap());
        wait_for(3000, || {
            db.list_runs(20)
                .unwrap()
                .into_iter()
                .find(|r| r.id == run_b.id)
                .is_some_and(|r| r.status == RUN_STATUS_CANCELLED)
        })
        .await;

        // Stop runtime -> must record Shutdown reason for task_c (not TaskDeleted).
        runtime.stop();
        assert!(!runtime.is_active());
        assert!(matches!(
            runtime.with_db(|db| db.list_tasks()).await,
            Err(ExtensionError::Draining { .. })
        ));

        wait_for(3000, || {
            db.list_runs(20)
                .unwrap()
                .into_iter()
                .find(|r| r.id == run_c.id)
                .is_some_and(|r| r.status == RUN_STATUS_CANCELLED)
        })
        .await;

        let runs = db.list_runs(20).unwrap();
        let finished_b = runs.iter().find(|r| r.id == run_b.id).unwrap();
        assert_eq!(
            finished_b.error.as_deref(),
            Some(CancelReason::TaskDeleted.message())
        );
        let finished_c = runs.iter().find(|r| r.id == run_c.id).unwrap();
        assert_eq!(
            finished_c.error.as_deref(),
            Some(CancelReason::Shutdown.message())
        );

        invoker.release_all();
        tasks.cancellation().cancel();
    }
}
