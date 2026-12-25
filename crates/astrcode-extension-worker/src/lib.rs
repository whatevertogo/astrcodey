//! S5R 3.0 subprocess worker runtime for standard SDK [`Extension`] implementations.
//!
//! External Rust extensions implement [`astrcode_extension_sdk::extension::Extension`] with the
//! same manifest, [`Registrar`](astrcode_extension_sdk::extension::Registrar), and typed handler
//! contexts used by in-process bundled extensions, and serve over stdio via [`run_stdio`].
//!
//! ```no_run
//! use astrcode_extension_sdk::{
//!     builder::manifest,
//!     extension::{Extension, ExtensionManifest},
//! };
//!
//! struct DemoExtension;
//!
//! impl Extension for DemoExtension {
//!     fn manifest(&self) -> ExtensionManifest {
//!         manifest("demo-extension").version("0.1.0").build()
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     if let Err(error) = astrcode_extension_worker::run_stdio(DemoExtension).await {
//!         eprintln!("worker failed: {} ({})", error.message, error.code);
//!         std::process::exit(1);
//!     }
//! }
//! ```

mod dispatch;
mod error;
mod host;
mod manifest;
#[cfg(feature = "ws")]
mod ws;

use astrcode_extension_sdk::extension::Extension;
use astrcode_s5r_runtime::wire::{FrameTransport, ProcessStdioTransport, protocol::ErrorPayload};
#[cfg(feature = "ws")]
pub use ws::{WsServerOptions, serve_ws, serve_ws_listener};

/// Runs an [`Extension`] over the S5R 3.0 stdio transport.
pub async fn run_stdio<E: Extension + 'static>(extension: E) -> Result<(), ErrorPayload> {
    dispatch::run_transport(ProcessStdioTransport::new(), extension).await
}

/// Runs an [`Extension`] over an arbitrary S5R 3.0 frame transport.
pub async fn run_transport<T, E>(transport: T, extension: E) -> Result<(), ErrorPayload>
where
    T: FrameTransport + 'static,
    E: Extension + 'static,
{
    dispatch::run_transport(transport, extension).await
}

/// Subprocess host transport seam for worker integration tests. Not part of the production API.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    pub use crate::host::{HostApi, host_from_api, invoke_host};
}
