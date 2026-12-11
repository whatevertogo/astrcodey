use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::extension::ExtensionError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

pub(super) const EXTENSION_INVOCATION_CAPACITY: u32 = 1_024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SupervisorState {
    Initializing,
    Ready,
    Draining,
    Failed(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SupervisorSnapshot {
    pub(super) extension_id: String,
    pub(super) generation: u64,
    pub(super) state: SupervisorState,
}

struct SupervisorInner {
    extension_id: Arc<str>,
    state: parking_lot::Mutex<SupervisorSnapshot>,
    permits: Arc<Semaphore>,
    draining: CancellationToken,
}

#[derive(Clone)]
pub(super) struct ExtensionAdmission {
    inner: Arc<SupervisorInner>,
}

impl ExtensionAdmission {
    pub(super) async fn acquire(&self) -> Result<OwnedSemaphorePermit, ExtensionError> {
        if self.inner.draining.is_cancelled() {
            return Err(self.draining_error());
        }

        let permit = tokio::select! {
            biased;
            () = self.inner.draining.cancelled() => return Err(self.draining_error()),
            permit = Arc::clone(&self.inner.permits).acquire_owned() => {
                permit.map_err(|_| self.draining_error())?
            },
        };
        if self.inner.draining.is_cancelled() {
            drop(permit);
            return Err(self.draining_error());
        }
        tracing::trace!(
            extension_id = %self.inner.extension_id,
            available_permits = self.inner.permits.available_permits(),
            "extension invocation admitted"
        );
        Ok(permit)
    }

    pub(super) fn snapshot(&self) -> SupervisorSnapshot {
        self.inner.state.lock().clone()
    }

    pub(super) fn draining_token(&self) -> CancellationToken {
        self.inner.draining.clone()
    }

    pub(super) fn draining_error(&self) -> ExtensionError {
        ExtensionError::Draining {
            extension_id: self.inner.extension_id.to_string(),
        }
    }
}

#[derive(Clone)]
pub(super) struct ExtensionSupervisorControl {
    inner: Arc<SupervisorInner>,
}

impl ExtensionSupervisorControl {
    pub(super) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(super) fn mark_draining(&self) -> Result<(), ExtensionError> {
        let mut state = self.inner.state.lock();
        match state.state {
            SupervisorState::Initializing | SupervisorState::Ready => {
                state.state = SupervisorState::Draining;
                self.inner.draining.cancel();
                Ok(())
            },
            SupervisorState::Draining => {
                self.inner.draining.cancel();
                Ok(())
            },
            SupervisorState::Failed(_) | SupervisorState::Stopped => Err(self.unavailable_error()),
        }
    }

    #[cfg(test)]
    pub(super) async fn begin_draining(&self) -> Result<(), ExtensionError> {
        self.mark_draining()?;
        let permits = Arc::clone(&self.inner.permits)
            .acquire_many_owned(EXTENSION_INVOCATION_CAPACITY)
            .await
            .map_err(|_| self.unavailable_error())?;
        drop(permits);
        Ok(())
    }

    pub(super) async fn begin_draining_within(
        &self,
        timeout: Duration,
    ) -> Result<(), ExtensionError> {
        self.mark_draining()?;
        let permits = tokio::time::timeout(
            timeout,
            Arc::clone(&self.inner.permits).acquire_many_owned(EXTENSION_INVOCATION_CAPACITY),
        )
        .await
        .map_err(|_| {
            ExtensionError::Timeout(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
        })?
        .map_err(|_| self.unavailable_error())?;
        drop(permits);
        Ok(())
    }

    fn unavailable_error(&self) -> ExtensionError {
        ExtensionError::Internal(format!(
            "extension {} supervisor is unavailable",
            self.inner.extension_id
        ))
    }
}

pub(super) struct ExtensionSupervisor {
    inner: Arc<SupervisorInner>,
}

impl ExtensionSupervisor {
    pub(super) fn spawn(extension_id: String) -> Self {
        let inner = Arc::new(SupervisorInner {
            extension_id: Arc::from(extension_id.as_str()),
            state: parking_lot::Mutex::new(SupervisorSnapshot {
                extension_id,
                generation: 0,
                state: SupervisorState::Initializing,
            }),
            permits: Arc::new(Semaphore::new(EXTENSION_INVOCATION_CAPACITY as usize)),
            draining: CancellationToken::new(),
        });
        Self { inner }
    }

    pub(super) fn control(&self) -> ExtensionSupervisorControl {
        ExtensionSupervisorControl {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(super) fn admission(&self) -> ExtensionAdmission {
        ExtensionAdmission {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(super) fn mark_ready(&self, generation: u64) {
        let mut state = self.inner.state.lock();
        if matches!(
            state.state,
            SupervisorState::Initializing | SupervisorState::Ready
        ) {
            state.generation = generation;
            state.state = SupervisorState::Ready;
        }
    }

    pub(super) fn finish(self, failure: Option<String>) {
        let mut state = self.inner.state.lock();
        self.inner.draining.cancel();
        self.inner.permits.close();
        state.state = failure
            .map(SupervisorState::Failed)
            .unwrap_or(SupervisorState::Stopped);
    }
}

impl Drop for ExtensionSupervisor {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        self.inner.draining.cancel();
        self.inner.permits.close();
        if !matches!(
            state.state,
            SupervisorState::Failed(_) | SupervisorState::Stopped
        ) {
            state.state = SupervisorState::Stopped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn draining_rejects_queued_and_stale_generation_invocations() {
        let supervisor = ExtensionSupervisor::spawn("test.extension".into());
        supervisor.mark_ready(7);
        let admission = supervisor.admission();
        assert_eq!(admission.snapshot().generation, 7);
        assert_eq!(admission.snapshot().state, SupervisorState::Ready);

        let held = admission.acquire().await.unwrap();
        let control = supervisor.control();
        let drain = tokio::spawn(async move { control.begin_draining().await });
        tokio::task::yield_now().await;

        assert!(matches!(
            admission.acquire().await,
            Err(ExtensionError::Draining { .. })
        ));
        assert!(!drain.is_finished());
        drop(held);
        drain.await.unwrap().unwrap();
        assert!(matches!(
            admission.acquire().await,
            Err(ExtensionError::Draining { .. })
        ));
        assert_eq!(admission.snapshot().state, SupervisorState::Draining);

        supervisor.finish(None);
        assert_eq!(admission.snapshot().state, SupervisorState::Stopped);
    }

    #[tokio::test]
    async fn mark_ready_is_synchronously_visible_and_finish_rejects_draining() {
        let supervisor = ExtensionSupervisor::spawn("sync.extension".into());
        let admission = supervisor.admission();
        let control = supervisor.control();
        assert_eq!(admission.snapshot().state, SupervisorState::Initializing);

        supervisor.mark_ready(42);
        // No yield: synchronous lock updates visibility immediately.
        assert_eq!(admission.snapshot().generation, 42);
        assert_eq!(admission.snapshot().state, SupervisorState::Ready);

        let held = admission.acquire().await.unwrap();
        let timed_out = control
            .begin_draining_within(Duration::from_millis(15))
            .await
            .expect_err("held invocation permit must trigger bounded drain timeout");
        assert!(matches!(timed_out, ExtensionError::Timeout(_)));
        drop(held);

        control
            .begin_draining_within(Duration::from_secs(1))
            .await
            .expect("drain succeeds once permit is released");

        supervisor.finish(Some("boom".into()));
        assert_eq!(
            admission.snapshot().state,
            SupervisorState::Failed("boom".into())
        );
        assert!(control.mark_draining().is_err());
        assert!(
            control
                .begin_draining_within(Duration::from_millis(10))
                .await
                .is_err()
        );
    }
}
