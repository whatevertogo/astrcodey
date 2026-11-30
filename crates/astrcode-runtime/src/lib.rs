//! Protocol-free application kernel for Astrcode.

pub mod bootstrap;
pub mod child_session;
pub mod config_manager;
pub mod presentation;
pub mod runtime_event_bus;
pub mod session_command_contract;
pub mod session_command_service;
pub mod session_manager;
pub mod session_operations;
pub mod session_resource_cleanup;
pub mod turn_registry;
pub mod turn_scheduler;

pub use bootstrap::{BootstrapError, BootstrapOptions, RuntimeApp, ServerRuntime, bootstrap_with};
pub use config_manager::ConfigManager;
pub use runtime_event_bus::{RuntimeEventBus, RuntimeNotification, StreamingSnapshot};
pub use session_command_contract::HandlerError;
pub use session_command_service::SessionCommandService;
pub use session_manager::{SessionManager, SessionManagerError};
pub use turn_registry::TurnRegistry;
pub use turn_scheduler::{TurnScheduleError, TurnScheduler};

#[cfg(any(test, feature = "testing"))]
pub mod test_support;

mod attachment_preparation;
mod delivery_gates;
mod queue_drains;
mod task_utils;
