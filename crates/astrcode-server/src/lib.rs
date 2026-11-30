//! astrcode-server: Protocol gateway over `astrcode-runtime`.

pub mod acp;
pub mod bootstrap;
pub mod http;
pub mod transport;

pub use astrcode_runtime::{HandlerError, SessionManagerError};
pub use handler::CommandHandle;
pub use server_event_bus::ServerEventBus;

#[cfg(any(test, feature = "testing"))]
pub mod test_support;

mod handler;
mod protocol_mapping;
mod server_event_bus;
