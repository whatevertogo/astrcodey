//! Typed wire contracts for S5R hook invocations.
//!
//! The input DTOs are the single source of truth for a hook event's `input` field: the host
//! serializes them in `crates/astrcode-extensions/src/s5r_ext/mod.rs`, and the typed handlers on
//! the worker side deserialize the same types; the result conversions map the SDK's hook result
//! enums onto the `HandlerResult` effect/data shapes accepted by the host's `s5r_handler`
//! parsers.

use astrcode_extension_sdk::{
    config::ModelSelection,
    event::{StepEndReason, TurnCompletionReason, TurnEndReason},
    extension::{
        CompactTrigger, ContinueAfterStopResult, ExchangeSummary, ExtensionError, HookResult,
        LlmErrorSummary, PostToolUseResult, PreCompactResult, PreToolUseResult,
        PreparedProviderContribution, PreparedProviderEffect, PromptContributions,
        ProviderContributionId, ProviderRequestEffect, ProviderRequestErrorEffect,
        ToolInputTransformResult, UserMessageEnvelopeResult,
    },
    llm::{ConfiguredModelInfo, LlmMessage, LlmTokenUsage},
    message_attachment::{MessageAttachment, SessionBlobRef},
    permission::ApprovalMode,
    tool::{ToolDefinition, ToolResult},
    types::MessageId,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    s5r::ResourceAccessDto,
    wire::{
        ErrorPayload, HandlerEffect, HandlerResult, ProviderContributionData,
        ProviderContributionEffect, WireErrorCode,
    },
};

/// Wire input for the `pre_tool_use` and `tool_input_transform` hooks.
///
/// Wire counterpart of the in-process [`astrcode_extension_sdk::extension::PreToolUsePayload`];
/// the host converts between the two families in `astrcode-extensions::s5r_ext`,
/// so both must stay field-compatible.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolUseHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_input: Value,
    pub available_tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_resources: Vec<ResourceAccessDto>,
}

/// Wire input for the `post_tool_use` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostToolUseHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_input: Value,
    pub tool_result: ToolResult,
    pub is_error: bool,
}

/// Strict S5R representation of a configured candidate model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateModelDto {
    pub profile_name: String,
    pub model_id: String,
    pub provider_kind: String,
}

impl From<&ConfiguredModelInfo> for CandidateModelDto {
    fn from(model: &ConfiguredModelInfo) -> Self {
        Self {
            profile_name: model.profile_name.clone(),
            model_id: model.model_id.clone(),
            provider_kind: model.provider_kind.clone(),
        }
    }
}

impl From<CandidateModelDto> for ConfiguredModelInfo {
    fn from(dto: CandidateModelDto) -> Self {
        Self {
            profile_name: dto.profile_name,
            model_id: dto.model_id,
            provider_kind: dto.provider_kind,
        }
    }
}

/// Wire input for the `before_provider_request` and `after_provider_response` hooks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderHookInput {
    pub request_id: String,
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub messages: Vec<LlmMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_models: Vec<CandidateModelDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_usage: Option<LlmTokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_finish_reason: Option<TurnCompletionReason>,
}

/// Wire input for the `provider_request_error` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequestErrorHookInput {
    pub request_id: String,
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub attempt: u32,
    pub error: LlmErrorSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<LlmMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_models: Vec<CandidateModelDto>,
}

/// Wire input for the `provider_contribution` hook; `acknowledge` is only delivered after
/// durable provider success.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderContributionHookInput {
    Prepare {
        request_id: String,
        session_id: String,
        working_dir: String,
        model: ModelSelection,
        messages: Vec<LlmMessage>,
    },
    Acknowledge {
        request_id: String,
        contribution_id: String,
        session_id: String,
        working_dir: String,
        model: ModelSelection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assistant_message_id: Option<String>,
    },
}

/// Wire input for the `continue_after_stop` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinueAfterStopHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub assistant_text: String,
    pub finish_reason: String,
    pub continuations_this_turn: u32,
}

/// Wire input for the `prompt_build` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptBuildHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_extension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
}

/// Wire input for the `pre_compact` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreCompactHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub trigger: CompactTrigger,
    pub message_count: usize,
    pub source_messages: Vec<LlmMessage>,
    pub retained_file_limit: usize,
}

/// Wire input for the `post_compact` notification hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostCompactHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub trigger: CompactTrigger,
    pub message_count: usize,
    pub pre_tokens: usize,
    pub post_tokens: usize,
    pub summary: String,
}

/// Wire counterpart of [`ExchangeSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeSummaryDto {
    pub user_message: String,
    pub assistant_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
}

impl From<&ExchangeSummary> for ExchangeSummaryDto {
    fn from(summary: &ExchangeSummary) -> Self {
        Self {
            user_message: summary.user_message.clone(),
            assistant_message: summary.assistant_message.clone(),
            user_message_id: summary
                .user_message_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            assistant_message_id: summary
                .assistant_message_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
        }
    }
}

impl From<ExchangeSummaryDto> for ExchangeSummary {
    fn from(dto: ExchangeSummaryDto) -> Self {
        Self {
            user_message: dto.user_message,
            assistant_message: dto.assistant_message,
            user_message_id: dto.user_message_id.map(MessageId::new),
            assistant_message_id: dto.assistant_message_id.map(MessageId::new),
        }
    }
}

/// Wire blob reference DTO (`snake_case`, strict) for externalized attachments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBlobRefDto {
    pub blob_id: String,
    pub byte_len: u64,
}

/// Wire attachment DTO (`snake_case`, strict) for `user_message_envelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageAttachmentDto {
    pub filename: String,
    #[serde(default)]
    pub content: String,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_ref: Option<SessionBlobRefDto>,
}

impl From<&MessageAttachment> for MessageAttachmentDto {
    fn from(attachment: &MessageAttachment) -> Self {
        let blob_ref = attachment.blob_ref().map(|blob| SessionBlobRefDto {
            blob_id: blob.blob_id.clone(),
            byte_len: blob.byte_len,
        });
        Self {
            filename: attachment.filename.clone(),
            content: if blob_ref.is_some() {
                String::new()
            } else {
                attachment.inline_content().unwrap_or_default().to_owned()
            },
            media_type: attachment.media_type.clone(),
            blob_ref,
        }
    }
}

impl From<MessageAttachmentDto> for MessageAttachment {
    fn from(dto: MessageAttachmentDto) -> Self {
        match dto.blob_ref {
            Some(blob) => Self::from_blob(
                dto.filename,
                dto.media_type,
                SessionBlobRef {
                    blob_id: blob.blob_id,
                    byte_len: blob.byte_len,
                },
            ),
            None => Self::inline(dto.filename, dto.content, dto.media_type),
        }
    }
}

/// Wire input for the `user_message_envelope` hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserMessageEnvelopeHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachmentDto>,
}

/// Wire input for generic lifecycle hooks (`session_start`, `turn_end`, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleHookInput {
    pub session_id: String,
    pub working_dir: String,
    pub model: ModelSelection,
    pub mid_turn_user_messages_synced: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exchange: Option<ExchangeSummaryDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_end_reason: Option<StepEndReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_end_reason: Option<TurnEndReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_step_count: Option<u32>,
}

const MAX_COMPOSITE_EFFECT_DEPTH: usize = 16;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskEffectData {
    prompt: String,
    #[serde(default)]
    rule_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverrideModelData {
    #[serde(default)]
    profile_name: String,
    model_id: String,
}

macro_rules! decode_single_field {
    ($result:expr, $label:expr, $field:ident : $ty:ty) => {{
        #[derive(Deserialize)]
        struct SingleFieldPayload {
            $field: $ty,
        }
        decode_effect_data::<SingleFieldPayload>($result, $label).map(|payload| payload.$field)
    }};
    (strict, $result:expr, $label:expr, $field:ident : $ty:ty) => {{
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SingleFieldPayload {
            $field: $ty,
        }
        decode_effect_data::<SingleFieldPayload>($result, $label).map(|payload| payload.$field)
    }};
}

fn unexpected_effect(handler: &str, effect: HandlerEffect) -> ExtensionError {
    ExtensionError::Internal(format!(
        "unexpected {effect:?} effect from {handler} handler"
    ))
}

fn block_effect(reason: String) -> HandlerResult {
    HandlerResult::effect(HandlerEffect::Block, json!({ "reason": reason }))
}

fn decode_block(result: &HandlerResult) -> Result<String, ExtensionError> {
    decode_single_field!(result, "block payload", reason: String)
}

fn encode_effect_data<T: Serialize>(
    effect: HandlerEffect,
    data: T,
    label: &str,
) -> Result<HandlerResult, ErrorPayload> {
    let value = serde_json::to_value(data).map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::SerializationFailed,
            format!("serialize {label}: {error}"),
        )
    })?;
    Ok(HandlerResult::effect(effect, value))
}

fn decode_effect_data<T: DeserializeOwned>(
    result: &HandlerResult,
    label: &str,
) -> Result<T, ExtensionError> {
    result
        .decode_data()
        .map_err(|error| ExtensionError::Internal(format!("parse {label}: {error}")))
}

impl From<HookResult> for HandlerResult {
    fn from(result: HookResult) -> Self {
        match result {
            HookResult::Allow => Self::ok(),
            HookResult::Block { reason } => block_effect(reason),
        }
    }
}

impl TryFrom<&HandlerResult> for HookResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Allow),
            HandlerEffect::Block => Ok(Self::Block {
                reason: decode_block(result)?,
            }),
            effect => Err(unexpected_effect("lifecycle", effect)),
        }
    }
}

impl From<PreToolUseResult> for HandlerResult {
    fn from(result: PreToolUseResult) -> Self {
        match result {
            PreToolUseResult::Allow => Self::ok(),
            PreToolUseResult::Block { reason } => block_effect(reason),
            PreToolUseResult::Ask { prompt, rule_key } => Self::effect(
                HandlerEffect::Ask,
                json!({ "prompt": prompt, "rule_key": rule_key }),
            ),
        }
    }
}

impl TryFrom<&HandlerResult> for PreToolUseResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Allow),
            HandlerEffect::Block => Ok(Self::Block {
                reason: decode_block(result)?,
            }),
            HandlerEffect::Ask => {
                let ask: AskEffectData = decode_effect_data(result, "ask payload")?;
                Ok(Self::Ask {
                    prompt: ask.prompt,
                    rule_key: ask.rule_key,
                })
            },
            effect => Err(unexpected_effect("pre_tool_use", effect)),
        }
    }
}

impl From<ToolInputTransformResult> for HandlerResult {
    fn from(result: ToolInputTransformResult) -> Self {
        match result {
            ToolInputTransformResult::Unchanged => Self::ok(),
            ToolInputTransformResult::Replace { tool_input } => Self::effect(
                HandlerEffect::ReplaceToolInput,
                json!({ "tool_input": tool_input }),
            ),
        }
    }
}

impl TryFrom<&HandlerResult> for ToolInputTransformResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Unchanged),
            HandlerEffect::ReplaceToolInput => Ok(Self::Replace {
                tool_input: decode_single_field!(
                    result,
                    "replace_tool_input payload",
                    tool_input: Value
                )?,
            }),
            effect => Err(unexpected_effect("tool_input_transform", effect)),
        }
    }
}

impl From<PostToolUseResult> for HandlerResult {
    fn from(result: PostToolUseResult) -> Self {
        match result {
            PostToolUseResult::Allow => Self::ok(),
            PostToolUseResult::Block { reason } => block_effect(reason),
            // The host only reads `data.content`; structured fields such as `is_error` are
            // preserved by the host and cannot be overridden by the hook.
            PostToolUseResult::ModifyResult { content } => {
                Self::effect(HandlerEffect::ToolOutcome, json!({ "content": content }))
            },
        }
    }
}

impl TryFrom<&HandlerResult> for PostToolUseResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Allow),
            HandlerEffect::Block => Ok(Self::Block {
                reason: decode_block(result)?,
            }),
            HandlerEffect::ToolOutcome => Ok(Self::ModifyResult {
                content: decode_single_field!(result, "tool_outcome payload", content: String)?,
            }),
            effect => Err(unexpected_effect("post_tool_use", effect)),
        }
    }
}

/// Validates the wire result from an advisory `after_provider_response` worker hook.
pub fn decode_after_provider_response_result(result: &HandlerResult) -> Result<(), ExtensionError> {
    match result.effect {
        HandlerEffect::Ok => Ok(()),
        effect => Err(unexpected_effect("after_provider_response", effect)),
    }
}

impl From<UserMessageEnvelopeResult> for HandlerResult {
    fn from(result: UserMessageEnvelopeResult) -> Self {
        match result {
            UserMessageEnvelopeResult::Allow => Self::ok(),
            UserMessageEnvelopeResult::ReplaceText { text } => {
                Self::effect(HandlerEffect::ReplaceText, json!({ "text": text }))
            },
            UserMessageEnvelopeResult::AppendText { text } => {
                Self::effect(HandlerEffect::AppendText, json!({ "text": text }))
            },
            UserMessageEnvelopeResult::Block { reason } => block_effect(reason),
        }
    }
}

impl TryFrom<&HandlerResult> for UserMessageEnvelopeResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Allow),
            HandlerEffect::ReplaceText => Ok(Self::ReplaceText {
                text: decode_single_field!(strict, result, "replace_text payload", text: String)?,
            }),
            HandlerEffect::AppendText => Ok(Self::AppendText {
                text: decode_single_field!(strict, result, "append_text payload", text: String)?,
            }),
            HandlerEffect::Block => Ok(Self::Block {
                reason: decode_block(result)?,
            }),
            effect => Err(unexpected_effect("user_message_envelope", effect)),
        }
    }
}

pub fn provider_request_effect_requires_rewrite_feature(effect: &ProviderRequestEffect) -> bool {
    matches!(
        effect,
        ProviderRequestEffect::OverrideModel { .. }
            | ProviderRequestEffect::ReplaceTools { .. }
            | ProviderRequestEffect::OverrideMaxOutputTokens { .. }
            | ProviderRequestEffect::Composite(_)
    )
}

impl From<ProviderRequestEffect> for HandlerResult {
    fn from(effect: ProviderRequestEffect) -> Self {
        match effect {
            ProviderRequestEffect::Allow => Self::ok(),
            ProviderRequestEffect::Block { reason } => block_effect(reason),
            ProviderRequestEffect::ReplaceMessages { messages } => Self::effect(
                HandlerEffect::ReplaceMessages,
                json!({ "messages": messages }),
            ),
            ProviderRequestEffect::AppendMessages { messages } => Self::effect(
                HandlerEffect::AppendMessages,
                json!({ "messages": messages }),
            ),
            ProviderRequestEffect::OverrideModel {
                profile_name,
                model_id,
            } => Self::effect(
                HandlerEffect::OverrideModel,
                json!({ "profile_name": profile_name, "model_id": model_id }),
            ),
            ProviderRequestEffect::ReplaceTools { tools } => {
                Self::effect(HandlerEffect::ReplaceTools, json!({ "tools": tools }))
            },
            ProviderRequestEffect::OverrideMaxOutputTokens { max_output_tokens } => Self::effect(
                HandlerEffect::OverrideMaxOutputTokens,
                json!({ "max_output_tokens": max_output_tokens }),
            ),
            ProviderRequestEffect::Composite(effects) => Self::effect(
                HandlerEffect::Composite,
                json!({ "effects": effects.into_iter().map(HandlerResult::from).collect::<Vec<_>>() }),
            ),
        }
    }
}

impl TryFrom<&HandlerResult> for ProviderRequestEffect {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        decode_provider_request_effect(result, 0)
    }
}

fn decode_provider_request_effect(
    result: &HandlerResult,
    depth: usize,
) -> Result<ProviderRequestEffect, ExtensionError> {
    match result.effect {
        HandlerEffect::Ok => Ok(ProviderRequestEffect::Allow),
        HandlerEffect::Block => Ok(ProviderRequestEffect::Block {
            reason: decode_block(result)?,
        }),
        HandlerEffect::ReplaceMessages => Ok(ProviderRequestEffect::ReplaceMessages {
            messages: decode_single_field!(result, "messages", messages: Vec<LlmMessage>)?,
        }),
        HandlerEffect::AppendMessages => Ok(ProviderRequestEffect::AppendMessages {
            messages: decode_single_field!(result, "messages", messages: Vec<LlmMessage>)?,
        }),
        HandlerEffect::OverrideModel => {
            let data: OverrideModelData = decode_effect_data(result, "override_model payload")?;
            Ok(ProviderRequestEffect::OverrideModel {
                profile_name: data.profile_name,
                model_id: data.model_id,
            })
        },
        HandlerEffect::ReplaceTools => Ok(ProviderRequestEffect::ReplaceTools {
            tools: decode_single_field!(
                strict,
                result,
                "replace_tools payload",
                tools: Vec<ToolDefinition>
            )?,
        }),
        HandlerEffect::OverrideMaxOutputTokens => {
            Ok(ProviderRequestEffect::OverrideMaxOutputTokens {
                max_output_tokens: decode_single_field!(
                    strict,
                    result,
                    "override_max_output_tokens payload",
                    max_output_tokens: usize
                )?,
            })
        },
        HandlerEffect::Composite => {
            if depth >= MAX_COMPOSITE_EFFECT_DEPTH {
                return Err(ExtensionError::Internal(format!(
                    "composite provider_request effect exceeded maximum nesting depth \
                     ({MAX_COMPOSITE_EFFECT_DEPTH})"
                )));
            }
            let raw_effects = decode_single_field!(
                strict,
                result,
                "composite payload",
                effects: Vec<HandlerResult>
            )?;
            let effects = raw_effects
                .iter()
                .map(|item| decode_provider_request_effect(item, depth + 1))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ProviderRequestEffect::Composite(effects))
        },
        effect => Err(unexpected_effect("before_provider_request", effect)),
    }
}

impl From<ProviderRequestErrorEffect> for HandlerResult {
    fn from(effect: ProviderRequestErrorEffect) -> Self {
        match effect {
            ProviderRequestErrorEffect::Fail => Self::ok(),
            ProviderRequestErrorEffect::Retry => Self::effect(HandlerEffect::Retry, Value::Null),
            ProviderRequestErrorEffect::RetryWithEffect(effect) => Self::effect(
                HandlerEffect::RetryWithEffect,
                json!({ "effect": HandlerResult::from(effect) }),
            ),
        }
    }
}

impl TryFrom<&HandlerResult> for ProviderRequestErrorEffect {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::Fail),
            HandlerEffect::Retry => {
                if !result.data.is_null() {
                    return Err(ExtensionError::Internal(
                        "retry effect must not carry payload data".to_owned(),
                    ));
                }
                Ok(Self::Retry)
            },
            HandlerEffect::RetryWithEffect => {
                let effect = decode_single_field!(
                    strict,
                    result,
                    "retry_with_effect payload",
                    effect: HandlerResult
                )?;
                Ok(Self::RetryWithEffect(ProviderRequestEffect::try_from(
                    &effect,
                )?))
            },
            effect => Err(unexpected_effect("provider_request_error", effect)),
        }
    }
}

impl From<ContinueAfterStopResult> for HandlerResult {
    fn from(result: ContinueAfterStopResult) -> Self {
        match result {
            ContinueAfterStopResult::EndTurn => Self::ok(),
            ContinueAfterStopResult::ContinueOneStep => {
                Self::effect(HandlerEffect::ContinueOneStep, Value::Null)
            },
        }
    }
}

impl TryFrom<&HandlerResult> for ContinueAfterStopResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::ContinueOneStep => Ok(Self::ContinueOneStep),
            HandlerEffect::Ok => Ok(Self::EndTurn),
            effect => Err(unexpected_effect("continue_after_stop", effect)),
        }
    }
}

impl TryFrom<&HandlerResult> for PromptContributions {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok => Ok(Self::default()),
            HandlerEffect::PromptContributions => decode_effect_data(result, "PromptContributions"),
            effect => Err(unexpected_effect("prompt_build", effect)),
        }
    }
}

/// `PreCompactResult::Block` exists only in the in-process contract; S5R hosts do not accept
/// that effect, so it fails early at the worker boundary rather than emitting a result the host
/// would necessarily reject.
impl TryFrom<PreCompactResult> for HandlerResult {
    type Error = ErrorPayload;

    fn try_from(result: PreCompactResult) -> Result<Self, Self::Error> {
        match result {
            PreCompactResult::Allow => Ok(Self::ok()),
            PreCompactResult::Contributions(contributions) => encode_effect_data(
                HandlerEffect::CompactContributions,
                contributions,
                "compact contributions",
            ),
            PreCompactResult::Block { .. } => Err(ErrorPayload::new(
                WireErrorCode::Unsupported,
                "pre_compact block is not supported over S5R",
            )),
        }
    }
}

impl TryFrom<&HandlerResult> for PreCompactResult {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        match result.effect {
            HandlerEffect::Ok if result.data.is_null() => Ok(Self::Allow),
            HandlerEffect::Ok => Err(ExtensionError::Internal(
                "pre_compact allow result must return no data".into(),
            )),
            HandlerEffect::CompactContributions => Ok(Self::Contributions(decode_effect_data(
                result,
                "CompactContributions",
            )?)),
            effect => Err(unexpected_effect("pre_compact", effect)),
        }
    }
}

pub fn decode_post_compact_result(result: &HandlerResult) -> Result<(), ExtensionError> {
    if result.effect != HandlerEffect::Ok {
        return Err(unexpected_effect("post_compact", result.effect));
    }
    if !result.data.is_null() {
        return Err(ExtensionError::Internal(
            "post_compact notification must return no data".into(),
        ));
    }
    Ok(())
}

pub fn provider_contribution_from_wire(
    result: &HandlerResult,
) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
    if result.effect == HandlerEffect::Ok {
        return Ok(None);
    }
    if result.effect != HandlerEffect::ProviderContribution {
        return Err(unexpected_effect("provider_contribution", result.effect));
    }
    let data: ProviderContributionData = decode_effect_data(result, "provider contribution")?;
    if data.contribution_id.trim().is_empty() {
        return Err(ExtensionError::Internal(
            "provider contribution id cannot be empty".into(),
        ));
    }
    let effect = match data.effect {
        ProviderContributionEffect::Unchanged {} => PreparedProviderEffect::Unchanged,
        ProviderContributionEffect::ReplaceMessages { messages } => {
            PreparedProviderEffect::ReplaceMessages(messages)
        },
        ProviderContributionEffect::AppendMessages { messages } => {
            PreparedProviderEffect::AppendMessages(messages)
        },
    };
    Ok(Some(PreparedProviderContribution::new(
        ProviderContributionId::new(data.contribution_id),
        effect,
    )))
}

/// Wire mapping for `prompt_build` results: empty contributions collapse to `ok`, avoiding a
/// meaningless effect on the wire.
pub fn prompt_contributions_to_wire(
    contributions: PromptContributions,
) -> Result<HandlerResult, ErrorPayload> {
    let PromptContributions {
        system_prompts,
        additional_instructions,
        skills,
        agents,
    } = &contributions;
    if system_prompts.is_empty()
        && additional_instructions.is_empty()
        && skills.is_empty()
        && agents.is_empty()
    {
        return Ok(HandlerResult::ok());
    }
    encode_effect_data(
        HandlerEffect::PromptContributions,
        contributions,
        "prompt contributions",
    )
}

/// Wire mapping for `provider_contribution` prepare results; the `acknowledge` phase always
/// returns `ok`.
pub fn provider_contribution_to_wire(
    contribution: Option<ProviderContributionData>,
) -> Result<HandlerResult, ErrorPayload> {
    match contribution {
        None => Ok(HandlerResult::ok()),
        Some(data) => encode_effect_data(
            HandlerEffect::ProviderContribution,
            data,
            "provider contribution",
        ),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::CompactContributions;
    use serde_json::json;

    use super::*;
    use crate::wire::ProviderContributionEffect;

    fn model() -> Value {
        json!({ "profile_name": "default", "model": "model-x", "provider_kind": "openai" })
    }

    // The input DTOs are the shared type between host serialization and worker
    // deserialization; the literal JSON here pins the wire format itself (field names/enum
    // tags), and `deny_unknown_fields` plus round-trip assertions surface shape drift on either
    // side at test time.
    #[test]
    fn hook_inputs_mirror_host_payloads() {
        let mut tool_use_json = json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "tool_call_id": "call-1",
            "tool_name": "read",
            "tool_input": { "path": "a.rs" },
            "available_tools": [{
                "name": "read",
                "description": "read a file",
                "parameters": { "type": "object" },
                "origin": "bundled"
            }]
        });
        let tool_use: ToolUseHookInput = serde_json::from_value(tool_use_json.clone()).unwrap();
        assert_eq!(tool_use.tool_name, "read");
        assert_eq!(tool_use.available_tools.len(), 1);
        // Fields defaulted during deserialization become materialized when serialized (the
        // shape the host emits is the DTO's serialized shape).
        tool_use_json["available_tools"][0]["strict"] = json!(false);
        assert_eq!(serde_json::to_value(&tool_use).unwrap(), tool_use_json);

        let post_tool_use: PostToolUseHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "tool_call_id": "call-1",
            "tool_name": "read",
            "tool_input": {},
            "tool_result": { "content": "ok", "is_error": false, "metadata": {} },
            "is_error": false
        }))
        .unwrap();
        assert_eq!(post_tool_use.tool_result.content, "ok");

        let provider: ProviderHookInput = serde_json::from_value(json!({
            "request_id": "req-1",
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]
        }))
        .unwrap();
        assert_eq!(provider.messages.len(), 1);

        let prepare: ProviderContributionHookInput = serde_json::from_value(json!({
            "phase": "prepare",
            "request_id": "req-1",
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "messages": []
        }))
        .unwrap();
        assert!(matches!(
            prepare,
            ProviderContributionHookInput::Prepare { .. }
        ));
        assert_eq!(
            serde_json::to_value(&prepare).unwrap(),
            json!({
                "phase": "prepare",
                "request_id": "req-1",
                "session_id": "s-1",
                "working_dir": "/workspace",
                "model": model(),
                "messages": []
            })
        );

        let acknowledge: ProviderContributionHookInput = serde_json::from_value(json!({
            "phase": "acknowledge",
            "request_id": "req-1",
            "contribution_id": "c-1",
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model()
        }))
        .unwrap();
        assert!(matches!(
            acknowledge,
            ProviderContributionHookInput::Acknowledge { .. }
        ));

        let continue_after_stop: ContinueAfterStopHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "assistant_text": "done",
            "finish_reason": "stop",
            "continuations_this_turn": 0
        }))
        .unwrap();
        assert_eq!(continue_after_stop.assistant_text, "done");

        let prompt_build: PromptBuildHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model()
        }))
        .unwrap();
        assert_eq!(prompt_build.session_id, "s-1");

        let pre_compact: PreCompactHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "trigger": "manual_command",
            "message_count": 1,
            "source_messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }],
            "retained_file_limit": 3
        }))
        .unwrap();
        assert_eq!(pre_compact.trigger, CompactTrigger::ManualCommand);

        let post_compact: PostCompactHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "trigger": "auto_threshold",
            "message_count": 10,
            "pre_tokens": 100,
            "post_tokens": 50,
            "summary": "short"
        }))
        .unwrap();
        assert_eq!(post_compact.post_tokens, 50);
    }

    // The expected values of the result mappings correspond one-to-one with the parse_*
    // functions in `astrcode-extensions/src/s5r_handler.rs`.
    #[test]
    fn hook_results_map_to_host_parseable_effects() {
        assert_eq!(
            HandlerResult::from(HookResult::Allow).effect,
            HandlerEffect::Ok
        );
        let block = HandlerResult::from(HookResult::Block {
            reason: "no".into(),
        });
        assert_eq!(block.effect, HandlerEffect::Block);
        assert_eq!(block.data["reason"], "no");

        let ask = HandlerResult::from(PreToolUseResult::Ask {
            prompt: "approve".into(),
            rule_key: Some("dangerous".into()),
        });
        assert_eq!(ask.effect, HandlerEffect::Ask);
        assert_eq!(ask.data["prompt"], "approve");
        assert_eq!(ask.data["rule_key"], "dangerous");

        let replace = HandlerResult::from(ToolInputTransformResult::Replace {
            tool_input: json!({ "canonical": true }),
        });
        assert_eq!(replace.effect, HandlerEffect::ReplaceToolInput);
        assert_eq!(replace.data["tool_input"], json!({ "canonical": true }));

        let modify = HandlerResult::from(PostToolUseResult::ModifyResult {
            content: "redacted".into(),
        });
        assert_eq!(modify.effect, HandlerEffect::ToolOutcome);
        assert_eq!(modify.data["content"], "redacted");
        assert!(modify.data.get("is_error").is_none());

        let append = HandlerResult::from(ProviderRequestEffect::AppendMessages {
            messages: vec![LlmMessage::user("extra")],
        });
        assert_eq!(append.effect, HandlerEffect::AppendMessages);
        assert_eq!(append.data["messages"].as_array().unwrap().len(), 1);

        assert_eq!(
            HandlerResult::from(ContinueAfterStopResult::EndTurn).effect,
            HandlerEffect::Ok
        );
        assert_eq!(
            HandlerResult::from(ContinueAfterStopResult::ContinueOneStep).effect,
            HandlerEffect::ContinueOneStep
        );

        assert_eq!(
            HandlerResult::try_from(PreCompactResult::Allow)
                .unwrap()
                .effect,
            HandlerEffect::Ok
        );
        let contributions =
            HandlerResult::try_from(PreCompactResult::Contributions(CompactContributions {
                instructions: vec!["preserve the plan".into()],
                retained_context: Vec::new(),
            }))
            .unwrap();
        assert_eq!(contributions.effect, HandlerEffect::CompactContributions);
        assert_eq!(
            contributions.data["instructions"],
            json!(["preserve the plan"])
        );
        let blocked = HandlerResult::try_from(PreCompactResult::Block {
            reason: "no".into(),
        });
        assert_eq!(
            blocked.unwrap_err().code_enum(),
            Some(WireErrorCode::Unsupported)
        );

        assert_eq!(
            prompt_contributions_to_wire(PromptContributions::default())
                .unwrap()
                .effect,
            HandlerEffect::Ok
        );
        let mut prompts = PromptContributions::default();
        prompts.system_prompts.push("be terse".into());
        let prompts = prompt_contributions_to_wire(prompts).unwrap();
        assert_eq!(prompts.effect, HandlerEffect::PromptContributions);
        assert_eq!(prompts.data["system_prompts"], json!(["be terse"]));

        assert_eq!(
            provider_contribution_to_wire(None).unwrap().effect,
            HandlerEffect::Ok
        );
        let contribution = provider_contribution_to_wire(Some(ProviderContributionData {
            contribution_id: "pending-1".into(),
            effect: ProviderContributionEffect::Unchanged {},
        }))
        .unwrap();
        assert_eq!(contribution.effect, HandlerEffect::ProviderContribution);
        assert_eq!(contribution.data["contribution_id"], "pending-1");
        assert_eq!(
            contribution.data["effect"],
            json!({ "message_effect": "unchanged" })
        );

        let envelope_input: UserMessageEnvelopeHookInput = serde_json::from_value(json!({
            "session_id": "s-1",
            "working_dir": "/workspace",
            "model": model(),
            "text": "hello",
            "attachments": [{ "filename": "a.txt", "content": "abc", "media_type": "text/plain" }]
        }))
        .unwrap();
        assert_eq!(envelope_input.attachments.len(), 1);
        let blob_attachment = MessageAttachment::from_blob(
            "shot.png",
            "image/png",
            SessionBlobRef {
                blob_id: format!("sha256-{}", "a".repeat(64)),
                byte_len: 1234,
            },
        );
        let blob_dto: MessageAttachmentDto = serde_json::from_value(
            serde_json::to_value(MessageAttachmentDto::from(&blob_attachment)).unwrap(),
        )
        .unwrap();
        assert_eq!(MessageAttachment::from(blob_dto), blob_attachment);
        let replace_text = HandlerResult::from(UserMessageEnvelopeResult::ReplaceText {
            text: "wrapped".into(),
        });
        assert!(matches!(
            UserMessageEnvelopeResult::try_from(&replace_text).unwrap(),
            UserMessageEnvelopeResult::ReplaceText { ref text } if text == "wrapped"
        ));

        let rewrite_wire = HandlerResult::from(ProviderRequestEffect::Composite(vec![
            ProviderRequestEffect::OverrideModel {
                profile_name: "fast".into(),
                model_id: "mini".into(),
            },
            ProviderRequestEffect::OverrideMaxOutputTokens {
                max_output_tokens: 256,
            },
            ProviderRequestEffect::ReplaceTools {
                tools: vec![ToolDefinition {
                    name: "read".into(),
                    description: "read file".into(),
                    parameters: json!({ "type": "object" }),
                    strict: false,
                    origin: astrcode_extension_sdk::tool::ToolOrigin::Bundled,
                }],
            },
        ]));
        let parsed_rewrite = ProviderRequestEffect::try_from(&rewrite_wire).unwrap();
        assert!(provider_request_effect_requires_rewrite_feature(
            &parsed_rewrite
        ));

        let retry_wire = HandlerResult::from(ProviderRequestErrorEffect::RetryWithEffect(
            ProviderRequestEffect::OverrideModel {
                profile_name: "backup".into(),
                model_id: "fallback".into(),
            },
        ));
        assert!(matches!(
            ProviderRequestErrorEffect::try_from(&retry_wire).unwrap(),
            ProviderRequestErrorEffect::RetryWithEffect(ProviderRequestEffect::OverrideModel {
                ref model_id,
                ..
            }) if model_id == "fallback"
        ));
    }

    #[test]
    fn composite_provider_effect_caps_recursion_depth_and_ask_rejects_unknown_fields() {
        let mut nested = HandlerResult::ok();
        for _ in 0..MAX_COMPOSITE_EFFECT_DEPTH {
            nested =
                HandlerResult::effect(HandlerEffect::Composite, json!({ "effects": [nested] }));
        }
        assert!(ProviderRequestEffect::try_from(&nested).is_ok());

        let too_deep =
            HandlerResult::effect(HandlerEffect::Composite, json!({ "effects": [nested] }));
        let err = ProviderRequestEffect::try_from(&too_deep).unwrap_err();
        assert!(err.to_string().contains("maximum nesting depth"));

        let ask_with_extra = HandlerResult::effect(
            HandlerEffect::Ask,
            json!({ "prompt": "confirm?", "rule_key": "k", "extra": true }),
        );
        assert!(PreToolUseResult::try_from(&ask_with_extra).is_err());
    }

    #[test]
    fn after_provider_response_accepts_only_ok_effect() {
        assert!(decode_after_provider_response_result(&HandlerResult::ok()).is_ok());
        for rejected in [
            HandlerResult::effect(HandlerEffect::Block, json!({ "reason": "no" })),
            HandlerResult::effect(HandlerEffect::ReplaceMessages, json!({ "messages": [] })),
            HandlerResult::effect(HandlerEffect::AppendMessages, json!({ "messages": [] })),
        ] {
            assert!(
                decode_after_provider_response_result(&rejected).is_err(),
                "after_provider_response must reject {:?}",
                rejected.effect
            );
        }
    }
}
