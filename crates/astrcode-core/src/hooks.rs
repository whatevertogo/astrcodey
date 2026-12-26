//! Pure hook events, payloads, runtime contexts, and result contracts shared by
//! `astrcode-session` and the extension system.
//!
//! Keeping these pure data contracts in `astrcode-core` allows `astrcode-session`
//! to execute turns against [`crate::runtime_ports`] without depending on
//! `astrcode-extension-sdk`.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    compaction::CompactTrigger,
    config::ModelSelection,
    event::{EventSender, StepEndReason, TurnCompletionReason, TurnEndReason},
    llm::{ConfiguredModelInfo, LlmError, LlmMessage, LlmProvider, LlmTokenUsage},
    message_attachment::MessageAttachment,
    permission::ApprovalMode,
    tool::{ToolDefinition, ToolResult, access::ResourceAccess},
    types::{MessageId, SessionId, ToolCallId},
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
    SessionDeleted,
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
    ProviderRequestError,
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
            Self::SessionDeleted => "session_deleted",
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
            Self::ProviderRequestError => "provider_request_error",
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

/// Prompt section KV-cache tier.
///
/// Controls which provider system message a section belongs to:
/// - `Stable`: cross-session / subagent / post-compact reusable prefix (`system[0]`).
/// - `Dynamic`: session / workspace / tool / extension suffix (`system[1]`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheTier {
    Stable,
    #[default]
    Dynamic,
}

/// How duplicate section IDs are resolved during prompt assembly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSectionMerge {
    /// Later registration replaces earlier content for the same `id` (empty content withdraws it).
    #[default]
    Replace,
    /// Later non-empty registration appends to the existing `id` separated by `\n\n`.
    Append,
}

/// Well-known built-in section IDs and placement order anchors.
///
/// Extensions can target non-core IDs to override/append or position custom sections
/// relative to these numeric order anchors without a closed enum.
/// IDs prefixed with [`CORE_NAMESPACE_PREFIX`] (`"core:"`) are reserved for host/built-in
/// sections; external extensions cannot write into that namespace.
pub mod prompt_anchors {
    pub const CORE_NAMESPACE_PREFIX: &str = "core:";

    pub const IDENTITY_ID: &str = "core:identity";
    pub const SYSTEM_ID: &str = "core:system";
    pub const TASK_GUIDELINES_ID: &str = "core:task_guidelines";
    pub const COMMUNICATION_ID: &str = "core:communication";
    pub const ENVIRONMENT_ID: &str = "core:environment";
    pub const USER_RULES_ID: &str = "core:user_rules";
    pub const PROJECT_RULES_ID: &str = "core:project_rules";
    pub const TOOL_SUMMARY_ID: &str = "core:tool_summary";
    pub const SKILLS_ID: &str = "builtin:skills";
    pub const AGENTS_ID: &str = "builtin:agents";
    pub const ADDITIONAL_INSTRUCTIONS_ID: &str = "core:additional_instructions";

    pub const ORDER_IDENTITY: i32 = 100;
    pub const ORDER_SYSTEM: i32 = 200;
    pub const ORDER_TASK_GUIDELINES: i32 = 300;
    pub const ORDER_COMMUNICATION: i32 = 400;

    pub const ORDER_ENVIRONMENT: i32 = 1000;
    pub const ORDER_USER_RULES: i32 = 1100;
    pub const ORDER_PROJECT_RULES: i32 = 1200;
    pub const ORDER_TOOL_SUMMARY: i32 = 1300;
    pub const ORDER_SKILLS: i32 = 1500;
    pub const ORDER_AGENTS: i32 = 1600;
    /// Default order for extension sections when `order` is omitted: after core rules,
    /// tool summary, skills, and agents, and before session `Additional Instructions`.
    pub const ORDER_EXTENSION_DEFAULT: i32 = 1650;
    pub const ORDER_ADDITIONAL_INSTRUCTIONS: i32 = 1700;
}

const fn default_prompt_section_order() -> i32 {
    prompt_anchors::ORDER_EXTENSION_DEFAULT
}

/// One structured system prompt section contributed by host or extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSection {
    /// Namespace-qualified logical identifier (e.g. `"core:identity"`, `"memory:profile"`).
    pub id: String,
    /// Optional heading rendered above the section body (display-only; never parsed back).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// KV-cache grouping tier. External extensions are clamped to `Dynamic` at the host boundary.
    #[serde(default)]
    pub tier: PromptCacheTier,
    /// Ascending sort order within the tier; ties break deterministically by `id`.
    /// Defaults to [`prompt_anchors::ORDER_EXTENSION_DEFAULT`].
    #[serde(default = "default_prompt_section_order")]
    pub order: i32,
    /// Merge behavior when multiple sources contribute the same `id` within the same `tier`.
    #[serde(default)]
    pub merge: PromptSectionMerge,
    /// Section body; empty or whitespace-only withdraws/omits the section.
    #[serde(default)]
    pub content: String,
}

impl PromptSection {
    pub fn new(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: None,
            tier: PromptCacheTier::Dynamic,
            order: prompt_anchors::ORDER_EXTENSION_DEFAULT,
            merge: PromptSectionMerge::Replace,
            content: content.into(),
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_tier(mut self, tier: PromptCacheTier) -> Self {
        self.tier = tier;
        self
    }

    pub fn with_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    pub fn with_merge(mut self, merge: PromptSectionMerge) -> Self {
        self.merge = merge;
        self
    }
}

/// Prompt contributions provided by an extension in the PromptBuild hook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptContributions {
    #[serde(default)]
    pub sections: Vec<PromptSection>,
}

impl PromptContributions {
    pub fn from_section(section: PromptSection) -> Self {
        Self {
            sections: vec![section],
        }
    }

    pub fn with_section(mut self, section: PromptSection) -> Self {
        self.sections.push(section);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    pub fn merge(&mut self, other: PromptContributions) {
        self.sections.extend(other.sections);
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

crate::types::id_newtype! {
    /// Host identity for one concrete provider request attempt.
    pub struct ProviderRequestId;
}

crate::types::id_newtype! {
    /// Extension-owned identity for the exact pending state represented by a provider contribution.
    pub struct ProviderContributionId;
}

/// Summary of the current user/assistant message exchange; only populated for TurnEnd.
#[derive(Debug, Clone)]
pub struct ExchangeSummary {
    pub user_message: String,
    pub assistant_message: String,
    pub user_message_id: Option<MessageId>,
    pub assistant_message_id: Option<MessageId>,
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

/// Folded message mutation produced by the `BeforeProviderRequest` / `ProviderContribution` chain.
#[derive(Debug, Clone)]
pub enum MessagesRewrite {
    Replace(Vec<LlmMessage>),
    Append(Vec<LlmMessage>),
}

/// Request-local rewrite effect returned by `BeforeProviderRequest` or `ProviderRequestError`.
#[derive(Debug, Clone)]
pub enum ProviderRequestEffect {
    Allow,
    Block {
        reason: String,
    },
    ReplaceMessages {
        messages: Vec<LlmMessage>,
    },
    AppendMessages {
        messages: Vec<LlmMessage>,
    },
    OverrideModel {
        profile_name: String,
        model_id: String,
    },
    ReplaceTools {
        tools: Vec<ToolDefinition>,
    },
    OverrideMaxOutputTokens {
        max_output_tokens: usize,
    },
    Composite(Vec<ProviderRequestEffect>),
}

/// Accumulated request-local overrides produced by `BeforeProviderRequest` +
/// `ProviderContribution`.
#[derive(Debug, Clone, Default)]
pub struct ProviderRequestChain {
    pub block_reason: Option<String>,
    pub messages_rewrite: Option<MessagesRewrite>,
    pub model_override: Option<(String, String)>,
    pub tools_override: Option<Vec<ToolDefinition>>,
    pub max_output_tokens_override: Option<usize>,
}

impl ProviderRequestChain {
    pub fn fold_effect(&mut self, effect: ProviderRequestEffect) {
        if self.block_reason.is_some() {
            return;
        }
        match effect {
            ProviderRequestEffect::Allow => {},
            ProviderRequestEffect::Block { reason } => {
                self.block_reason = Some(reason);
            },
            ProviderRequestEffect::ReplaceMessages { messages } => {
                self.messages_rewrite = Some(MessagesRewrite::Replace(messages));
            },
            ProviderRequestEffect::AppendMessages { messages } => {
                match &mut self.messages_rewrite {
                    Some(
                        MessagesRewrite::Replace(existing) | MessagesRewrite::Append(existing),
                    ) => {
                        existing.extend(messages);
                    },
                    None => {
                        self.messages_rewrite = Some(MessagesRewrite::Append(messages));
                    },
                }
            },
            ProviderRequestEffect::OverrideModel {
                profile_name,
                model_id,
            } => {
                self.model_override = Some((profile_name, model_id));
            },
            ProviderRequestEffect::ReplaceTools { tools } => {
                self.tools_override = Some(tools);
            },
            ProviderRequestEffect::OverrideMaxOutputTokens { max_output_tokens } => {
                self.max_output_tokens_override = Some(max_output_tokens);
            },
            ProviderRequestEffect::Composite(effects) => {
                for child in effects {
                    if self.block_reason.is_some() {
                        break;
                    }
                    self.fold_effect(child);
                }
            },
        }
    }
}

/// Sanitized provider failure summary exposed to `ProviderRequestError` hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmErrorSummary {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub retryable: bool,
}

impl LlmErrorSummary {
    pub fn from_llm_error(error: &LlmError) -> Self {
        let (code, status) = match error {
            LlmError::InvalidApiKey { status, .. } => ("invalid_api_key", Some(*status)),
            LlmError::ModelNotFound { status, .. } => ("model_not_found", Some(*status)),
            LlmError::InvalidParameter { status, .. } => ("invalid_parameter", Some(*status)),
            LlmError::QuotaExceeded { status, .. } => ("quota_exceeded", Some(*status)),
            LlmError::ContextWindowExceeded { .. } => ("context_window_exceeded", None),
            LlmError::RateLimited { status, .. } => ("rate_limited", Some(*status)),
            LlmError::ClientError { status, .. } => ("client_error", Some(*status)),
            LlmError::ServerError { status, .. } => ("server_error", Some(*status)),
            LlmError::Transport { .. } => ("transport", None),
            LlmError::StreamParse { .. } => ("stream_parse", None),
            LlmError::ContentFilter { .. } => ("content_filter", None),
            LlmError::Interrupted => ("interrupted", None),
            LlmError::Unsupported { .. } => ("unsupported", None),
        };
        Self {
            code: code.to_owned(),
            message: error.to_string(),
            status,
            retryable: error.is_retryable(),
        }
    }
}

/// Recovery decision returned by `ProviderRequestError` handlers on `start_provider_stream`
/// failures.
#[derive(Debug, Clone)]
pub enum ProviderRequestErrorEffect {
    Fail,
    Retry,
    RetryWithEffect(ProviderRequestEffect),
}

/// Registration options for `ProviderRequestError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRequestErrorOptions {
    pub max_retries: u32,
}

impl Default for ProviderRequestErrorOptions {
    fn default() -> Self {
        Self { max_retries: 1 }
    }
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

    pub fn with_model(mut self, model: ModelSelection) -> Self {
        self.model = model;
        self
    }

    pub(crate) fn replace_model(&mut self, model: ModelSelection) {
        self.model = model;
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

    pub fn replace_model(&mut self, model: ModelSelection) {
        self.call.replace_model(model);
    }

    pub fn call(&self) -> &RuntimeHookCallContext {
        &self.call
    }

    pub fn payload(&self) -> &P {
        &self.payload
    }

    pub fn into_payload(self) -> P {
        self.payload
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

#[derive(Clone, Debug, Default)]
struct PerHookCounter(Option<Arc<Mutex<HashMap<String, u32>>>>);

impl PerHookCounter {
    fn get_or(&self, extension_id: &str, fallback: u32) -> u32 {
        self.0
            .as_ref()
            .map(|counts| {
                counts
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(extension_id)
                    .copied()
                    .unwrap_or(0)
            })
            .unwrap_or(fallback)
    }

    fn increment(&self, extension_id: &str) {
        if let Some(counts) = &self.0 {
            let mut map = counts.lock().unwrap_or_else(|error| error.into_inner());
            *map.entry(extension_id.to_owned()).or_insert(0) += 1;
        }
    }
}

/// Payload for the extension decision hook after the LLM ends naturally.
#[derive(Clone, Debug)]
pub struct ContinueAfterStopPayload {
    assistant_text: Arc<str>,
    finish_reason: Arc<str>,
    continuations_this_turn: u32,
    hook_continuations: PerHookCounter,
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
            hook_continuations: PerHookCounter::default(),
        }
    }

    #[doc(hidden)]
    pub fn with_per_hook_continuations(mut self, counts: Arc<Mutex<HashMap<String, u32>>>) -> Self {
        self.hook_continuations = PerHookCounter(Some(counts));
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
            .get_or(extension_id, self.continuations_this_turn)
    }

    #[doc(hidden)]
    pub fn record_hook_continuation(&self, extension_id: &str) {
        self.hook_continuations.increment(extension_id);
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

impl RuntimeUserMessageEnvelopeContext {
    pub fn replace_user_message_text(&mut self, text: String) {
        self.payload.replace_text(text);
    }

    pub fn append_user_message_text(&mut self, text: &str) {
        self.payload.append_text(text);
    }
}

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
        available_tools: impl Into<Arc<[ToolDefinition]>>,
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

    pub fn into_tool_input(self) -> serde_json::Value {
        self.tool_input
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

impl RuntimePreToolUseContext {
    pub fn replace_tool_input(&mut self, tool_input: serde_json::Value) {
        self.payload.replace_tool_input(tool_input);
    }
}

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

impl RuntimePostToolUseContext {
    pub fn replace_result_content(&mut self, content: String) {
        self.payload.replace_result_content(content);
    }
}

/// Provider hook payload.
#[derive(Clone, Debug)]
pub struct ProviderPayload {
    request_id: ProviderRequestId,
    messages: Arc<[Arc<LlmMessage>]>,
    tools: Arc<[ToolDefinition]>,
    candidate_models: Arc<[ConfiguredModelInfo]>,
    max_output_tokens: Option<usize>,
    response_usage: Option<LlmTokenUsage>,
    response_finish_reason: Option<TurnCompletionReason>,
}

impl ProviderPayload {
    pub fn new(request_id: ProviderRequestId, messages: Vec<Arc<LlmMessage>>) -> Self {
        Self {
            request_id,
            messages: messages.into(),
            tools: Arc::from([]),
            candidate_models: Arc::from([]),
            max_output_tokens: None,
            response_usage: None,
            response_finish_reason: None,
        }
    }

    pub fn with_tools(mut self, tools: impl Into<Arc<[ToolDefinition]>>) -> Self {
        self.tools = tools.into();
        self
    }

    pub fn with_candidate_models(mut self, models: Vec<ConfiguredModelInfo>) -> Self {
        self.candidate_models = models.into();
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<usize>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    pub fn with_response_meta(
        mut self,
        usage: Option<LlmTokenUsage>,
        finish_reason: Option<TurnCompletionReason>,
    ) -> Self {
        self.response_usage = usage;
        self.response_finish_reason = finish_reason;
        self
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn shared_messages(&self) -> &[Arc<LlmMessage>] {
        &self.messages
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    pub fn candidate_models(&self) -> &[ConfiguredModelInfo] {
        &self.candidate_models
    }

    pub fn max_output_tokens(&self) -> Option<usize> {
        self.max_output_tokens
    }

    pub fn response_usage(&self) -> Option<&LlmTokenUsage> {
        self.response_usage.as_ref()
    }

    pub fn response_finish_reason(&self) -> Option<TurnCompletionReason> {
        self.response_finish_reason
    }

    fn replace_tools(&mut self, tools: Vec<ToolDefinition>) {
        self.tools = tools.into();
    }

    fn set_max_output_tokens(&mut self, max_output_tokens: usize) {
        self.max_output_tokens = Some(max_output_tokens);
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

impl RuntimeProviderContext {
    pub fn replace_messages(&mut self, messages: Vec<LlmMessage>) {
        self.payload.replace_messages(messages);
    }

    pub fn replace_tools(&mut self, tools: Vec<ToolDefinition>) {
        self.payload.replace_tools(tools);
    }

    pub fn set_max_output_tokens(&mut self, max_output_tokens: usize) {
        self.payload.set_max_output_tokens(max_output_tokens);
    }
}

/// Durable-success acknowledgement payload for one prepared provider contribution.
#[derive(Clone, Debug)]
pub struct ProviderSettlementPayload {
    request_id: ProviderRequestId,
    contribution_id: ProviderContributionId,
    assistant_message_id: Option<MessageId>,
}

impl ProviderSettlementPayload {
    pub fn new(request_id: ProviderRequestId, contribution_id: ProviderContributionId) -> Self {
        Self {
            request_id,
            contribution_id,
            assistant_message_id: None,
        }
    }

    pub fn with_assistant_message_id(mut self, assistant_message_id: Option<MessageId>) -> Self {
        self.assistant_message_id = assistant_message_id;
        self
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn contribution_id(&self) -> &ProviderContributionId {
        &self.contribution_id
    }

    pub fn assistant_message_id(&self) -> Option<&MessageId> {
        self.assistant_message_id.as_ref()
    }
}

/// Runtime facts carried by [`RuntimeProviderSettlementContext`].
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct ProviderSettlementRuntimePayload {
    request_id: ProviderRequestId,
    assistant_message_id: Option<MessageId>,
}

impl ProviderSettlementRuntimePayload {
    pub fn new(request_id: ProviderRequestId, assistant_message_id: Option<MessageId>) -> Self {
        Self {
            request_id,
            assistant_message_id,
        }
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn assistant_message_id(&self) -> Option<&MessageId> {
        self.assistant_message_id.as_ref()
    }
}

/// Runtime facts needed to attribute provider acknowledgements to their original handlers.
#[doc(hidden)]
pub type RuntimeProviderSettlementContext = HookInput<ProviderSettlementRuntimePayload>;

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
    step_index: Option<u32>,
    attempt: Option<u32>,
    step_end_reason: Option<StepEndReason>,
    turn_end_reason: Option<TurnEndReason>,
    turn_step_count: Option<u32>,
}

impl LifecyclePayload {
    pub fn new(last_exchange: Option<ExchangeSummary>) -> Self {
        Self {
            last_exchange,
            mid_turn_user_messages_synced: 0,
            metadata: None,
            step_index: None,
            attempt: None,
            step_end_reason: None,
            turn_end_reason: None,
            turn_step_count: None,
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

    pub fn with_step(mut self, step_index: u32, attempt: u32) -> Self {
        self.step_index = Some(step_index);
        self.attempt = Some(attempt);
        self
    }

    pub fn with_step_index(mut self, step_index: u32) -> Self {
        self.step_index = Some(step_index);
        self
    }

    pub fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = Some(attempt);
        self
    }

    pub fn with_step_end_reason(mut self, reason: StepEndReason) -> Self {
        self.step_end_reason = Some(reason);
        self
    }

    pub fn with_turn_end(mut self, reason: TurnEndReason, step_count: u32) -> Self {
        self.turn_end_reason = Some(reason);
        self.turn_step_count = Some(step_count);
        self
    }

    pub fn with_turn_end_reason(mut self, reason: TurnEndReason) -> Self {
        self.turn_end_reason = Some(reason);
        self
    }

    pub fn with_turn_step_count(mut self, step_count: u32) -> Self {
        self.turn_step_count = Some(step_count);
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

    pub fn step_index(&self) -> Option<u32> {
        self.step_index
    }

    pub fn attempt(&self) -> Option<u32> {
        self.attempt
    }

    pub fn step_end_reason(&self) -> Option<&StepEndReason> {
        self.step_end_reason.as_ref()
    }

    pub fn turn_end_reason(&self) -> Option<&TurnEndReason> {
        self.turn_end_reason.as_ref()
    }

    pub fn turn_step_count(&self) -> Option<u32> {
        self.turn_step_count
    }
}

#[doc(hidden)]
pub type RuntimeLifecycleContext = HookInput<LifecyclePayload>;

/// Payload for `ProviderRequestError` hooks triggered on pre-stream `start_provider_stream` errors.
#[derive(Clone, Debug)]
pub struct ProviderRequestErrorPayload {
    request_id: ProviderRequestId,
    attempt: u32,
    error: LlmErrorSummary,
    messages: Arc<[Arc<LlmMessage>]>,
    tools: Arc<[ToolDefinition]>,
    candidate_models: Arc<[ConfiguredModelInfo]>,
    hook_retries: PerHookCounter,
}

impl ProviderRequestErrorPayload {
    pub fn new(
        request_id: ProviderRequestId,
        attempt: u32,
        error: LlmErrorSummary,
        messages: Vec<Arc<LlmMessage>>,
        tools: impl Into<Arc<[ToolDefinition]>>,
        candidate_models: Vec<ConfiguredModelInfo>,
    ) -> Self {
        Self {
            request_id,
            attempt,
            error,
            messages: messages.into(),
            tools: tools.into(),
            candidate_models: candidate_models.into(),
            hook_retries: PerHookCounter::default(),
        }
    }

    #[doc(hidden)]
    pub fn with_per_hook_retries(mut self, counts: Arc<Mutex<HashMap<String, u32>>>) -> Self {
        self.hook_retries = PerHookCounter(Some(counts));
        self
    }

    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn error(&self) -> &LlmErrorSummary {
        &self.error
    }

    pub fn shared_messages(&self) -> &[Arc<LlmMessage>] {
        &self.messages
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    pub fn candidate_models(&self) -> &[ConfiguredModelInfo] {
        &self.candidate_models
    }

    #[doc(hidden)]
    pub fn retries_for_hook(&self, extension_id: &str) -> u32 {
        self.hook_retries
            .get_or(extension_id, self.attempt.saturating_sub(1))
    }

    #[doc(hidden)]
    pub fn record_hook_retry(&self, extension_id: &str) {
        self.hook_retries.increment(extension_id);
    }
}

#[doc(hidden)]
pub type RuntimeProviderRequestErrorContext = HookInput<ProviderRequestErrorPayload>;

/// Monotonically narrow `allowed` to the tools named in `requested`, preserving the host's
/// authoritative [`ToolDefinition`] (description, schema, strictness, and origin) and
/// deduplicating by tool name in requested order. Returns `(narrowed, rejected_names)`.
pub fn narrow_provider_tools(
    allowed: &[ToolDefinition],
    requested: &[ToolDefinition],
) -> (Vec<ToolDefinition>, Vec<String>) {
    let allowed_by_name: HashMap<&str, &ToolDefinition> = allowed
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect();
    let mut seen = HashSet::new();
    let mut narrowed = Vec::with_capacity(requested.len().min(allowed.len()));
    let mut rejected = Vec::new();
    for tool in requested {
        let Some(authoritative) = allowed_by_name.get(tool.name.as_str()) else {
            rejected.push(tool.name.clone());
            continue;
        };
        if seen.insert(authoritative.name.as_str()) {
            narrowed.push((*authoritative).clone());
        }
    }
    (narrowed, rejected)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn per_hook_counter_recovers_from_poisoned_lock() {
        let counts = Arc::new(Mutex::new(HashMap::from([("ext-a".to_owned(), 2_u32)])));
        let poisoned = Arc::clone(&counts);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison per-hook counter lock");
        })
        .join();
        assert!(counts.is_poisoned());

        let counter = PerHookCounter(Some(counts));
        assert_eq!(counter.get_or("ext-a", 99), 2);
        counter.increment("ext-a");
        assert_eq!(counter.get_or("ext-a", 99), 3);
        counter.increment("ext-b");
        assert_eq!(counter.get_or("ext-b", 99), 1);
    }

    #[test]
    fn prompt_section_json_defaults_to_dynamic_extension_order() {
        let section: PromptSection = serde_json::from_value(serde_json::json!({
            "id": "ext:notes",
            "content": "remember this"
        }))
        .unwrap();
        assert_eq!(section.tier, PromptCacheTier::Dynamic);
        assert_eq!(section.order, prompt_anchors::ORDER_EXTENSION_DEFAULT);
        assert_eq!(section.merge, PromptSectionMerge::Replace);
        assert_eq!(section.title, None);
    }
}
