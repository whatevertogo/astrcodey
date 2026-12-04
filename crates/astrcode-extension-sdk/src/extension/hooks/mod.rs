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
    PromptBuildPayload, ProviderContext, ProviderPayload, ProviderRequestErrorContext,
    ProviderRequestErrorPayload, ProviderSettlementContext, ProviderSettlementPayload,
    ToolDiscoveryContext, UserMessageEnvelopeContext, UserMessageEnvelopePayload,
};
pub use handlers::{
    BeforeProviderRequestHandler, CommandDiscovery, CommandDiscoveryHandler, CommandHandler,
    ContinueAfterStopHandler, DiscoveredCommand, DiscoveredTool, LifecycleHandler,
    PostCompactHandler, PostToolUseHandler, PreCompactHandler, PreToolUseHandler,
    PromptBuildHandler, ProviderContributionHandler, ProviderHandler, ProviderRequestErrorHandler,
    ToolDiscovery, ToolDiscoveryHandler, ToolHandler, ToolInputTransformHandler,
    UserMessageEnvelopeHandler,
};
pub use results::{
    ContinueAfterStopResult, HookResult, MessagesRewrite, PostToolUseResult, PreCompactResult,
    PreToolUseAdmission, PreToolUseRequirement, PreToolUseResult, PreparedProviderContribution,
    PreparedProviderEffect, ProviderRequestChain, ProviderRequestEffect,
    ProviderRequestErrorEffect, ProviderResult, ToolInputTransformResult,
    UserMessageEnvelopeResult,
};
pub use types::{
    CompactContributions, CompactEvent, CompactRetainedContext, ContinueAfterStopLimit,
    ContinueAfterStopOptions, ContinueAfterStopRegistration, ExchangeSummary, ExtensionError,
    HookMode, LlmErrorSummary, PromptContributions, ProviderContributionId, ProviderEvent,
    ProviderRequestErrorOptions, ProviderRequestErrorRegistration, ProviderRequestId,
    StatusItemUpdatePayload, ToolHookRegistration, ToolHookTarget, ToolUseRegistration,
    UserMessageEnvelopeRegistration,
};
