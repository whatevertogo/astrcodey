//! S5R handler identity construction and wire-result translation.

use astrcode_extension_sdk::{
    extension::{
        CommandCompletions, ContinueAfterStopResult, ExtensionCommandResult, ExtensionError,
        ExtensionHttpResponse, HookResult, PostToolUseResult, PreCompactResult, PreToolUseResult,
        PreparedProviderContribution, PromptContributions, ProviderRequestEffect,
        ProviderRequestErrorEffect, ToolInputTransformResult, UserMessageEnvelopeResult,
    },
    tool::ToolResult,
};
use astrcode_s5r_runtime::{
    s5r::hooks::{
        decode_after_provider_response_result, decode_post_compact_result,
        provider_contribution_from_wire, provider_request_effect_requires_rewrite_feature,
    },
    wire::{HandlerEffect, HandlerId, HandlerKind, HandlerResult, ToolOutcome},
};

pub(crate) fn parse_http_response(
    resp: &HandlerResult,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    if resp.effect != HandlerEffect::HttpResponse {
        return Err(ExtensionError::Internal(format!(
            "expected http_response effect, got {:?}",
            resp.effect
        )));
    }
    resp.decode_data()
        .map_err(|error| ExtensionError::Internal(format!("parse HTTP response: {error}")))
}

pub(crate) fn parse_provider_contribution(
    resp: &HandlerResult,
) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
    provider_contribution_from_wire(resp)
}

pub(crate) fn handler_id(
    extension_id: &str,
    kind: HandlerKind,
    name: &str,
) -> Result<HandlerId, ExtensionError> {
    HandlerId::new(extension_id, kind, name).map_err(ExtensionError::Internal)
}

pub(crate) fn parse_tool_result(resp: &HandlerResult) -> Result<ToolResult, ExtensionError> {
    match resp.effect {
        HandlerEffect::ToolOutcome => {
            let outcome: ToolOutcome = resp
                .decode_data()
                .map_err(|e| ExtensionError::Internal(format!("parse tool_outcome: {e}")))?;
            Ok(ToolResult::text(
                outcome.content,
                outcome.is_error,
                outcome.metadata,
            ))
        },
        effect => Err(unexpected_effect("tool", effect)),
    }
}

pub(crate) fn parse_command_result(
    resp: &HandlerResult,
) -> Result<ExtensionCommandResult, ExtensionError> {
    if resp.effect != HandlerEffect::Ok {
        return Err(unexpected_effect("command", resp.effect));
    }
    resp.decode_data()
        .map_err(|e| ExtensionError::Internal(format!("parse command result: {e}")))
}

pub(crate) fn parse_command_completions(
    resp: &HandlerResult,
) -> Result<CommandCompletions, ExtensionError> {
    if resp.effect != HandlerEffect::Ok {
        return Err(unexpected_effect("command_complete", resp.effect));
    }
    resp.decode_data()
        .map_err(|error| ExtensionError::Internal(format!("parse command completions: {error}")))
}

pub(crate) fn parse_pre_tool_use_result(
    resp: &HandlerResult,
) -> Result<PreToolUseResult, ExtensionError> {
    PreToolUseResult::try_from(resp)
}

pub(crate) fn parse_tool_input_transform_result(
    resp: &HandlerResult,
) -> Result<ToolInputTransformResult, ExtensionError> {
    ToolInputTransformResult::try_from(resp)
}

pub(crate) fn parse_post_tool_use_result(
    resp: &HandlerResult,
) -> Result<PostToolUseResult, ExtensionError> {
    PostToolUseResult::try_from(resp)
}

pub(crate) fn parse_after_provider_response_result(
    resp: &HandlerResult,
) -> Result<(), ExtensionError> {
    decode_after_provider_response_result(resp)
}

pub(crate) fn parse_before_provider_request_effect(
    resp: &HandlerResult,
    allow_rewrite: bool,
) -> Result<ProviderRequestEffect, ExtensionError> {
    let effect = ProviderRequestEffect::try_from(resp)?;
    if !allow_rewrite && provider_request_effect_requires_rewrite_feature(&effect) {
        tracing::warn!(
            effect = ?resp.effect,
            "s5r before_provider_request returned rewrite effect without negotiated provider_rewrite_v1"
        );
        return Err(ExtensionError::Internal(
            "before_provider_request rewrite effect requires negotiated provider_rewrite_v1".into(),
        ));
    }
    Ok(effect)
}

pub(crate) fn parse_provider_request_error_effect(
    resp: &HandlerResult,
) -> Result<ProviderRequestErrorEffect, ExtensionError> {
    ProviderRequestErrorEffect::try_from(resp)
}

pub(crate) fn parse_user_message_envelope_result(
    resp: &HandlerResult,
) -> Result<UserMessageEnvelopeResult, ExtensionError> {
    UserMessageEnvelopeResult::try_from(resp)
}

pub(crate) fn parse_continue_after_stop_result(
    resp: &HandlerResult,
) -> Result<ContinueAfterStopResult, ExtensionError> {
    ContinueAfterStopResult::try_from(resp)
}

pub(crate) fn parse_prompt_build_result(
    resp: &HandlerResult,
) -> Result<PromptContributions, ExtensionError> {
    PromptContributions::try_from(resp)
}

pub(crate) fn parse_pre_compact_result(
    resp: &HandlerResult,
) -> Result<PreCompactResult, ExtensionError> {
    PreCompactResult::try_from(resp)
}

pub(crate) fn parse_post_compact_result(resp: &HandlerResult) -> Result<(), ExtensionError> {
    decode_post_compact_result(resp)
}

pub(crate) fn parse_lifecycle_result(resp: &HandlerResult) -> Result<HookResult, ExtensionError> {
    HookResult::try_from(resp)
}

fn unexpected_effect(handler: &str, effect: HandlerEffect) -> ExtensionError {
    ExtensionError::Internal(format!(
        "unexpected {effect:?} effect from {handler} handler"
    ))
}

#[cfg(test)]
mod tests {
    use astrcode_core::hooks::PreparedProviderEffect;

    use super::*;

    #[test]
    fn handler_results_keep_transform_and_admission_effects_disjoint_and_strict() {
        let missing_reason = HandlerResult::effect(HandlerEffect::Block, serde_json::json!({}));
        let invalid_reason =
            HandlerResult::effect(HandlerEffect::Block, serde_json::json!({"reason": false}));
        let missing_messages =
            HandlerResult::effect(HandlerEffect::AppendMessages, serde_json::json!({}));
        let ask = HandlerResult::effect(
            HandlerEffect::Ask,
            serde_json::json!({"prompt": "approve", "rule_key": "dangerous"}),
        );
        let replace = HandlerResult::effect(
            HandlerEffect::ReplaceToolInput,
            serde_json::json!({"tool_input": {"canonical": true}}),
        );
        let contribution = HandlerResult::effect(
            HandlerEffect::ProviderContribution,
            serde_json::json!({
                "contribution_id": "pending-1",
                "effect": {"message_effect": "unchanged"}
            }),
        );
        let invalid_contribution = HandlerResult::effect(
            HandlerEffect::ProviderContribution,
            serde_json::json!({
                "settlement": "transient",
                "effect": {"message_effect": "unchanged"}
            }),
        );
        let compact = HandlerResult::effect(
            HandlerEffect::CompactContributions,
            serde_json::json!({
                "instructions": ["preserve the plan"],
                "retained_context": [
                    {"kind": "note", "title": "Plan", "body": "typed boundary"},
                    {"kind": "file", "path": "src/lib.rs", "content": "fresh"}
                ]
            }),
        );
        let incomplete_compact = HandlerResult::effect(
            HandlerEffect::CompactContributions,
            serde_json::json!({"instructions": []}),
        );
        let post_with_data =
            HandlerResult::effect(HandlerEffect::Ok, serde_json::json!({"ignored": true}));

        assert!(parse_pre_tool_use_result(&missing_reason).is_err());
        assert!(parse_lifecycle_result(&invalid_reason).is_err());
        assert!(parse_before_provider_request_effect(&missing_messages, true).is_err());
        assert!(parse_after_provider_response_result(&HandlerResult::ok()).is_ok());
        assert!(parse_after_provider_response_result(&ask).is_err());
        assert!(parse_tool_result(&HandlerResult::ok()).is_err());
        assert!(matches!(
            parse_pre_tool_use_result(&ask),
            Ok(PreToolUseResult::Ask { prompt, rule_key })
                if prompt == "approve" && rule_key.as_deref() == Some("dangerous")
        ));
        assert!(matches!(
            parse_tool_input_transform_result(&replace),
            Ok(ToolInputTransformResult::Replace { tool_input })
                if tool_input == serde_json::json!({"canonical": true})
        ));
        assert!(parse_pre_tool_use_result(&replace).is_err());
        assert!(parse_tool_input_transform_result(&ask).is_err());
        let (contribution_id, effect) = parse_provider_contribution(&contribution)
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(contribution_id.as_str(), "pending-1");
        assert!(matches!(effect, PreparedProviderEffect::Unchanged));
        assert!(parse_provider_contribution(&invalid_contribution).is_err());
        assert!(matches!(
            parse_pre_compact_result(&compact),
            Ok(PreCompactResult::Contributions(contributions))
                if contributions.instructions == ["preserve the plan"]
                    && contributions.retained_context.len() == 2
        ));
        assert!(parse_pre_compact_result(&incomplete_compact).is_err());
        assert!(parse_pre_compact_result(&post_with_data).is_err());
        assert!(parse_post_compact_result(&HandlerResult::ok()).is_ok());
        assert!(parse_post_compact_result(&post_with_data).is_err());
        assert!(parse_post_compact_result(&compact).is_err());

        let override_model = HandlerResult::from(ProviderRequestEffect::OverrideModel {
            profile_name: "fast".into(),
            model_id: "mini".into(),
        });
        assert!(parse_before_provider_request_effect(&override_model, false).is_err());
        assert!(matches!(
            parse_before_provider_request_effect(&override_model, true).unwrap(),
            ProviderRequestEffect::OverrideModel { ref model_id, .. } if model_id == "mini"
        ));
    }
}
