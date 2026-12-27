//! 集成测试构造内部编排组件（需 `testing` feature）。

use std::sync::Arc;

use astrcode_extensions::runner::ExtensionRunner;
use astrcode_storage::SessionStore;

use crate::bootstrap::ServerRuntime;
pub use crate::{
    config_manager::ConfigManager,
    session_manager::SessionManager,
    session_operations::ServerSessionOperations,
    turn_scheduler::{
        DeliveryOutcome, InputDelivery, MAX_PENDING_INPUTS_PER_SESSION, MAX_PROMPT_TEXT_BYTES,
        TurnScheduleError, TurnScheduler,
    },
};

/// Mirrors the production bootstrap host-router wiring so integration tests load
/// bundled extensions against the same backends instead of re-deriving them.
pub fn bind_extension_host_router_for_test(
    runner: &Arc<ExtensionRunner>,
    runtime_services: &astrcode_session::SessionRuntimeServices,
    session_store: Arc<dyn SessionStore>,
    cwd: &std::path::Path,
) {
    crate::bootstrap::bind_extension_host_router(
        runner,
        runtime_services,
        session_store,
        cwd,
        None,
    );
}

/// Wires [`ConfigManager`] to the session manager's [`RuntimeEventBus`] for integration tests
/// that assemble `ServerRuntime` manually instead of calling `bootstrap_with`.
pub fn bind_config_event_bus_for_test(
    config_manager: &ConfigManager,
    session_manager: &SessionManager,
) {
    config_manager.bind_event_bus(session_manager.event_bus());
}

pub async fn shutdown_extensions_for_test(runtime: &ServerRuntime) {
    runtime.shutdown_extensions().await;
}

/// Builds a runtime from already assembled test components.
pub fn assemble_server_runtime(
    event_store: Arc<dyn SessionStore>,
    config_manager: Arc<ConfigManager>,
    session_manager: Arc<SessionManager>,
    scheduler: Arc<TurnScheduler>,
    extension_runner: Arc<ExtensionRunner>,
    runtime_services: Arc<astrcode_session::SessionRuntimeServices>,
    startup_working_dir: std::path::PathBuf,
) -> ServerRuntime {
    ServerRuntime {
        event_store,
        uses_in_memory_store: true,
        config_manager,
        session_manager,
        scheduler,
        extension_runner,
        runtime_services,
        transport_profile: Default::default(),
        startup_working_dir,
        shutdown_token: tokio_util::sync::CancellationToken::new(),
    }
}

pub fn session_started_event_for_test(
    session_id: astrcode_core::types::SessionId,
    working_dir: impl Into<String>,
    model_id: impl Into<String>,
) -> astrcode_core::event::DurableEvent {
    use astrcode_core::event::{
        DurableEvent, DurableEventPayload, PersistedSystemPrompt, SessionStarted,
        SystemPromptSource,
    };

    DurableEvent::session(
        session_id,
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: working_dir.into(),
            model_id: model_id.into(),
            model_override: None,
            parent: None,
            tool_selection: Default::default(),
            source_extension: None,
            initial_system_prompt: PersistedSystemPrompt {
                prompt: astrcode_core::event::RenderedSystemPrompt::dynamic_only(
                    "test system prompt",
                ),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    )
}

pub fn assemble_session_runtime_services_for_test(
    llm: std::sync::Arc<dyn astrcode_core::llm::LlmProvider>,
    effective: astrcode_core::config::EffectiveConfig,
    extension_runner: std::sync::Arc<astrcode_extensions::runner::ExtensionRunner>,
) -> std::sync::Arc<astrcode_session::SessionRuntimeServices> {
    crate::config_manager::assemble_session_runtime_services(llm, effective, extension_runner)
}
