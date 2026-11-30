//! Result enums returned by extension hook handlers.

pub use astrcode_core::hooks::{
    ContinueAfterStopResult, HookResult, PostToolUseResult, PreCompactResult, PreToolUseAdmission,
    PreToolUseRequirement, PreToolUseResult, PreparedProviderContribution, PreparedProviderEffect,
    ProviderResult, ToolInputTransformResult, UserMessageEnvelopeResult,
};
