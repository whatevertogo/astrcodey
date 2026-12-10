//! Complete server gateway ownership.

use std::sync::Arc;

use astrcode_runtime::{
    RuntimeApp, RuntimeEventBus, ServerRuntime, SessionCommandService, WorkspaceService,
};

/// Fully initialized server application shared by HTTP/SSE and ACP gateways.
///
/// Thin gateway facade over [`RuntimeApp`].
pub struct ServerApp {
    runtime_app: Arc<RuntimeApp>,
}

impl ServerApp {
    pub fn new(runtime: Arc<ServerRuntime>) -> Arc<Self> {
        Arc::new(Self {
            runtime_app: RuntimeApp::new(runtime),
        })
    }

    pub fn from_runtime_app(runtime_app: Arc<RuntimeApp>) -> Arc<Self> {
        Arc::new(Self { runtime_app })
    }

    pub fn runtime(&self) -> &Arc<ServerRuntime> {
        self.runtime_app.runtime()
    }

    pub fn event_bus(&self) -> &Arc<RuntimeEventBus> {
        self.runtime_app.event_bus()
    }

    pub(crate) fn session_commands(&self) -> &SessionCommandService {
        self.runtime_app.session_commands()
    }

    pub(crate) fn workspace(&self) -> &WorkspaceService {
        self.runtime_app.workspace()
    }

    pub(crate) fn request_shutdown(&self) {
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
        self.runtime_app.shutdown().await;
    }
}
