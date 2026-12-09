//! Complete protocol-free application kernel ownership.

use std::sync::Arc;

use tokio::sync::OnceCell;

use super::ServerRuntime;
use crate::{
    runtime_event_bus::RuntimeEventBus, session_command_service::SessionCommandService,
    turn_scheduler::TurnScheduler, workspace::WorkspaceService,
};

/// Fully initialized protocol-free runtime application shared by any gateway.
///
/// A [`ServerRuntime`] owns durable services. `RuntimeApp` adds the process-wide
/// domain event bus, session command service, startup repair, and shutdown
/// lifecycle without spawning transport-specific actors.
pub struct RuntimeApp {
    runtime: Arc<ServerRuntime>,
    session_commands: SessionCommandService,
    workspace: WorkspaceService,
    initialized: OnceCell<()>,
    shutdown: OnceCell<()>,
}

impl RuntimeApp {
    pub fn new(runtime: Arc<ServerRuntime>) -> Arc<Self> {
        let session_commands = SessionCommandService::new(Arc::clone(&runtime));
        let workspace = WorkspaceService::new(
            Arc::clone(runtime.session_manager()),
            Arc::clone(runtime.event_store()),
        );
        Arc::new(Self {
            runtime,
            session_commands,
            workspace,
            initialized: OnceCell::new(),
            shutdown: OnceCell::new(),
        })
    }

    pub fn runtime(&self) -> &Arc<ServerRuntime> {
        &self.runtime
    }

    pub fn event_bus(&self) -> &Arc<RuntimeEventBus> {
        self.runtime.session_manager().event_bus()
    }

    pub fn session_commands(&self) -> &SessionCommandService {
        &self.session_commands
    }

    pub fn workspace(&self) -> &WorkspaceService {
        &self.workspace
    }

    pub fn scheduler(&self) -> &Arc<TurnScheduler> {
        self.runtime.scheduler()
    }

    pub fn request_shutdown(&self) {
        self.runtime.shutdown_token().cancel();
    }

    /// Repair durable turn phases left behind by a previous process before any
    /// transport starts serving requests.
    pub async fn initialize(&self) {
        if let Err(error) = self
            .initialized
            .get_or_try_init(|| async {
                let sessions = self.runtime.session_manager();
                for session_id in self
                    .runtime
                    .event_store()
                    .sessions_to_inspect_on_startup()
                    .await?
                {
                    let state = match sessions.read_model(&session_id).await {
                        Ok(state) => state,
                        Err(error) => {
                            tracing::warn!(
                                %session_id,
                                %error,
                                "failed to inspect session during startup repair"
                            );
                            continue;
                        },
                    };
                    if !state.needs_startup_repair() {
                        continue;
                    }
                    if let Err(error) = self.scheduler().repair_stale(&session_id).await {
                        tracing::warn!(
                            %session_id,
                            %error,
                            "failed to repair stale session during startup"
                        );
                    }
                }
                Ok::<(), astrcode_storage::StorageError>(())
            })
            .await
        {
            tracing::warn!(%error, "failed to enumerate sessions during startup repair");
        }
    }

    /// Stop the kernel application exactly once; concurrent callers wait for
    /// the same shutdown sequence.
    pub async fn shutdown(&self) {
        self.shutdown
            .get_or_init(|| async {
                self.request_shutdown();
                self.scheduler().shutdown_background_tasks().await;
                self.runtime.shutdown_extensions().await;
                self.runtime.session_manager().shutdown_event_sink().await;
            })
            .await;
    }
}
