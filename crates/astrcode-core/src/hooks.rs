//! Pure hook events, payloads, runtime contexts, and result contracts shared by
//! `astrcode-session` and the extension system.
//!
//! Keeping these pure data contracts in `astrcode-core` allows `astrcode-session`
//! to execute turns against [`crate::runtime_ports`] without depending on
//! `astrcode-extension-sdk`.

use std::{
    collections::{BTreeSet, HashMap},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    compaction::CompactTrigger,
    config::ModelSelection,
    event::EventSender,
    llm::{LlmMessage, LlmProvider},
    message_attachment::MessageAttachment,
    permission::ApprovalMode,
    tool::{ToolDefinition, ToolResult, access::ResourceAccess},
    types::{SessionId, ToolCallId},
};

/// Extension hook execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    Blocking,
    NonBlocking,
    Advisory,
}

impl HookMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::NonBlocking => "non_blocking",
            Self::Advisory => "advisory",
        }
    }
}

/// Core lifecycle event available to extensions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEvent {
    SessionStart,
    SessionResume,
    SessionShutdown,
    TurnStart,
    TurnEnd,
    TurnAborted,
    StepStart,
    StepEnd,
    ToolInputTransform,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    ToolApprovalRequested,
    ToolApprovalResolved,
    BeforeProviderRequest,
    ProviderContribution,
    AfterProviderResponse,
    ProviderRetry,
    ContinueAfterStop,
    UserPromptSubmit,
    UserMessageEnvelope,
    PromptBuild,
    PostRecap,
    SubagentSpawned,
    SubagentCompleted,
}

impl LifecycleEvent {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionResume => "session_resume",
            Self::SessionShutdown => "session_shutdown",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::TurnAborted => "turn_aborted",
            Self::StepStart => "step_start",
            Self::StepEnd => "step_end",
            Self::ToolInputTransform => "tool_input_transform",
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::PostToolUseFailure => "post_tool_use_failure",
            Self::ToolApprovalRequested => "tool_approval_requested",
            Self::ToolApprovalResolved => "tool_approval_resolved",
            Self::BeforeProviderRequest => "before_provider_request",
            Self::ProviderContribution => "provider_contribution",
            Self::AfterProviderResponse => "after_provider_response",
            Self::ProviderRetry => "provider_retry",
            Self::ContinueAfterStop => "continue_after_stop",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::UserMessageEnvelope => "user_message_envelope",
            Self::PromptBuild => "prompt_build",
            Self::PostRecap => "post_recap",
            Self::SubagentSpawned => "subagent_spawned",
            Self::SubagentCompleted => "subagent_completed",
        }
    }
}

/// Compact hook event available to extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactEvent {
    PreCompact,
    PostCompact,
}

impl CompactEvent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
        }
    }
}

/// Per-turn limit for one `continue_after_stop` hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub enum ContinueAfterStopLimit {
    Limited { max_per_turn: u32 },
    Unlimited,
}

impl ContinueAfterStopLimit {
    pub const fn limited(max_per_turn: u32) -> Self {
        Self::Limited { max_per_turn }
    }

    pub const fn unlimited() -> Self {
        Self::Unlimited
    }

    pub const fn allows(self, continuations_this_turn: u32) -> bool {
        match self {
            Self::Limited { max_per_turn } => continuations_this_turn < max_per_turn,
            Self::Unlimited => true,
        }
    }
}

impl TryFrom<i64> for ContinueAfterStopLimit {
    type Error = String;

    fn try_from(max_per_turn: i64) -> Result<Self, Self::Error> {
        match max_per_turn {
            -1 => Ok(Self::Unlimited),
            value if (0..=i64::from(u32::MAX)).contains(&value) => Ok(Self::limited(value as u32)),
            _ => {
                Err("continue_after_stop max_per_turn must be -1 or a non-negative integer".into())
            },
        }
    }
}

impl From<ContinueAfterStopLimit> for i64 {
    fn from(limit: ContinueAfterStopLimit) -> Self {
        match limit {
            ContinueAfterStopLimit::Limited { max_per_turn } => i64::from(max_per_turn),
            ContinueAfterStopLimit::Unlimited => -1,
        }
    }
}

/// Tool hook scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolHookTarget {
    All,
    Names(BTreeSet<String>),
}

impl ToolHookTarget {
    pub fn all() -> Self {
        Self::All
    }

    pub fn names(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Names(names.into_iter().map(Into::into).collect())
    }

    pub fn matches(&self, tool_name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Names(names) => names.contains(tool_name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinueAfterStopOptions {
    pub max_per_turn: ContinueAfterStopLimit,
}

impl ContinueAfterStopOptions {
    pub const fn limited(max_per_turn: u32) -> Self {
        Self {
            max_per_turn: ContinueAfterStopLimit::limited(max_per_turn),
        }
    }

    pub const fn unlimited() -> Self {
        Self {
            max_per_turn: ContinueAfterStopLimit::unlimited(),
        }
    }

    pub const fn allows(self, continuations_this_turn: u32) -> bool {
        self.max_per_turn.allows(continuations_this_turn)
    }
}

impl Default for ContinueAfterStopOptions {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// Prompt contributions provided by an extension in the PromptBuild hook.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptContributions {
    #[serde(default)]
    pub system_prompts: Vec<String>,
    #[serde(default)]
    pub additional_instructions: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub agents: Vec<String>,
}

impl PromptContributions {
    pub fn merge(&mut self, other: PromptContributions) {
        self.system_prompts.extend(other.system_prompts);
        self.additional_instructions
            .extend(other.additional_instructions);
        self.skills.extend(other.skills);
        self.agents.extend(other.agents);
    }
}

/// Extension-owned context that must remain visible after a transcript rewrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompactRetainedContext {
    File { path: String, content: String },
    Note { title: String, body: String },
}

/// Contributions collected before compacting a transcript snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactContributions {
    pub instructions: Vec<String>,
    pub retained_context: Vec<CompactRetainedContext>,
}

impl CompactContributions {
    pub fn merge(&mut self, other: CompactContributions) {
        self.instructions.extend(other.instructions);
        self.retained_context.extend(other.retained_context);
    }
}

/// Provider hook trigger timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEvent {
    BeforeRequest,
    AfterResponse,
}

/// Host identity for one concrete provider request attempt.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderRequestId(String);

impl ProviderRequestId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderRequestId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Extension-owned identity for the exact pending state represented by a provider contribution.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderContributionId(String);

impl ProviderContributionId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderContributionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Status bar update attached to a command result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusItemUpdatePayload {
    pub id: String,
    pub text: String,
}

/// Summary of the current user/assistant message exchange; only populated for TurnEnd.
#[derive(Debug, Clone)]
pub struct ExchangeSummary {
    pub user_message: String,
    pub assistant_message: String,
}

/// Request-local message effect attached to a contribution needing durable acknowledgement.
#[derive(Debug, Clone)]
pub enum PreparedProviderEffect {
    Unchanged,
    ReplaceMessages(Vec<LlmMessage>),
    AppendMessages(Vec<LlmMessage>),
}

/// Exact pending extension state and its request-local message effect.
#[derive(Debug, Clone)]
pub struct PreparedProviderContribution {
    contribution_id: ProviderContributionId,
    effect: PreparedProviderEffect,
}

impl PreparedProviderContribution {
    pub fn new(contribution_id: ProviderContributionId, effect: PreparedProviderEffect) -> Self {
        Self {
            contribution_id,
            effect,
        }
    }

    pub fn into_parts(self) -> (ProviderContributionId, PreparedProviderEffect) {
        (self.contribution_id, self.effect)
    }
}

/// Generic hook result.
#[derive(Debug, Clone)]
pub enum HookResult {
    Allow,
    Block { reason: String },
}

/// Tool input transform result.
#[derive(Debug, Clone)]
pub enum ToolInputTransformResult {
    Unchanged,
    Replace { tool_input: serde_json::Value },
}

/// Decision of a single PreToolUse admission handler.
#[derive(Debug, Clone)]
pub enum PreToolUseResult {
    Allow,
    Block {
        reason: String,
    },
    Ask {
        prompt: String,
        rule_key: Option<String>,
    },
}

/// One extension admission requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreToolUseRequirement {
    pub prompt: String,
    pub rule_key: Option<String>,
}

/// Combined decision of all matching PreToolUse handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolUseAdmission {
    Allow,
    Ask {
        requirements: Vec<PreToolUseRequirement>,
    },
    Block {
        reason: String,
    },
}

/// PostToolUse hook result.
#[derive(Debug, Clone)]
pub enum PostToolUseResult {
    Allow,
    Block { reason: String },
    ModifyResult { content: String },
}

/// Whether an extension runs another agent step after the LLM ends naturally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueAfterStopResult {
    EndTurn,
    ContinueOneStep,
}

/// Provider hook result.
#[derive(Debug, Clone)]
pub enum ProviderResult {
    Allow,
    Block { reason: String },
    ReplaceMessages { messages: Vec<LlmMessage> },
    AppendMessages { messages: Vec<LlmMessage> },
}

/// PreCompact hook result.
#[derive(Debug, Clone)]
pub enum PreCompactResult {
    Allow,
    Block { reason: String },
    Contributions(CompactContributions),
}

/// User message envelope transform result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserMessageEnvelopeResult {
    Allow,
    ReplaceText { text: String },
    AppendText { text: String },
    Block { reason: String },
}

/// Runtime-only facts supplied to a turn hook dispatcher before an extension is selected.
#[doc(hidden)]
#[derive(Clone)]
pub struct RuntimeHookCallContext {
    session_id: SessionId,
    turn_id: Option<String>,
    working_dir: PathBuf,
    model: ModelSelection,
    session_store_dir: Option<PathBuf>,
    event_tx: Option<EventSender>,
    llm_provider: Option<Arc<dyn LlmProvider>>,
    cancellation: CancellationToken,
}

impl RuntimeHookCallContext {
    pub fn new(
        session_id: impl Into<String>,
        working_dir: impl Into<PathBuf>,
        model: ModelSelection,
        session_store_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            session_id: SessionId::new(session_id),
            turn_id: None,
            working_dir: working_dir.into(),
            model,
            session_store_dir,
            event_tx: None,
            llm_provider: None,
            cancellation: CancellationToken::new(),
        }
    }

    pub fn with_turn_id(mut self, turn_id: impl Into<String>) -> Self {
        self.turn_id = Some(turn_id.into());
        self
    }

    pub fn with_event_tx(mut self, event_tx: Option<EventSender>) -> Self {
        self.event_tx = event_tx;
        self
    }

    pub fn with_llm_provider(mut self, llm_provider: Arc<dyn LlmProvider>) -> Self {
        self.llm_provider = Some(llm_provider);
        self
    }

    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    pub fn model(&self) -> &ModelSelection {
        &self.model
    }

    pub fn session_store_dir(&self) -> Option<&Path> {
        self.session_store_dir.as_deref()
    }

    pub fn event_tx(&self) -> Option<&EventSender> {
        self.event_tx.as_ref()
    }

    pub fn llm_provider(&self) -> Option<&Arc<dyn LlmProvider>> {
        self.llm_provider.as_ref()
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
}

/// Dispatcher input for one hook pass: host facts plus mutable payload aggregation.
#[doc(hidden)]
#[derive(Clone)]
pub struct HookInput<P> {
    call: RuntimeHookCallContext,
    payload: P,
}

impl<P> HookInput<P> {
    pub fn new(call: RuntimeHookCallContext, payload: P) -> Self {
        Self { call, payload }
    }

    pub fn call(&self) -> &RuntimeHookCallContext {
        &self.call
    }

    pub fn payload(&self) -> &P {
        &self.payload
    }

    #[doc(hidden)]
    pub fn map_payload(mut self, map: impl FnOnce(P) -> P) -> Self {
        self.payload = map(self.payload);
        self
    }
}

impl<P> Deref for HookInput<P> {
    type Target = P;

    fn deref(&self) -> &P {
        &self.payload
    }
}

impl<P> DerefMut for HookInput<P> {
    fn deref_mut(&mut self) -> &mut P {
        &mut self.payload
    }
}

/// Payload for the extension decision hook after the LLM ends naturally.
#[derive(Clone, Debug)]
pub struct ContinueAfterStopPayload {
    assistant_text: Arc<str>,
    finish_reason: Arc<str>,
    continuations_this_turn: u32,
    hook_continuations: Option<Arc<Mutex<HashMap<String, u32>>>>,
}

impl ContinueAfterStopPayload {
    pub fn new(
        assistant_text: impl Into<String>,
        finish_reason: impl Into<String>,
        continuations_this_turn: u32,
    ) -> Self {
        Self {
            assistant_text: Arc::from(assistant_text.into()),
            finish_reason: Arc::from(finish_reason.into()),
            continuations_this_turn,
            hook_continuations: None,
        }
    }

    #[doc(hidden)]
    pub fn with_per_hook_continuations(mut self, counts: Arc<Mutex<HashMap<String, u32>>>) -> Self {
        self.hook_continuations = Some(counts);
        self
    }

    pub fn assistant_text(&self) -> &str {
        &self.assistant_text
    }

    pub fn finish_reason(&self) -> &str {
        &self.finish_reason
    }

    pub fn continuations_this_turn(&self) -> u32 {
        self.continuations_this_turn
    }

    #[doc(hidden)]
    pub fn continuations_for_hook(&self, extension_id: &str) -> u32 {
        self.hook_continuations
            .as_ref()
            .and_then(|counts| {
                counts
                    .lock()
                    .ok()
                    .map(|map| map.get(extension_id).copied().unwrap_or(0))
            })
            .unwrap_or(self.continuations_this_turn)
    }

    #[doc(hidden)]
    pub fn record_hook_continuation(&self, extension_id: &str) {
        if let Some(counts) = &self.hook_continuations
            && let Ok(mut map) = counts.lock()
        {
            *map.entry(extension_id.to_owned()).or_insert(0) += 1;
        }
    }
}

#[doc(hidden)]
pub type RuntimeContinueAfterStopContext = HookInput<ContinueAfterStopPayload>;

/// Payload for the extension transform applied before writing a user message to the transcript.
#[derive(Clone, Debug)]
pub struct UserMessageEnvelopePayload {
    text: Arc<str>,
    attachments: Arc<[MessageAttachment]>,
}

impl UserMessageEnvelopePayload {
    pub fn new(text: impl Into<String>, attachments: Vec<MessageAttachment>) -> Self {
        Self {
            text: Arc::from(text.into()),
            attachments: attachments.into(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn attachments(&self) -> &[MessageAttachment] {
        &self.attachments
    }

    fn replace_text(&mut self, text: String) {
        self.text = Arc::from(text);
    }

    fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut merged = self.text.to_string();
        if !merged.is_empty() {
            merged.push_str("\n\n");
        }
        merged.push_str(text);
        self.text = Arc::from(merged);
    }
}

#[doc(hidden)]
pub type RuntimeUserMessageEnvelopeContext = HookInput<UserMessageEnvelopePayload>;

/// PreToolUse hook payload.
#[derive(Clone, Debug)]
pub struct PreToolUsePayload {
    call_id: ToolCallId,
    tool_name: Arc<str>,
    tool_input: serde_json::Value,
    approval_mode: ApprovalMode,
    available_tools: Arc<[ToolDefinition]>,
    planned_resources: Arc<[ResourceAccess]>,
}

impl PreToolUsePayload {
    pub fn new(
        call_id: ToolCallId,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        approval_mode: ApprovalMode,
        available_tools: Vec<ToolDefinition>,
    ) -> Self {
        Self {
            call_id,
            tool_name: Arc::from(tool_name.into()),
            tool_input,
            approval_mode,
            available_tools: available_tools.into(),
            planned_resources: Arc::from([]),
        }
    }

    pub fn with_planned_resources(mut self, resources: Vec<ResourceAccess>) -> Self {
        self.planned_resources = resources.into();
        self
    }

    pub fn call_id(&self) -> &ToolCallId {
        &self.call_id
    }

    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    pub fn tool_input(&self) -> &serde_json::Value {
        &self.tool_input
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    pub fn available_tools(&self) -> &[ToolDefinition] {
        &self.available_tools
    }

    pub fn planned_resources(&self) -> &[ResourceAccess] {
        &self.planned_resources
    }

    fn replace_tool_input(&mut self, tool_input: serde_json::Value) {
        self.tool_input = tool_input;
    }
}

#[doc(hidden)]
pub type RuntimePreToolUseContext = HookInput<PreToolUsePayload>;

/// PostToolUse hook payload.
#[derive(Clone, Debug)]
pub struct PostToolUsePayload {
    call_id: ToolCallId,
    tool_name: Arc<str>,
    tool_input: serde_json::Value,
    tool_result: ToolResult,
}

impl PostToolUsePayload {
    pub fn new(
        call_id: ToolCallId,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        tool_result: ToolResult,
    ) -> Self {
        Self {
            call_id,
            tool_name: Arc::from(tool_name.into()),
            tool_input,
            tool_result,
        }
    }

    pub fn call_id(&self) -> &ToolCallId {
        &self.call_id
    }

    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    pub fn tool_input(&self) -> &serde_json::Value {
        &self.tool_input
    }

    pub fn tool_result(&self) -> &ToolResult {
        &self.tool_result
    }

    fn replace_result_content(&mut self, content: String) {
        self.tool_result.error = self.tool_result.is_error.then(|| content.clone());
        self.tool_result.content = content;
    }
}

#[doc(hidden)]
pub type RuntimePostToolUseContext = HookInput<PostToolUsePayload>;

/// Provider hook payload.
#[derive(Clone, Debug)]
pub struct ProviderPayload {
    request_id: ProviderRequestId,
    messages: Arc<[Arc<LlmMessage>]>,
}

impl ProviderPayload {
    pub fn new(request_id: ProviderRequestId, messages: Vec<Arc<LlmMessage>>) -> Self {
        Self {
            request_id,
            messages: messages.into(),
        }
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn shared_messages(&self) -> &[Arc<LlmMessage>] {
        &self.messages
    }

    fn replace_messages(&mut self, messages: Vec<LlmMessage>) {
        self.messages = messages.into_iter().map(Arc::new).collect();
    }

    pub fn append_messages(&mut self, messages: Vec<LlmMessage>) {
        let mut merged = self.messages.to_vec();
        merged.extend(messages.into_iter().map(Arc::new));
        self.messages = merged.into();
    }
}

#[doc(hidden)]
pub type RuntimeProviderContext = HookInput<ProviderPayload>;

/// Durable-success acknowledgement payload for one prepared provider contribution.
#[derive(Clone, Debug)]
pub struct ProviderSettlementPayload {
    request_id: ProviderRequestId,
    contribution_id: ProviderContributionId,
}

impl ProviderSettlementPayload {
    pub fn new(request_id: ProviderRequestId, contribution_id: ProviderContributionId) -> Self {
        Self {
            request_id,
            contribution_id,
        }
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn contribution_id(&self) -> &ProviderContributionId {
        &self.contribution_id
    }
}

/// Runtime facts needed to attribute provider acknowledgements to their original handlers.
#[doc(hidden)]
#[derive(Clone)]
pub struct RuntimeProviderSettlementContext {
    call: RuntimeHookCallContext,
    request_id: ProviderRequestId,
}

impl RuntimeProviderSettlementContext {
    pub fn new(call: RuntimeHookCallContext, request_id: ProviderRequestId) -> Self {
        Self { call, request_id }
    }

    pub fn call(&self) -> &RuntimeHookCallContext {
        &self.call
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }
}

/// PromptBuild hook payload.
#[derive(Clone, Debug)]
pub struct PromptBuildPayload {
    tools: Arc<[ToolDefinition]>,
}

impl PromptBuildPayload {
    pub fn new(tools: Vec<ToolDefinition>) -> Self {
        Self {
            tools: tools.into(),
        }
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }
}

#[doc(hidden)]
pub type RuntimePromptBuildContext = HookInput<PromptBuildPayload>;

/// Facts available while collecting PreCompact contributions.
#[derive(Clone, Debug)]
pub struct PreCompactPayload {
    trigger: CompactTrigger,
    source_messages: Arc<[LlmMessage]>,
    retained_file_limit: usize,
}

impl PreCompactPayload {
    pub fn new(
        trigger: CompactTrigger,
        source_messages: Vec<LlmMessage>,
        retained_file_limit: usize,
    ) -> Self {
        Self {
            trigger,
            source_messages: source_messages.into(),
            retained_file_limit,
        }
    }

    pub fn trigger(&self) -> CompactTrigger {
        self.trigger
    }

    pub fn message_count(&self) -> usize {
        self.source_messages.len()
    }

    pub fn source_messages(&self) -> &[LlmMessage] {
        &self.source_messages
    }

    pub fn retained_file_limit(&self) -> usize {
        self.retained_file_limit
    }
}

#[doc(hidden)]
pub type RuntimePreCompactContext = HookInput<PreCompactPayload>;

/// Facts delivered after a compact rewrite is durably committed.
#[derive(Clone, Debug)]
pub struct PostCompactPayload {
    trigger: CompactTrigger,
    message_count: usize,
    pre_tokens: usize,
    post_tokens: usize,
    summary: Arc<str>,
}

impl PostCompactPayload {
    pub fn new(
        trigger: CompactTrigger,
        message_count: usize,
        pre_tokens: usize,
        post_tokens: usize,
        summary: String,
    ) -> Self {
        Self {
            trigger,
            message_count,
            pre_tokens,
            post_tokens,
            summary: Arc::from(summary),
        }
    }

    pub fn trigger(&self) -> CompactTrigger {
        self.trigger
    }

    pub fn message_count(&self) -> usize {
        self.message_count
    }

    pub fn pre_tokens(&self) -> usize {
        self.pre_tokens
    }

    pub fn post_tokens(&self) -> usize {
        self.post_tokens
    }

    pub fn summary(&self) -> &str {
        &self.summary
    }
}

#[doc(hidden)]
pub type RuntimePostCompactContext = HookInput<PostCompactPayload>;

/// Generic lifecycle hook payload.
#[derive(Clone, Debug)]
pub struct LifecyclePayload {
    last_exchange: Option<ExchangeSummary>,
    mid_turn_user_messages_synced: u32,
    metadata: Option<serde_json::Value>,
}

impl LifecyclePayload {
    pub fn new(last_exchange: Option<ExchangeSummary>) -> Self {
        Self {
            last_exchange,
            mid_turn_user_messages_synced: 0,
            metadata: None,
        }
    }

    pub fn for_step_start(mut self, mid_turn_user_messages_synced: u32) -> Self {
        self.mid_turn_user_messages_synced = mid_turn_user_messages_synced;
        self
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn last_exchange(&self) -> Option<&ExchangeSummary> {
        self.last_exchange.as_ref()
    }

    pub fn mid_turn_user_messages_synced(&self) -> u32 {
        self.mid_turn_user_messages_synced
    }

    pub fn metadata(&self) -> Option<&serde_json::Value> {
        self.metadata.as_ref()
    }
}

#[doc(hidden)]
pub type RuntimeLifecycleContext = HookInput<LifecyclePayload>;

#[doc(hidden)]
pub fn runtime_continue_after_stop_context(
    call: RuntimeHookCallContext,
    assistant_text: impl Into<String>,
    finish_reason: impl Into<String>,
    continuations_this_turn: u32,
) -> RuntimeContinueAfterStopContext {
    HookInput::new(
        call,
        ContinueAfterStopPayload::new(assistant_text, finish_reason, continuations_this_turn),
    )
}

#[doc(hidden)]
pub fn runtime_user_message_envelope_context(
    call: RuntimeHookCallContext,
    text: impl Into<String>,
    attachments: Vec<MessageAttachment>,
) -> RuntimeUserMessageEnvelopeContext {
    HookInput::new(call, UserMessageEnvelopePayload::new(text, attachments))
}

#[doc(hidden)]
pub fn replace_user_message_text(context: &mut RuntimeUserMessageEnvelopeContext, text: String) {
    context.replace_text(text);
}

#[doc(hidden)]
pub fn append_user_message_text(context: &mut RuntimeUserMessageEnvelopeContext, text: &str) {
    context.append_text(text);
}

#[doc(hidden)]
pub fn runtime_pre_tool_use_context(
    call: RuntimeHookCallContext,
    call_id: ToolCallId,
    tool_name: impl Into<String>,
    tool_input: serde_json::Value,
    approval_mode: ApprovalMode,
    available_tools: Vec<ToolDefinition>,
) -> RuntimePreToolUseContext {
    HookInput::new(
        call,
        PreToolUsePayload::new(
            call_id,
            tool_name,
            tool_input,
            approval_mode,
            available_tools,
        ),
    )
}

#[doc(hidden)]
pub fn replace_pre_tool_input(
    context: &mut RuntimePreToolUseContext,
    tool_input: serde_json::Value,
) {
    context.replace_tool_input(tool_input);
}

#[doc(hidden)]
pub fn runtime_post_tool_use_context(
    call: RuntimeHookCallContext,
    call_id: ToolCallId,
    tool_name: impl Into<String>,
    tool_input: serde_json::Value,
    tool_result: ToolResult,
) -> RuntimePostToolUseContext {
    HookInput::new(
        call,
        PostToolUsePayload::new(call_id, tool_name, tool_input, tool_result),
    )
}

#[doc(hidden)]
pub fn replace_post_tool_result(context: &mut RuntimePostToolUseContext, content: String) {
    context.replace_result_content(content);
}

#[doc(hidden)]
pub fn runtime_provider_context(
    call: RuntimeHookCallContext,
    request_id: ProviderRequestId,
    messages: Vec<Arc<LlmMessage>>,
) -> RuntimeProviderContext {
    HookInput::new(call, ProviderPayload::new(request_id, messages))
}

#[doc(hidden)]
pub fn runtime_provider_settlement_context(
    call: RuntimeHookCallContext,
    request_id: ProviderRequestId,
) -> RuntimeProviderSettlementContext {
    RuntimeProviderSettlementContext::new(call, request_id)
}

#[doc(hidden)]
pub fn replace_provider_messages(context: &mut RuntimeProviderContext, messages: Vec<LlmMessage>) {
    context.replace_messages(messages);
}

#[doc(hidden)]
pub fn append_provider_messages(context: &mut RuntimeProviderContext, messages: Vec<LlmMessage>) {
    context.append_messages(messages);
}

#[doc(hidden)]
pub fn runtime_prompt_build_context(
    call: RuntimeHookCallContext,
    tools: Vec<ToolDefinition>,
) -> RuntimePromptBuildContext {
    HookInput::new(call, PromptBuildPayload::new(tools))
}

#[doc(hidden)]
pub fn runtime_pre_compact_context(
    call: RuntimeHookCallContext,
    trigger: CompactTrigger,
    source_messages: Vec<LlmMessage>,
    retained_file_limit: usize,
) -> RuntimePreCompactContext {
    HookInput::new(
        call,
        PreCompactPayload::new(trigger, source_messages, retained_file_limit),
    )
}

#[doc(hidden)]
pub fn runtime_post_compact_context(
    call: RuntimeHookCallContext,
    trigger: CompactTrigger,
    message_count: usize,
    pre_tokens: usize,
    post_tokens: usize,
    summary: String,
) -> RuntimePostCompactContext {
    HookInput::new(
        call,
        PostCompactPayload::new(trigger, message_count, pre_tokens, post_tokens, summary),
    )
}

#[doc(hidden)]
pub fn runtime_lifecycle_context(
    call: RuntimeHookCallContext,
    last_exchange: Option<ExchangeSummary>,
    mid_turn_user_messages_synced: u32,
) -> RuntimeLifecycleContext {
    HookInput::new(
        call,
        LifecyclePayload::new(last_exchange).for_step_start(mid_turn_user_messages_synced),
    )
}

#[doc(hidden)]
pub fn runtime_lifecycle_context_with_metadata(
    call: RuntimeHookCallContext,
    metadata: serde_json::Value,
) -> RuntimeLifecycleContext {
    HookInput::new(call, LifecyclePayload::new(None).with_metadata(metadata))
}

#[doc(hidden)]
pub fn runtime_lifecycle_for_step_start(
    context: RuntimeLifecycleContext,
    mid_turn_user_messages_synced: u32,
) -> RuntimeLifecycleContext {
    context.map_payload(|payload| payload.for_step_start(mid_turn_user_messages_synced))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_are_unlimited() {
        assert!(ContinueAfterStopOptions::default().allows(u32::MAX));
    }

    #[test]
    fn serializes_unlimited_as_negative_one() {
        let value = serde_json::to_value(ContinueAfterStopLimit::unlimited()).unwrap();
        assert_eq!(value, serde_json::json!(-1));
    }

    #[test]
    fn deserializes_non_negative_values_as_limited_limit() {
        let limit: ContinueAfterStopLimit = serde_json::from_value(serde_json::json!(7)).unwrap();
        assert_eq!(limit, ContinueAfterStopLimit::limited(7));
    }

    #[test]
    fn rejects_negative_values_other_than_unlimited_sentinel() {
        let error = serde_json::from_value::<ContinueAfterStopLimit>(serde_json::json!(-2))
            .expect_err("negative values other than -1 should be invalid");
        assert!(error.to_string().contains("must be -1"));
    }
}
