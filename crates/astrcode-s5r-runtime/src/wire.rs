//! S5R subprocess wire framing, handshake declarations, effects, and protocol messages.

pub mod effects;
pub mod frame;
pub mod manifest;
pub mod protocol;
#[cfg(feature = "ws")]
pub mod ws;

pub use astrcode_extension_sdk::wire::WireErrorCode;
pub use effects::{
    HandlerEffect, HandlerResult, ProviderContributionData, ProviderContributionEffect, ToolOutcome,
};
pub use frame::{
    BufferedFrameTransport, FrameTransport, ProcessStdioTransport, StdioFrameTransport,
};
pub use manifest::{
    CompactEvent, ContinueAfterStopLimit, HookMode, InitializeManifest, LifecycleEvent,
};
pub use protocol::{
    ConfigUpdateRequest, ConfigUpdateResponse, ConfigViewRequest, ConfigViewResponse, ErrorPayload,
    FeatureName, HandlerId, HandlerInvokeRequest, HandlerKind, ModelStreamEvent, PeerInfo,
};
#[cfg(feature = "ws")]
pub use ws::{
    ClientWsTransport, S5R_WS_SUBPROTOCOL, ServerWsTransport, WebSocketFrameTransport,
    WsAcceptConfig, WsClientConfig, WsTransportError, accept_ws, connect_ws,
};
