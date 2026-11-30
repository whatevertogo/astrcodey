//! Complete server gateway ownership.

use std::sync::{Arc, OnceLock};

use astrcode_runtime::{RuntimeApp, ServerRuntime, SessionCommandService, TurnScheduler};
use tokio::sync::OnceCell;

use crate::{
    handler::{CommandHandle, CommandHandler},
    server_event_bus::ServerEventBus,
};

/// Fully initialized server application shared by all transports.
///
/// Wraps [`RuntimeApp`] with a protocol-facing [`ServerEventBus`] and a lazily
/// spawned interactive [`CommandHandle`] actor so pure HTTP/ACP servers never
/// spawn an idle command actor or recap ticker.
pub struct ServerApp {
    runtime_app: Arc<RuntimeApp>,
    event_bus: Arc<ServerEventBus>,
    command_handle: OnceLock<CommandHandle>,
    shutdown: OnceCell<()>,
}

impl ServerApp {
    pub fn new(runtime: Arc<ServerRuntime>) -> Arc<Self> {
        let runtime_app = RuntimeApp::new(runtime);
        let event_bus = Arc::new(ServerEventBus::from_runtime(Arc::clone(
            runtime_app.event_bus(),
        )));
        Arc::new(Self {
            runtime_app,
            event_bus,
            command_handle: OnceLock::new(),
            shutdown: OnceCell::new(),
        })
    }

    pub fn runtime_app(&self) -> &Arc<RuntimeApp> {
        &self.runtime_app
    }

    pub fn runtime(&self) -> &Arc<ServerRuntime> {
        self.runtime_app.runtime()
    }

    pub fn event_bus(&self) -> &Arc<ServerEventBus> {
        &self.event_bus
    }

    pub fn command_handle(&self) -> &CommandHandle {
        self.command_handle.get_or_init(|| {
            CommandHandler::spawn_actor(
                Arc::clone(self.runtime()),
                Arc::clone(self.scheduler()),
                Arc::clone(&self.event_bus),
                self.session_commands().clone(),
            )
        })
    }

    pub(crate) fn session_commands(&self) -> &SessionCommandService {
        self.runtime_app.session_commands()
    }

    pub(crate) fn scheduler(&self) -> &Arc<TurnScheduler> {
        self.runtime_app.scheduler()
    }

    pub fn request_shutdown(&self) {
        self.runtime_app.request_shutdown();
    }

    /// Repair durable turn phases left behind by a previous process before any
    /// transport starts serving requests.
    pub async fn initialize(&self) {
        self.runtime_app.initialize().await;
    }

    /// Stop the application exactly once; concurrent callers wait for the same
    /// shutdown sequence.
    pub async fn shutdown(&self) {
        self.shutdown
            .get_or_init(|| async {
                self.request_shutdown();
                if let Some(command_handle) = self.command_handle.get() {
                    command_handle.shutdown().await;
                }
                self.runtime_app.shutdown().await;
            })
            .await;
    }
}
