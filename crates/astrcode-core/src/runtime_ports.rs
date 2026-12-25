//! Host integration ports wired by the composition root.
//!
//! These traits keep session execution independent of the concrete extension runner
//! (`astrcode-extensions`) and author SDK (`astrcode-extension-sdk`), and let the
//! extension host router persist global sandbox settings without coupling to
//! `astrcode-runtime::ConfigManager`.

use std::{
    any::Any,
    fmt,
    sync::{Arc, LazyLock},
};

use crate::{
    hooks::{
        ContinueAfterStopResult, LifecycleEvent, PostToolUseResult, PreCompactResult,
        PreToolUseAdmission, PromptContributions, ProviderContributionId, ProviderRequestChain,
        ProviderRequestEffect, ProviderRequestErrorEffect, RuntimeContinueAfterStopContext,
        RuntimeLifecycleContext, RuntimePostCompactContext, RuntimePostToolUseContext,
        RuntimePreCompactContext, RuntimePreToolUseContext, RuntimePromptBuildContext,
        RuntimeProviderContext, RuntimeProviderRequestErrorContext,
        RuntimeProviderSettlementContext, RuntimeUserMessageEnvelopeContext,
        UserMessageEnvelopeResult,
    },
    permission::ApprovalMode,
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode, SandboxPolicyOverride},
    tool::{SessionOperations, Tool},
};

// ─── Errors & Provider Settlement ────────────────────────────────────────

/// Error surfaced across session runtime extension ports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimePortError {
    #[error("blocked by hook: {reason}")]
    Blocked { reason: String },
    #[error("hook timed out after {0}ms")]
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

/// Opaque, one-shot acknowledgements paired with one prepared provider request.
///
/// Session code may only carry this value from preparation to settlement. Handler identity stays
/// inside the pinned extension generation, so a hot reload cannot redirect an acknowledgement to
/// a replacement instance.
#[derive(Default)]
pub struct ProviderRequestAcknowledgements {
    entries: Vec<ProviderRequestAcknowledgement>,
}

struct ProviderRequestAcknowledgement {
    extension_id: String,
    handler: Box<dyn Any + Send + Sync>,
    contribution_id: ProviderContributionId,
}

impl fmt::Debug for ProviderRequestAcknowledgements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRequestAcknowledgements")
            .field("entries_len", &self.entries.len())
            .finish()
    }
}

impl ProviderRequestAcknowledgements {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[doc(hidden)]
    pub fn push_runtime(
        &mut self,
        extension_id: String,
        handler: Box<dyn Any + Send + Sync>,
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
    ) -> impl Iterator<Item = (String, Box<dyn Any + Send + Sync>, ProviderContributionId)> {
        self.entries
            .into_iter()
            .map(|entry| (entry.extension_id, entry.handler, entry.contribution_id))
    }
}

/// Aggregated request-local message effect and its opaque success acknowledgements.
#[derive(Debug, Default)]
pub struct ProviderRequestPreparation {
    chain: ProviderRequestChain,
    acknowledgements: ProviderRequestAcknowledgements,
}

impl ProviderRequestPreparation {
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

    pub fn from_effect(effect: ProviderRequestEffect) -> Self {
        let mut chain = ProviderRequestChain::default();
        chain.fold_effect(effect);
        Self::from_chain(chain, ProviderRequestAcknowledgements::default())
    }

    pub fn into_chain_parts(self) -> (ProviderRequestChain, ProviderRequestAcknowledgements) {
        (self.chain, self.acknowledgements)
    }
}

// ─── Snapshot & Tool Catalog ─────────────────────────────────────────────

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

impl fmt::Debug for ToolCatalogSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCatalogSnapshot")
            .field("revision", &self.revision)
            .field("tools_len", &self.tools.len())
            .field("completeness", &self.completeness)
            .field("diagnostics", &self.diagnostics)
            .finish()
    }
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

// ─── Prompt & Turn Hooks ─────────────────────────────────────────────────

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
///
/// Hot paths that require expensive payload cloning expose a paired `has_*_hooks`
/// probe; probes default to `true` so partial test doubles remain fail-safe.
#[async_trait::async_trait]
pub trait TurnHooks: Send + Sync {
    // ── Tool pipeline ──

    /// 供调用方在无匹配 `ToolInputTransform` 钩子时跳过上下文克隆。
    fn has_tool_input_transform_hooks(&self, _tool_name: &str) -> bool {
        true
    }

    async fn transform_tool_input(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<serde_json::Value, RuntimePortError> {
        Ok(ctx.into_payload().into_tool_input())
    }

    /// 供调用方在无匹配 `PreToolUse` 钩子时跳过输入与资源计划克隆。
    fn has_pre_tool_use_hooks(&self, _tool_name: &str) -> bool {
        true
    }

    async fn emit_pre_tool_use(
        &self,
        _ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, RuntimePortError> {
        Ok(PreToolUseAdmission::Allow)
    }

    /// 供调用方在无匹配 `PostToolUse` 钩子时跳过大载荷 `ToolResult` 克隆。
    fn has_post_tool_use_hooks(&self, _tool_name: &str) -> bool {
        true
    }

    async fn emit_post_tool_use(
        &self,
        _ctx: RuntimePostToolUseContext,
    ) -> Result<PostToolUseResult, RuntimePortError> {
        Ok(PostToolUseResult::Allow)
    }

    // ── Provider lifecycle ──

    /// 供调用方在无 `BeforeProviderRequest` 或 provider contribution
    /// 钩子时跳过消息表与候选模型构建。
    fn has_before_provider_request_hooks(&self) -> bool {
        true
    }

    async fn prepare_provider_request(
        &self,
        _ctx: RuntimeProviderContext,
    ) -> Result<ProviderRequestPreparation, RuntimePortError> {
        Ok(ProviderRequestPreparation::default())
    }

    /// 供调用方在无 `AfterProviderResponse` 钩子时跳过响应消息拼接与归一化。
    fn has_after_provider_response_hooks(&self) -> bool {
        true
    }

    async fn notify_after_provider_response(
        &self,
        _ctx: RuntimeProviderContext,
    ) -> Result<(), RuntimePortError> {
        Ok(())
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

    // ── Compaction ──

    /// 供调用方在无 `PreCompact` 钩子时跳过整段历史消息深拷贝。
    fn has_pre_compact_hooks(&self) -> bool {
        true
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

    // ── Turn control & lifecycle ──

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

// ─── Extension View & Session Host Ports ─────────────────────────────────

/// Immutable extension-runtime generation used by one turn or standalone operation.
#[derive(Clone)]
pub struct TurnExtensionView {
    generation: u64,
    tool_catalog: Arc<dyn ToolCatalogProvider>,
    prompt_contributor: Arc<dyn PromptContributor>,
    turn_hooks: Arc<dyn TurnHooks>,
}

impl fmt::Debug for TurnExtensionView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnExtensionView")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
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
pub trait TurnExtensionViewProvider: RuntimeSnapshotProvider {
    fn turn_extension_view(&self) -> TurnExtensionView;
}

/// Provides late-bound session operations to tools without coupling Session
/// to a concrete server implementation.
pub trait SessionOperationsProvider: Send + Sync {
    fn session_ops(&self) -> Option<Arc<dyn SessionOperations>> {
        None
    }
}

/// Supplies per-session sandbox policy overrides without coupling `astrcode-session`
/// to `astrcode-extensions`.
pub trait SessionSandboxProvider: Send + Sync {
    fn sandbox_override(&self, _session_id: &str) -> Option<SandboxPolicyOverride> {
        None
    }
}

// ─── Host Sandbox Config Port ────────────────────────────────────────────

/// Snapshot of persisted host global sandbox and approval settings exposed to authorized
/// `SandboxControl` extensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSandboxConfigSnapshot {
    pub approval_mode: ApprovalMode,
    pub mode: SandboxMode,
    pub network: NetworkPolicy,
    pub escalation: EscalationPolicy,
    pub writable_roots: Vec<String>,
    pub protected_subpaths: Vec<String>,
    pub denied_read_paths: Vec<String>,
    pub fail_closed: bool,
}

/// Partial patch applied atomically to host `config.toml` `[sandbox]` and `runtime.approvalMode`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostSandboxConfigUpdate {
    pub approval_mode: Option<ApprovalMode>,
    pub mode: Option<SandboxMode>,
    pub network: Option<NetworkPolicy>,
    pub escalation: Option<EscalationPolicy>,
    pub writable_roots: Option<Vec<String>>,
    pub protected_subpaths: Option<Vec<String>>,
    pub denied_read_paths: Option<Vec<String>>,
    pub fail_closed: Option<bool>,
}

/// Error returned when persisting host global sandbox and approval settings.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostSandboxConfigError {
    #[error("host sandbox config unavailable: {0}")]
    Unavailable(String),
    #[error("invalid host sandbox config: {0}")]
    InvalidInput(String),
    #[error("failed to persist host sandbox config: {0}")]
    Io(String),
    #[error("host sandbox config update failed: {0}")]
    Internal(String),
}

/// Persists host global `[sandbox]` and `runtime.approvalMode` changes without coupling
/// `astrcode-extensions` to `astrcode-runtime::ConfigManager`.
#[async_trait::async_trait]
pub trait HostSandboxConfigPort: Send + Sync {
    async fn snapshot(&self) -> Option<HostSandboxConfigSnapshot>;
    async fn update(
        &self,
        patch: HostSandboxConfigUpdate,
    ) -> Result<HostSandboxConfigSnapshot, HostSandboxConfigError>;
}

// ─── No-op Implementation ────────────────────────────────────────────────

/// Empty extension runtime for sessions that do not use extensions.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopRuntimePorts;

impl RuntimeSnapshotProvider for NoopRuntimePorts {}

#[async_trait::async_trait]
impl ToolCatalogProvider for NoopRuntimePorts {}

#[async_trait::async_trait]
impl PromptContributor for NoopRuntimePorts {}

#[async_trait::async_trait]
impl TurnHooks for NoopRuntimePorts {
    fn has_tool_input_transform_hooks(&self, _tool_name: &str) -> bool {
        false
    }

    fn has_pre_tool_use_hooks(&self, _tool_name: &str) -> bool {
        false
    }

    fn has_post_tool_use_hooks(&self, _tool_name: &str) -> bool {
        false
    }

    fn has_before_provider_request_hooks(&self) -> bool {
        false
    }

    fn has_after_provider_response_hooks(&self) -> bool {
        false
    }

    fn has_pre_compact_hooks(&self) -> bool {
        false
    }
}

impl TurnExtensionViewProvider for NoopRuntimePorts {
    fn turn_extension_view(&self) -> TurnExtensionView {
        static NOOP_VIEW: LazyLock<TurnExtensionView> = LazyLock::new(|| {
            let noop = Arc::new(NoopRuntimePorts);
            TurnExtensionView::new(0, noop.clone(), noop.clone(), noop)
        });
        NOOP_VIEW.clone()
    }
}

impl SessionOperationsProvider for NoopRuntimePorts {}

impl SessionSandboxProvider for NoopRuntimePorts {}
