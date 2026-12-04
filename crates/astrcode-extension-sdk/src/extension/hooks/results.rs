//! Result enums returned by extension hook handlers.

pub use astrcode_core::hooks::{
    ContinueAfterStopResult, HookResult, MessagesRewrite, PostToolUseResult, PreCompactResult,
    PreToolUseAdmission, PreToolUseRequirement, PreToolUseResult, PreparedProviderContribution,
    PreparedProviderEffect, ProviderRequestChain, ProviderRequestEffect,
    ProviderRequestErrorEffect, ProviderResult, ToolInputTransformResult,
    UserMessageEnvelopeResult,
};
