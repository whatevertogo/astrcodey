//! Capability-segregated extension boundary consumed by Session.

use std::sync::Arc;

use astrcode_core::runtime_ports::{
    NoopRuntimePorts, PromptContributor, RuntimeSnapshotProvider, RuntimeSnapshotState,
    SessionOperationsProvider, SessionSandboxProvider, ToolCatalogProvider, TurnExtensionView,
    TurnExtensionViewProvider, TurnHooks,
};

struct FixedTurnExtensionViewProvider {
    view: TurnExtensionView,
}

impl RuntimeSnapshotProvider for FixedTurnExtensionViewProvider {}

impl TurnExtensionViewProvider for FixedTurnExtensionViewProvider {
    fn turn_extension_view(&self) -> TurnExtensionView {
        self.view.clone()
    }
}

/// Groups narrow extension ports without making Session depend on a concrete
/// extension runner.
pub struct SessionExtensionPorts {
    turn_view_provider: Arc<dyn TurnExtensionViewProvider>,
    session_operations: Arc<dyn SessionOperationsProvider>,
    sandbox_provider: Arc<dyn SessionSandboxProvider>,
}

impl SessionExtensionPorts {
    /// Combines ports whose observable state never changes after construction.
    ///
    /// 传入端口在构造后不可变，因此它们共享 generation 0 的固定视图。
    pub fn from_immutable_ports(
        tool_catalog: Arc<dyn ToolCatalogProvider>,
        prompt_contributor: Arc<dyn PromptContributor>,
        turn_hooks: Arc<dyn TurnHooks>,
        session_operations: Arc<dyn SessionOperationsProvider>,
    ) -> Self {
        let view = TurnExtensionView::new(
            0,
            tool_catalog,
            Arc::clone(&prompt_contributor),
            Arc::clone(&turn_hooks),
        );
        Self {
            turn_view_provider: Arc::new(FixedTurnExtensionViewProvider { view }),
            session_operations,
            sandbox_provider: Arc::new(NoopRuntimePorts),
        }
    }

    pub fn from_adapter<T>(adapter: Arc<T>) -> Self
    where
        T: TurnExtensionViewProvider + SessionOperationsProvider + SessionSandboxProvider + 'static,
    {
        Self {
            turn_view_provider: adapter.clone(),
            session_operations: adapter.clone(),
            sandbox_provider: adapter,
        }
    }

    pub(crate) fn turn_extension_view(&self) -> TurnExtensionView {
        self.turn_view_provider.turn_extension_view()
    }

    pub(crate) fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
        self.turn_view_provider.runtime_snapshot_state()
    }

    pub(crate) fn session_operations(&self) -> &dyn SessionOperationsProvider {
        self.session_operations.as_ref()
    }

    pub(crate) fn sandbox_provider(&self) -> Arc<dyn SessionSandboxProvider> {
        Arc::clone(&self.sandbox_provider)
    }
}

impl Default for SessionExtensionPorts {
    fn default() -> Self {
        Self::from_adapter(Arc::new(NoopRuntimePorts))
    }
}
