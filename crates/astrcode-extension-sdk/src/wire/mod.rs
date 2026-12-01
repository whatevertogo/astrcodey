//! Versioned wire contract shared by AstrCode extension hosts and workers.
//!
//! Subprocess framing and S5R peer handshake messages live in `astrcode-s5r-runtime`; this module
//! keeps the host-operation, capability, error, and stream contracts consumed by the authoring SDK.

pub mod capability;
pub mod command;
pub mod custom_event;
pub mod error;
pub mod extension_http;
pub mod host;
pub mod operation;
pub mod protocol;
pub mod service;
pub mod session;
pub mod session_inspect;
pub mod stream;
pub mod workbench;

pub use astrcode_core::{
    hooks::{CompactEvent, ContinueAfterStopLimit, HookMode, LifecycleEvent},
    transport::TransportFeature,
};
pub use capability::ExtensionCapability;
pub use command::{
    CommandAvailability, CommandExecution, SessionCommandKind, SlashCommand,
    normalize_slash_command_name,
};
pub use custom_event::{
    CustomEventDeclaration, CustomEventDelivery, CustomEventSourceFilter, CustomEventSubscription,
};
pub use error::WireErrorCode;
pub use operation::{
    HOST_OPERATION_SPECS, HostBackendRequirement, HostContextRequirement, HostOp, HostOperation,
    HostOperationGroup, HostOperationSpec, operations,
};
pub use protocol::ErrorPayload;
pub use stream::TerminalStream;
pub use workbench::{
    MAX_WORKBENCH_ASSET_BYTES, WorkbenchAsset, WorkbenchView, WorkbenchViewSurface,
    validate_workbench_asset, validate_workbench_view,
};
