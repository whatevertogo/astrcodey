//! astrcode-server: Protocol gateway over `astrcode-runtime`.

pub mod acp;
pub mod bootstrap;
pub mod http;

pub use astrcode_runtime::{HandlerError, RuntimeEventBus, SessionManagerError};

#[cfg(any(test, feature = "testing"))]
pub mod test_support;

mod protocol_mapping;
