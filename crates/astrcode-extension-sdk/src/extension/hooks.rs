//! Extension hook types: contexts, handlers, results, commands, and registration structs.

mod commands;
mod contexts;
mod handlers;
mod results;
mod types;

pub use commands::{
    CommandAvailability, CommandCompletionItem, CommandCompletions, ExtensionCommandResult,
    SlashCommand,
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
    AfterProviderResponseHandler, BeforeProviderRequestHandler, CommandDiscovery,
    CommandDiscoveryHandler, CommandHandler, ContinueAfterStopHandler, DiscoveredCommand,
    DiscoveredTool, LifecycleHandler, PostCompactHandler, PostToolUseHandler, PreCompactHandler,
    PreToolUseHandler, PromptBuildHandler, ProviderContributionHandler,
    ProviderRequestErrorHandler, ToolDiscovery, ToolDiscoveryHandler, ToolHandler,
    ToolInputTransformHandler, UserMessageEnvelopeHandler,
};
pub use results::{
    ContinueAfterStopResult, HookResult, MessagesRewrite, PostToolUseResult, PreCompactResult,
    PreToolUseAdmission, PreToolUseRequirement, PreToolUseResult, PreparedProviderContribution,
    PreparedProviderEffect, ProviderRequestChain, ProviderRequestEffect,
    ProviderRequestErrorEffect, ToolInputTransformResult, UserMessageEnvelopeResult,
};
pub use types::{
    CompactContributions, CompactEvent, CompactRetainedContext, ContinueAfterStopLimit,
    ContinueAfterStopOptions, ContinueAfterStopRegistration, ExchangeSummary, ExtensionError,
    HookMode, LlmErrorSummary, PromptCacheTier, PromptContributions, PromptSection,
    PromptSectionMerge, ProviderContributionId, ProviderRequestErrorOptions,
    ProviderRequestErrorRegistration, ProviderRequestId, ToolHookRegistration, ToolHookTarget,
    ToolUseRegistration, UserMessageEnvelopeRegistration, prompt_anchors,
};
