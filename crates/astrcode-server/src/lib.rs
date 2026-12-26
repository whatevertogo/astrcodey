//! astrcode-server: Protocol gateway over `astrcode-runtime`.

pub mod acp;
pub mod bootstrap;
pub mod http;

pub use astrcode_runtime::RuntimeEventBus;
pub(crate) use astrcode_runtime::{HandlerError, SessionManagerError};

#[cfg(any(test, feature = "testing"))]
pub mod test_support;

mod protocol_mapping;
