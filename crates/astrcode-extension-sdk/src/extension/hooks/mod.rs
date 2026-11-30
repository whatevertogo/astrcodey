//! Extension hook types: contexts, handlers, results, commands, and registration structs.

mod commands;
mod contexts;
mod handlers;
mod results;
mod types;

pub use commands::{
    CommandAvailability, CommandCompletionItem, CommandCompletions, CommandExecution,
    ExtensionCommandResult, SessionCommandKind, SlashCommand,
};
pub use contexts::{
    CommandCompletionContext, CommandContext, CommandDiscoveryContext, ContinueAfterStopContext,
    ContinueAfterStopPayload, HookContext, LifecycleContext, LifecyclePayload, PostCompactContext,
    PostCompactPayload, PostToolUseContext, PostToolUsePayload, PreCompactContext,
    PreCompactPayload, PreToolUseContext, PreToolUsePayload, PromptBuildContext,
    PromptBuildPayload, ProviderContext, ProviderPayload, ProviderSettlementContext,
    ProviderSettlementPayload, ToolDiscoveryContext, UserMessageEnvelopeContext,
    UserMessageEnvelopePayload,
};
pub use handlers::{
    CommandDiscovery, CommandDiscoveryHandler, CommandHandler, ContinueAfterStopHandler,
    DiscoveredCommand, DiscoveredTool, LifecycleHandler, PostCompactHandler, PostToolUseHandler,
    PreCompactHandler, PreToolUseHandler, PromptBuildHandler, ProviderContributionHandler,
    ProviderHandler, ToolDiscovery, ToolDiscoveryHandler, ToolHandler, ToolInputTransformHandler,
    UserMessageEnvelopeHandler,
};
pub use results::{
    ContinueAfterStopResult, HookResult, PostToolUseResult, PreCompactResult, PreToolUseAdmission,
    PreToolUseRequirement, PreToolUseResult, PreparedProviderContribution, PreparedProviderEffect,
    ProviderResult, ToolInputTransformResult, UserMessageEnvelopeResult,
};
pub use types::{
    CompactContributions, CompactEvent, CompactRetainedContext, ContinueAfterStopLimit,
    ContinueAfterStopOptions, ContinueAfterStopRegistration, ExchangeSummary, ExtensionError,
    HookMode, PromptContributions, ProviderContributionId, ProviderEvent, ProviderRequestId,
    StatusItemUpdatePayload, ToolHookRegistration, ToolHookTarget, ToolUseRegistration,
    UserMessageEnvelopeRegistration,
};
