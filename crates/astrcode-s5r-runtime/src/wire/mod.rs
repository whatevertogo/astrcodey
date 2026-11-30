//! S5R subprocess wire framing, handshake declarations, effects, and protocol messages.

pub mod effects;
pub mod frame;
pub mod manifest;
pub mod protocol;

pub use astrcode_extension_sdk::wire::WireErrorCode;
pub use effects::{
    CallContinuation, HandlerEffect, HandlerResult, ProviderContributionData,
    ProviderContributionEffect, ToolOutcome,
};
pub use frame::{FrameTransport, ProcessStdioTransport, StdioFrameTransport};
pub use manifest::{
    CompactEvent, ContinueAfterStopLimit, HookMode, InitializeManifest, LifecycleEvent,
};
pub use protocol::{
    ActivateMsg, ActivateOutput, ErrorPayload, FeatureName, HandlerId, HandlerInvokeRequest,
    HandlerKind, InitializeMsg, InitializeOutput, ModelStreamEvent, PeerInfo, WireMessage,
};
