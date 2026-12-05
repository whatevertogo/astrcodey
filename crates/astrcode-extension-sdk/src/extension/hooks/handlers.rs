//! Handler traits implemented by extension authors.

use std::sync::Arc;

use super::{
    commands::{CommandCompletions, ExtensionCommandResult, SlashCommand},
    contexts::{
        CommandCompletionContext, CommandContext, CommandDiscoveryContext,
        ContinueAfterStopContext, LifecycleContext, PostCompactContext, PostToolUseContext,
        PreCompactContext, PreToolUseContext, PromptBuildContext, ProviderContext,
        ProviderRequestErrorContext, ProviderSettlementContext, ToolDiscoveryContext,
        UserMessageEnvelopeContext,
    },
    results::{
        ContinueAfterStopResult, HookResult, PostToolUseResult, PreCompactResult, PreToolUseResult,
        PreparedProviderContribution, ProviderRequestEffect, ProviderRequestErrorEffect,
        ToolInputTransformResult, UserMessageEnvelopeResult,
    },
    types::ExtensionError,
};
use crate::{
    extension::{ToolContext, ToolPlanContext},
    tool::{
        ToolDefinition, ToolExecutionPolicy, ToolExecutionResult, ToolPlan, ToolPromptMetadata,
    },
};

/// Tool input transform handler.
#[async_trait::async_trait]
pub trait ToolInputTransformHandler: Send + Sync {
    async fn transform(
        &self,
        ctx: PreToolUseContext,
    ) -> Result<ToolInputTransformResult, ExtensionError>;
}

/// PreToolUse admission handler.
#[async_trait::async_trait]
pub trait PreToolUseHandler: Send + Sync {
    async fn handle(&self, ctx: PreToolUseContext) -> Result<PreToolUseResult, ExtensionError>;
}

/// PostToolUse hook handler.
#[async_trait::async_trait]
pub trait PostToolUseHandler: Send + Sync {
    async fn handle(&self, ctx: PostToolUseContext) -> Result<PostToolUseResult, ExtensionError>;
}

/// Request-local rewrite handler invoked on `BeforeProviderRequest`.
#[async_trait::async_trait]
pub trait BeforeProviderRequestHandler: Send + Sync {
    async fn handle(&self, ctx: ProviderContext) -> Result<ProviderRequestEffect, ExtensionError>;
}

/// Advisory response observer invoked on `AfterProviderResponse`.
#[async_trait::async_trait]
pub trait AfterProviderResponseHandler: Send + Sync {
    async fn handle(&self, ctx: ProviderContext) -> Result<(), ExtensionError>;
}

/// Recovery handler invoked when starting a provider stream fails pre-stream.
#[async_trait::async_trait]
pub trait ProviderRequestErrorHandler: Send + Sync {
    async fn handle(
        &self,
        ctx: ProviderRequestErrorContext,
    ) -> Result<ProviderRequestErrorEffect, ExtensionError>;
}

/// Stateful request-local contribution with an explicit prepare/acknowledge lifecycle.
#[async_trait::async_trait]
pub trait ProviderContributionHandler: Send + Sync {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError>;

    /// Acknowledge one exact pending contribution after its provider cycle is durably committed.
    async fn acknowledge(&self, ctx: ProviderSettlementContext) -> Result<(), ExtensionError>;
}

/// PromptBuild hook handler.
#[async_trait::async_trait]
pub trait PromptBuildHandler: Send + Sync {
    async fn handle(
        &self,
        ctx: PromptBuildContext,
    ) -> Result<super::types::PromptContributions, ExtensionError>;
}

/// Collects instructions and extension-owned context before compacting.
#[async_trait::async_trait]
pub trait PreCompactHandler: Send + Sync {
    async fn handle(&self, ctx: PreCompactContext) -> Result<PreCompactResult, ExtensionError>;
}

/// Receives a notification after the transcript rewrite is durably committed.
#[async_trait::async_trait]
pub trait PostCompactHandler: Send + Sync {
    async fn handle(&self, ctx: PostCompactContext) -> Result<(), ExtensionError>;
}

/// Generic lifecycle hook handler.
#[async_trait::async_trait]
pub trait LifecycleHandler: Send + Sync {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError>;
}

/// Continuation decision hook after the LLM returns plain text.
#[async_trait::async_trait]
pub trait ContinueAfterStopHandler: Send + Sync {
    async fn handle(
        &self,
        ctx: ContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, ExtensionError>;
}

/// User message envelope transform hook.
#[async_trait::async_trait]
pub trait UserMessageEnvelopeHandler: Send + Sync {
    async fn handle(
        &self,
        ctx: UserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, ExtensionError>;
}

/// Tool execution handler.
#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync {
    /// Interpret the final tool arguments into the resources required by execution.
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError>;

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError>;
}

/// Command execution handler.
#[async_trait::async_trait]
pub trait CommandHandler: Send + Sync {
    async fn execute(&self, ctx: CommandContext) -> Result<ExtensionCommandResult, ExtensionError>;

    async fn complete(
        &self,
        _ctx: CommandCompletionContext,
    ) -> Result<CommandCompletions, ExtensionError> {
        Ok(CommandCompletions::default())
    }

    /// Whether this handler implements argument completion.
    ///
    /// The registrar uses this to reject declarations that advertise completion while retaining
    /// the default no-op implementation above.
    fn supports_argument_completions(&self) -> bool {
        false
    }
}

/// Dynamic tool discovery handler.
#[async_trait::async_trait]
pub trait ToolDiscoveryHandler: Send + Sync {
    async fn discover(&self, ctx: ToolDiscoveryContext) -> Result<ToolDiscovery, ExtensionError>;
}

/// Dynamic command discovery handler.
#[async_trait::async_trait]
pub trait CommandDiscoveryHandler: Send + Sync {
    async fn discover(
        &self,
        ctx: CommandDiscoveryContext,
    ) -> Result<CommandDiscovery, ExtensionError>;
}

/// Tool contributed by dynamic discovery.
#[derive(Clone)]
pub struct DiscoveredTool {
    definition: ToolDefinition,
    execution_policy: ToolExecutionPolicy,
    handler: Arc<dyn ToolHandler>,
    prompt_metadata: Option<ToolPromptMetadata>,
}

impl DiscoveredTool {
    pub fn new(definition: ToolDefinition, handler: Arc<dyn ToolHandler>) -> Self {
        Self {
            definition,
            execution_policy: ToolExecutionPolicy::default(),
            handler,
            prompt_metadata: None,
        }
    }

    pub fn prompt_metadata(mut self, metadata: ToolPromptMetadata) -> Self {
        self.prompt_metadata = Some(metadata);
        self
    }

    pub fn with_execution_policy(mut self, execution_policy: ToolExecutionPolicy) -> Self {
        self.execution_policy = execution_policy;
        self
    }

    pub fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    pub fn handler(&self) -> &Arc<dyn ToolHandler> {
        &self.handler
    }

    pub fn execution_policy(&self) -> ToolExecutionPolicy {
        self.execution_policy
    }

    pub fn prompt(&self) -> Option<&ToolPromptMetadata> {
        self.prompt_metadata.as_ref()
    }

    pub fn into_parts(
        self,
    ) -> (
        ToolDefinition,
        ToolExecutionPolicy,
        Arc<dyn ToolHandler>,
        Option<ToolPromptMetadata>,
    ) {
        (
            self.definition,
            self.execution_policy,
            self.handler,
            self.prompt_metadata,
        )
    }
}

/// Complete result of one dynamic tool discovery pass.
#[derive(Clone, Default)]
pub struct ToolDiscovery {
    tools: Vec<DiscoveredTool>,
}

impl ToolDiscovery {
    pub fn new(tools: Vec<DiscoveredTool>) -> Self {
        Self { tools }
    }

    pub fn tools(&self) -> &[DiscoveredTool] {
        &self.tools
    }

    pub fn into_tools(self) -> Vec<DiscoveredTool> {
        self.tools
    }
}

impl From<Vec<DiscoveredTool>> for ToolDiscovery {
    fn from(tools: Vec<DiscoveredTool>) -> Self {
        Self::new(tools)
    }
}

/// Command and handler contributed atomically by dynamic discovery.
#[derive(Clone)]
pub struct DiscoveredCommand {
    command: SlashCommand,
    handler: Arc<dyn CommandHandler>,
}

impl DiscoveredCommand {
    pub fn new(command: SlashCommand, handler: Arc<dyn CommandHandler>) -> Self {
        Self { command, handler }
    }

    pub fn command(&self) -> &SlashCommand {
        &self.command
    }

    pub fn handler(&self) -> &Arc<dyn CommandHandler> {
        &self.handler
    }

    pub fn into_parts(self) -> (SlashCommand, Arc<dyn CommandHandler>) {
        (self.command, self.handler)
    }
}

/// Complete result of one dynamic command discovery pass.
#[derive(Clone, Default)]
pub struct CommandDiscovery {
    commands: Vec<DiscoveredCommand>,
}

impl CommandDiscovery {
    pub fn new(commands: Vec<DiscoveredCommand>) -> Self {
        Self { commands }
    }

    pub fn commands(&self) -> &[DiscoveredCommand] {
        &self.commands
    }

    pub fn into_commands(self) -> Vec<DiscoveredCommand> {
        self.commands
    }
}

impl From<Vec<DiscoveredCommand>> for CommandDiscovery {
    fn from(commands: Vec<DiscoveredCommand>) -> Self {
        Self::new(commands)
    }
}
