//! Host-constructed contexts for extension hook handlers.

use std::{
    ops::Deref,
    path::{Path, PathBuf},
};

use astrcode_core::types::SessionId;
pub use astrcode_core::hooks::{
    ContinueAfterStopPayload, HookInput, LifecyclePayload, PostCompactPayload, PostToolUsePayload,
    PreCompactPayload, PreToolUsePayload, PromptBuildPayload, ProviderPayload,
    ProviderSettlementPayload, RuntimeContinueAfterStopContext, RuntimeHookCallContext,
    RuntimeLifecycleContext, RuntimePostCompactContext, RuntimePostToolUseContext,
    RuntimePreCompactContext, RuntimePreToolUseContext, RuntimePromptBuildContext,
    RuntimeProviderContext, RuntimeProviderSettlementContext, RuntimeUserMessageEnvelopeContext,
    UserMessageEnvelopePayload,
};

use crate::{
    config::ModelSelection,
    extension::{ExtensionCall, ExtensionCallContext, SessionCallContext, WorkspaceCallContext},
};

/// Per-extension immutable view of one hook call.
///
/// `P` is the hook-specific payload; its inherent getters are reachable directly on the
/// context through `Deref`, so handler code reads `ctx.tool_name()` regardless of which hook
/// it implements. Contexts are attributed by the host — extension code cannot construct them.
#[derive(Clone)]
pub struct HookContext<P> {
    call: SessionCallContext,
    working_dir: PathBuf,
    model: ModelSelection,
    payload: P,
}

impl<P> HookContext<P> {
    /// Attributes a per-extension view of the dispatcher input at its current state.
    pub(crate) fn from_runtime(call: ExtensionCallContext, input: &HookInput<P>) -> Self
    where
        P: Clone,
    {
        let runtime_call = input.call();
        Self {
            call: SessionCallContext::from_runtime(
                call,
                runtime_call.session_id().clone(),
                runtime_call.turn_id().map(str::to_owned),
            ),
            working_dir: runtime_call.working_dir().to_path_buf(),
            model: runtime_call.model().clone(),
            payload: input.payload().clone(),
        }
    }

    pub fn model(&self) -> &ModelSelection {
        &self.model
    }

    pub fn session_id(&self) -> &SessionId {
        self.call.session_id()
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.call.turn_id()
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }
}

impl<P> Deref for HookContext<P> {
    type Target = P;

    fn deref(&self) -> &P {
        &self.payload
    }
}

impl<P> ExtensionCall for HookContext<P> {
    fn call(&self) -> &ExtensionCallContext {
        self.call.call()
    }
}

impl<P: std::fmt::Debug> std::fmt::Debug for HookContext<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HookContext")
            .field("extension_id", &self.call.extension_id())
            .field("session_id", &self.call.session_id())
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

/// Context for the extension decision hook after the LLM ends naturally.
pub type ContinueAfterStopContext = HookContext<ContinueAfterStopPayload>;

/// Context for the extension transform applied before a user message is written to the
/// transcript.
pub type UserMessageEnvelopeContext = HookContext<UserMessageEnvelopePayload>;

/// PreToolUse hook context.
pub type PreToolUseContext = HookContext<PreToolUsePayload>;

/// PostToolUse hook context.
pub type PostToolUseContext = HookContext<PostToolUsePayload>;

/// Provider hook context.
pub type ProviderContext = HookContext<ProviderPayload>;

/// Extension-attributed acknowledgement delivered after the provider request and its assistant
/// durable facts have committed.
pub type ProviderSettlementContext = HookContext<ProviderSettlementPayload>;

/// PromptBuild hook context.
///
/// The first build happens before `SessionStarted` is persisted. Handlers should rely only on
/// this context and their own extension state, and must not assume `session_id` is already
/// queryable through the session-history host API.
pub type PromptBuildContext = HookContext<PromptBuildPayload>;

pub type PreCompactContext = HookContext<PreCompactPayload>;

pub type PostCompactContext = HookContext<PostCompactPayload>;

/// Generic lifecycle hook context.
pub type LifecycleContext = HookContext<LifecyclePayload>;

/// Host-attributed context for one workspace-scoped tool discovery pass.
#[derive(Clone)]
pub struct ToolDiscoveryContext {
    call: WorkspaceCallContext,
    generation: u64,
}

impl ToolDiscoveryContext {
    pub(crate) fn from_runtime(
        call: ExtensionCallContext,
        working_dir: impl Into<PathBuf>,
        generation: u64,
    ) -> Self {
        Self {
            call: WorkspaceCallContext::from_runtime(call, working_dir),
            generation,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn working_dir(&self) -> &Path {
        self.call.working_dir()
    }
}

impl ExtensionCall for ToolDiscoveryContext {
    fn call(&self) -> &ExtensionCallContext {
        self.call.call()
    }
}

impl std::fmt::Debug for ToolDiscoveryContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolDiscoveryContext")
            .field("call", &self.call)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Host-attributed context for one workspace-scoped command discovery pass.
#[derive(Clone)]
pub struct CommandDiscoveryContext {
    call: WorkspaceCallContext,
    generation: u64,
}

impl CommandDiscoveryContext {
    pub(crate) fn from_runtime(
        call: ExtensionCallContext,
        working_dir: impl Into<PathBuf>,
        generation: u64,
    ) -> Self {
        Self {
            call: WorkspaceCallContext::from_runtime(call, working_dir),
            generation,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn working_dir(&self) -> &Path {
        self.call.working_dir()
    }
}

impl ExtensionCall for CommandDiscoveryContext {
    fn call(&self) -> &ExtensionCallContext {
        self.call.call()
    }
}

impl std::fmt::Debug for CommandDiscoveryContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandDiscoveryContext")
            .field("call", &self.call)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Context for executing one extension slash command.
///
/// Values are attributed and constructed by the host. Extension code reads them through
/// accessors so the runtime can extend this context without breaking author implementations.
#[derive(Clone)]
pub struct CommandContext {
    call: SessionCallContext,
    working_dir: PathBuf,
    model: ModelSelection,
    command_name: String,
    argument: String,
}

impl CommandContext {
    pub(crate) fn from_runtime(
        call: SessionCallContext,
        working_dir: PathBuf,
        model: ModelSelection,
        command_name: impl Into<String>,
        argument: impl Into<String>,
    ) -> Self {
        Self {
            call,
            working_dir,
            model,
            command_name: command_name.into(),
            argument: argument.into(),
        }
    }

    pub fn model(&self) -> &ModelSelection {
        &self.model
    }

    pub fn command_name(&self) -> &str {
        &self.command_name
    }

    pub fn argument(&self) -> &str {
        &self.argument
    }

    pub fn session_id(&self) -> &SessionId {
        self.call.session_id()
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.call.turn_id()
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }
}

impl ExtensionCall for CommandContext {
    fn call(&self) -> &ExtensionCallContext {
        self.call.call()
    }
}

/// Context for completing the argument of one extension slash command.
#[derive(Clone)]
pub struct CommandCompletionContext {
    call: SessionCallContext,
    working_dir: PathBuf,
    model: ModelSelection,
    command_name: String,
    argument: String,
    cursor: usize,
}

impl CommandCompletionContext {
    pub(crate) fn for_runtime(command: CommandContext, cursor: usize) -> Self {
        Self {
            call: command.call,
            working_dir: command.working_dir,
            model: command.model,
            command_name: command.command_name,
            argument: command.argument,
            cursor,
        }
    }

    pub fn model(&self) -> &ModelSelection {
        &self.model
    }

    pub fn command_name(&self) -> &str {
        &self.command_name
    }

    pub fn argument(&self) -> &str {
        &self.argument
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn session_id(&self) -> &SessionId {
        self.call.session_id()
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.call.turn_id()
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }
}

impl ExtensionCall for CommandCompletionContext {
    fn call(&self) -> &ExtensionCallContext {
        self.call.call()
    }
}

impl std::fmt::Debug for CommandContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandContext")
            .field("call", &self.call)
            .field("model", &self.model)
            .field("command_name", &self.command_name)
            .field("argument", &self.argument)
            .finish()
    }
}

impl std::fmt::Debug for CommandCompletionContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandCompletionContext")
            .field("call", &self.call)
            .field("model", &self.model)
            .field("command_name", &self.command_name)
            .field("argument", &self.argument)
            .field("cursor", &self.cursor)
            .finish()
    }
}
