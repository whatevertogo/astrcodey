use std::{future::Future, panic::AssertUnwindSafe, sync::Arc};

use futures_util::FutureExt;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

#[derive(Debug, thiserror::Error)]
#[error("server background tasks are shutting down")]
pub(crate) struct OwnedTaskSetClosed;

struct AdmissionState {
    accepting: bool,
    closed: bool,
    active_admissions: usize,
}

/// Kernel-owned task lifetime.
///
/// An admission reserves the right to spawn one task. Shutdown first rejects
/// new admissions, waits for admitted callers to register their task, then
/// closes and drains the tracker.
pub(crate) struct OwnedTaskSet {
    state: Mutex<AdmissionState>,
    admissions_drained: Notify,
    tracker: TaskTracker,
}

impl OwnedTaskSet {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(AdmissionState {
                accepting: true,
                closed: false,
                active_admissions: 0,
            }),
            admissions_drained: Notify::new(),
            tracker: TaskTracker::new(),
        })
    }

    pub(crate) fn admit(self: &Arc<Self>) -> Result<OwnedTaskAdmission, OwnedTaskSetClosed> {
        let mut state = self.state.lock();
        if !state.accepting || state.closed {
            return Err(OwnedTaskSetClosed);
        }
        state.active_admissions += 1;
        Ok(OwnedTaskAdmission {
            tasks: Arc::clone(self),
        })
    }

    pub(crate) fn spawn<F>(
        self: &Arc<Self>,
        task: F,
    ) -> Result<tokio::task::JoinHandle<F::Output>, OwnedTaskSetClosed>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        Ok(self.admit()?.spawn(task))
    }

    pub(crate) fn spawn_named(
        self: &Arc<Self>,
        name: &'static str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<()>, OwnedTaskSetClosed> {
        Ok(self.admit()?.spawn_named(name, task))
    }

    /// Spawns a teardown task that remains permitted during shutdown drain
    /// (between `stop_accepting()` and `close_and_wait()`), but is rejected
    /// once `close_and_wait()` closes the tracker.
    pub(crate) fn spawn_teardown<F>(
        &self,
        task: F,
    ) -> Result<tokio::task::JoinHandle<F::Output>, OwnedTaskSetClosed>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let state = self.state.lock();
        if state.closed {
            return Err(OwnedTaskSetClosed);
        }
        // Invariant: holding `state` serializes with `close_admission` so
        // `self.tracker.spawn` cannot race with `self.tracker.close()`.
        Ok(self.tracker.spawn(task))
    }

    pub(crate) fn stop_accepting(&self) {
        self.state.lock().accepting = false;
    }

    pub(crate) async fn wait_for_admissions(&self) {
        loop {
            let notified = self.admissions_drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().active_admissions == 0 {
                break;
            }
            notified.await;
        }
    }

    async fn close_admission(&self) {
        self.stop_accepting();
        self.wait_for_admissions().await;
        let mut state = self.state.lock();
        state.closed = true;
        self.tracker.close();
    }

    pub(crate) async fn close_and_wait(&self) {
        self.close_admission().await;
        self.tracker.wait().await;
    }
}

pub(crate) struct OwnedTaskAdmission {
    tasks: Arc<OwnedTaskSet>,
}

impl OwnedTaskAdmission {
    pub(crate) fn spawn<F>(self, task: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let handle = self.tasks.tracker.spawn(task);
        drop(self);
        handle
    }

    pub(crate) fn spawn_named(
        self,
        name: &'static str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.spawn(async move {
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                tracing::error!(task = name, "owned background task panicked");
            }
        })
    }
}

impl Drop for OwnedTaskAdmission {
    fn drop(&mut self) {
        let mut state = self.tasks.state.lock();
        state.active_admissions -= 1;
        if state.active_admissions == 0 {
            self.tasks.admissions_drained.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future, sync::Arc};

    use tokio::sync::oneshot;

    use super::OwnedTaskSet;

    struct DropSignal(Option<oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test]
    async fn admission_closes_without_losing_owned_tasks() {
        let tasks = OwnedTaskSet::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let admission = tasks.admit().unwrap();
        let closing_tasks = Arc::clone(&tasks);
        let mut closing = tokio::spawn(async move {
            closing_tasks.close_and_wait().await;
        });
        tokio::task::yield_now().await;
        assert!(tasks.admit().is_err());
        assert!(!closing.is_finished());

        let handle = admission.spawn(async move {
            let _drop_signal = DropSignal(Some(dropped_tx));
            let _ = started_tx.send(());
            future::pending::<()>().await;
        });

        started_rx.await.unwrap();
        assert!(!closing.is_finished());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        dropped_rx.await.unwrap();
        (&mut closing).await.unwrap();
        assert!(tasks.spawn(async {}).is_err());
        assert!(tasks.spawn_teardown(async {}).is_err());
    }

    #[tokio::test]
    async fn spawn_teardown_runs_during_drain_and_rejects_after_close() {
        let tasks = OwnedTaskSet::new();
        tasks.stop_accepting();
        assert!(tasks.spawn(async {}).is_err());

        let handle = tasks.spawn_teardown(async { 42usize }).unwrap();
        assert_eq!(handle.await.unwrap(), 42);

        tasks.close_and_wait().await;
        assert!(tasks.spawn_teardown(async {}).is_err());
    }

    #[tokio::test]
    async fn finished_owned_tasks_are_released_from_tracker() {
        let tasks = OwnedTaskSet::new();
        let h1 = tasks.spawn_named("one", async {}).unwrap();
        h1.await.unwrap();
        let h2 = tasks.spawn_named("two", async {}).unwrap();
        h2.await.unwrap();
        assert_eq!(tasks.tracker.len(), 0);
    }
}
