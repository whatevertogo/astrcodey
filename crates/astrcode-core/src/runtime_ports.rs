//! Host integration interfaces injected into sessions by the composition root.
//!
//! These ports keep session execution independent of both the concrete extension
//! runner (`astrcode-extensions`) and the extension author SDK (`astrcode-extension-sdk`).

use std::{any::Any, sync::Arc};

use crate::{
    hooks::{
        ContinueAfterStopResult, LifecycleEvent, PostToolUseResult, PreCompactResult,
        PreToolUseAdmission, PromptContributions, ProviderContributionId, ProviderEvent,
        ProviderRequestChain, ProviderRequestEffect, ProviderRequestErrorEffect, ProviderResult,
        RuntimeContinueAfterStopContext, RuntimeLifecycleContext, RuntimePostCompactContext,
        RuntimePostToolUseContext, RuntimePreCompactContext, RuntimePreToolUseContext,
        RuntimePromptBuildContext, RuntimeProviderContext, RuntimeProviderRequestErrorContext,
        RuntimeProviderSettlementContext, RuntimeUserMessageEnvelopeContext,
        UserMessageEnvelopeResult,
    },
    tool::{SessionOperations, Tool},
};

/// Error surfaced across session runtime extension ports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimePortError {
    #[error("blocked by hook: {reason}")]
    Blocked { reason: String },
    #[error("Hook timed out after {0}ms")]
    Timeout(u64),
    #[error("operation cancelled")]
    Cancelled,
    #[error("extension error: {0}")]
    Internal(String),
}

impl RuntimePortError {
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

/// Opaque acknowledgements paired with one prepared provider request.
///
/// Session code may only carry this value from preparation to settlement. Handler identity stays
/// inside the pinned extension generation, so a hot reload cannot redirect an acknowledgement to
/// a replacement instance.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct ProviderRequestAcknowledgements {
    entries: Vec<ProviderRequestAcknowledgement>,
}

#[derive(Clone)]
struct ProviderRequestAcknowledgement {
    extension_id: String,
    handler: Arc<dyn Any + Send + Sync>,
    contribution_id: ProviderContributionId,
}

impl ProviderRequestAcknowledgements {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[doc(hidden)]
    pub fn push_runtime(
        &mut self,
        extension_id: String,
        handler: Arc<dyn Any + Send + Sync>,
        contribution_id: ProviderContributionId,
    ) {
        self.entries.push(ProviderRequestAcknowledgement {
            extension_id,
            handler,
            contribution_id,
        });
    }

    #[doc(hidden)]
    pub fn into_runtime_entries(
        self,
    ) -> impl Iterator<Item = (String, Arc<dyn Any + Send + Sync>, ProviderContributionId)> {
        self.entries
            .into_iter()
            .map(|entry| (entry.extension_id, entry.handler, entry.contribution_id))
    }
}

/// Aggregated request-local message effect and its opaque success acknowledgements.
#[doc(hidden)]
pub struct ProviderRequestPreparation {
    chain: ProviderRequestChain,
    acknowledgements: ProviderRequestAcknowledgements,
}

impl ProviderRequestPreparation {
    #[doc(hidden)]
    pub fn from_runtime(
        result: ProviderResult,
        acknowledgements: ProviderRequestAcknowledgements,
    ) -> Self {
        let mut chain = ProviderRequestChain::default();
        chain.fold_effect(ProviderRequestEffect::from(result));
        Self {
            chain,
            acknowledgements,
        }
    }

    #[doc(hidden)]
    pub fn from_chain(
        chain: ProviderRequestChain,
        acknowledgements: ProviderRequestAcknowledgements,
    ) -> Self {
        Self {
            chain,
            acknowledgements,
        }
    }

    pub fn without_acknowledgements(result: ProviderResult) -> Self {
        Self::from_runtime(result, ProviderRequestAcknowledgements::default())
    }

    pub fn into_chain_parts(self) -> (ProviderRequestChain, ProviderRequestAcknowledgements) {
        (self.chain, self.acknowledgements)
    }
}

/// Publication state shared by all runtime ports used to prepare one turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeSnapshotState {
    Stable(u64),
    Updating,
}

/// Reports whether the extension runtime can provide a coherent snapshot.
pub trait RuntimeSnapshotProvider: Send + Sync {
    fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
        RuntimeSnapshotState::Stable(0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolCatalogCompleteness {
    Complete,
    Partial,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCatalogDiagnostic {
    pub source: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ToolCatalogMode {
    /// Initial session prompts must not wait for external tool discovery.
    RegisteredOnly,
    WithDiscovery,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolCatalogScope {
    pub working_dir: String,
    pub mode: ToolCatalogMode,
}

#[derive(Clone)]
pub struct ToolCatalogSnapshot {
    pub revision: u64,
    pub tools: Vec<Arc<dyn Tool>>,
    pub completeness: ToolCatalogCompleteness,
    pub diagnostics: Vec<ToolCatalogDiagnostic>,
}

impl ToolCatalogSnapshot {
    pub fn complete(revision: u64, tools: Vec<Arc<dyn Tool>>) -> Self {
        Self {
            revision,
            tools,
            completeness: ToolCatalogCompleteness::Complete,
            diagnostics: Vec::new(),
        }
    }
}

/// Supplies the tool catalog visible to a session.
#[async_trait::async_trait]
pub trait ToolCatalogProvider: Send + Sync {
    fn revision(&self) -> u64 {
        0
    }

    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(self.revision(), Vec::new()))
    }
}

/// Supplies prompt fragments contributed by extensions.
#[async_trait::async_trait]
pub trait PromptContributor: Send + Sync {
    async fn collect_prompt_contributions(
        &self,
        _ctx: RuntimePromptBuildContext,
    ) -> Result<PromptContributions, RuntimePortError> {
        Ok(PromptContributions::default())
    }
}

/// Dispatches turn and session lifecycle hooks.
#[async_trait::async_trait]
pub trait TurnHooks: Send + Sync {
    async fn transform_tool_input(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<serde_json::Value, RuntimePortError> {
        Ok(ctx.tool_input().clone())
    }

    async fn emit_pre_tool_use(
        &self,
        _ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, RuntimePortError> {
        Ok(PreToolUseAdmission::Allow)
    }

    async fn emit_post_tool_use(
        &self,
        _ctx: RuntimePostToolUseContext,
    ) -> Result<PostToolUseResult, RuntimePortError> {
        Ok(PostToolUseResult::Allow)
    }

    async fn emit_provider(
        &self,
        _event: ProviderEvent,
        _ctx: RuntimeProviderContext,
    ) -> Result<ProviderResult, RuntimePortError> {
        Ok(ProviderResult::Allow)
    }

    async fn prepare_provider_request(
        &self,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderRequestPreparation, RuntimePortError> {
        self.emit_provider(ProviderEvent::BeforeRequest, ctx)
            .await
            .map(ProviderRequestPreparation::without_acknowledgements)
    }

    async fn emit_provider_request_error(
        &self,
        _ctx: RuntimeProviderRequestErrorContext,
    ) -> Result<ProviderRequestErrorEffect, RuntimePortError> {
        Ok(ProviderRequestErrorEffect::Fail)
    }

    async fn acknowledge_provider_request(
        &self,
        _ctx: RuntimeProviderSettlementContext,
        _acknowledgements: ProviderRequestAcknowledgements,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }

    async fn collect_pre_compact(
        &self,
        _ctx: RuntimePreCompactContext,
    ) -> Result<PreCompactResult, RuntimePortError> {
        Ok(PreCompactResult::Allow)
    }

    async fn notify_post_compact(
        &self,
        _ctx: RuntimePostCompactContext,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }

    async fn emit_continue_after_stop(
        &self,
        _ctx: RuntimeContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, RuntimePortError> {
        Ok(ContinueAfterStopResult::EndTurn)
    }

    async fn emit_user_message_envelope(
        &self,
        _ctx: RuntimeUserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, RuntimePortError> {
        Ok(UserMessageEnvelopeResult::Allow)
    }

    async fn emit_lifecycle(
        &self,
        _event: LifecycleEvent,
        _ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }
}

/// Immutable extension-runtime generation used by one turn or standalone operation.
#[derive(Clone)]
pub struct TurnExtensionView {
    generation: u64,
    tool_catalog: Arc<dyn ToolCatalogProvider>,
    prompt_contributor: Arc<dyn PromptContributor>,
    turn_hooks: Arc<dyn TurnHooks>,
}

impl TurnExtensionView {
    pub fn new(
        generation: u64,
        tool_catalog: Arc<dyn ToolCatalogProvider>,
        prompt_contributor: Arc<dyn PromptContributor>,
        turn_hooks: Arc<dyn TurnHooks>,
    ) -> Self {
        Self {
            generation,
            tool_catalog,
            prompt_contributor,
            turn_hooks,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn tool_catalog(&self) -> &dyn ToolCatalogProvider {
        self.tool_catalog.as_ref()
    }

    pub fn prompt_contributor(&self) -> &dyn PromptContributor {
        self.prompt_contributor.as_ref()
    }

    pub fn turn_hooks(&self) -> &dyn TurnHooks {
        self.turn_hooks.as_ref()
    }

    pub fn turn_hooks_arc(&self) -> Arc<dyn TurnHooks> {
        Arc::clone(&self.turn_hooks)
    }
}

/// Captures one immutable extension view without exposing the concrete runner.
pub trait TurnExtensionViewProvider: RuntimeSnapshotProvider + Send + Sync {
    fn turn_extension_view(&self) -> TurnExtensionView;
}

/// Provides late-bound session operations to tools without coupling Session
/// to a concrete server implementation.
pub trait SessionOperationsProvider: Send + Sync {
    fn session_ops(&self) -> Option<Arc<dyn SessionOperations>> {
        None
    }
}

/// Empty extension runtime for sessions that do not use extensions.
pub struct NoopRuntimePorts;

impl RuntimeSnapshotProvider for NoopRuntimePorts {}

#[async_trait::async_trait]
impl ToolCatalogProvider for NoopRuntimePorts {}

#[async_trait::async_trait]
impl PromptContributor for NoopRuntimePorts {}

#[async_trait::async_trait]
impl TurnHooks for NoopRuntimePorts {}

impl TurnExtensionViewProvider for NoopRuntimePorts {
    fn turn_extension_view(&self) -> TurnExtensionView {
        let noop = Arc::new(Self);
        TurnExtensionView::new(0, noop.clone(), noop.clone(), noop)
    }
}

impl SessionOperationsProvider for NoopRuntimePorts {}
