//! Successful `handler.invoke` output and continuation wire contracts.

use astrcode_extension_sdk::{
    extension::{CustomEventDisposition, ExtensionError},
    llm::LlmMessage,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandlerEffect {
    Ok,
    ToolOutcome,
    ToolPlan,
    Block,
    Ask,
    ReplaceToolInput,
    ReplaceText,
    AppendText,
    ReplaceMessages,
    AppendMessages,
    OverrideModel,
    ReplaceTools,
    OverrideMaxOutputTokens,
    Composite,
    ProviderContribution,
    Retry,
    RetryWithEffect,
    ContinueOneStep,
    PromptContributions,
    CompactContributions,
    HttpResponse,
    CustomEventAck,
    CustomEventRetry,
    CustomEventDeadLetter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "message_effect", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderContributionEffect {
    Unchanged {},
    ReplaceMessages { messages: Vec<LlmMessage> },
    AppendMessages { messages: Vec<LlmMessage> },
}

/// Strict S5R result data for the provider-contribution prepare phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderContributionData {
    pub contribution_id: String,
    pub effect: ProviderContributionEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// UI-facing result metadata (e.g. presentation intent); not part of the LLM prompt.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub metadata: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandlerResult {
    pub effect: HandlerEffect,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomEventReasonData {
    #[serde(default)]
    reason: Option<String>,
}

impl HandlerResult {
    pub fn ok() -> Self {
        Self {
            effect: HandlerEffect::Ok,
            data: Value::Null,
        }
    }

    pub fn effect(effect: HandlerEffect, data: Value) -> Self {
        Self { effect, data }
    }

    pub fn decode_data<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        T::deserialize(&self.data)
    }
}

impl From<CustomEventDisposition> for HandlerResult {
    fn from(disposition: CustomEventDisposition) -> Self {
        match disposition {
            CustomEventDisposition::Ack => Self::effect(HandlerEffect::CustomEventAck, Value::Null),
            CustomEventDisposition::Retry { reason } => Self::effect(
                HandlerEffect::CustomEventRetry,
                serde_json::json!({ "reason": reason }),
            ),
            CustomEventDisposition::DeadLetter { reason } => Self::effect(
                HandlerEffect::CustomEventDeadLetter,
                serde_json::json!({ "reason": reason }),
            ),
        }
    }
}

impl TryFrom<&HandlerResult> for CustomEventDisposition {
    type Error = ExtensionError;

    fn try_from(result: &HandlerResult) -> Result<Self, Self::Error> {
        let decode_reason = |default_reason: &str| -> Result<String, ExtensionError> {
            let reason = if result.data.is_null() {
                None
            } else {
                result
                    .decode_data::<CustomEventReasonData>()
                    .map_err(|error| {
                        ExtensionError::Internal(format!(
                            "parse {:?} custom event payload: {error}",
                            result.effect
                        ))
                    })?
                    .reason
            };
            Ok(reason.unwrap_or_else(|| default_reason.to_owned()))
        };
        match result.effect {
            HandlerEffect::CustomEventAck => Ok(Self::Ack),
            HandlerEffect::CustomEventRetry => Ok(Self::retry(decode_reason(
                "custom event handler requested redelivery",
            )?)),
            HandlerEffect::CustomEventDeadLetter => Ok(Self::dead_letter(decode_reason(
                "custom event handler requested dead-lettering",
            )?)),
            effect => Err(ExtensionError::Internal(format!(
                "unexpected {effect:?} effect from custom event handler"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handler_effect_contract_is_strict() {
        assert!(
            serde_json::from_value::<HandlerResult>(serde_json::json!({
                "effect": "ok",
                "unexpected": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ToolOutcome>(serde_json::json!({
                "content": "done",
                "is_error": false,
                "kind": "text"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ProviderContributionData>(serde_json::json!({
                "contribution_id": "pending-1",
                "effect": {
                    "message_effect": "append_messages"
                }
            }))
            .is_err(),
            "message-bearing effects require messages"
        );
        assert!(
            serde_json::from_value::<ProviderContributionData>(serde_json::json!({
                "contribution_id": "pending-1",
                "effect": {
                    "message_effect": "unchanged",
                    "messages": []
                }
            }))
            .is_err(),
            "unchanged cannot carry a parallel messages field"
        );
    }

    #[test]
    fn custom_event_dispositions_map_to_handler_effects() {
        assert_eq!(
            HandlerResult::from(CustomEventDisposition::Ack).effect,
            HandlerEffect::CustomEventAck
        );
        let retry = HandlerResult::from(CustomEventDisposition::retry("transient"));
        assert_eq!(retry.effect, HandlerEffect::CustomEventRetry);
        assert_eq!(retry.data["reason"], "transient");

        let dead_letter = HandlerResult::from(CustomEventDisposition::dead_letter("permanent"));
        assert_eq!(dead_letter.effect, HandlerEffect::CustomEventDeadLetter);
        assert_eq!(dead_letter.data["reason"], "permanent");

        let default_retry = CustomEventDisposition::try_from(&HandlerResult::effect(
            HandlerEffect::CustomEventRetry,
            Value::Null,
        ))
        .unwrap();
        assert_eq!(
            default_retry,
            CustomEventDisposition::retry("custom event handler requested redelivery")
        );

        let default_dead_letter = CustomEventDisposition::try_from(&HandlerResult::effect(
            HandlerEffect::CustomEventDeadLetter,
            Value::Null,
        ))
        .unwrap();
        assert_eq!(
            default_dead_letter,
            CustomEventDisposition::dead_letter("custom event handler requested dead-lettering")
        );

        let extra_field = HandlerResult::effect(
            HandlerEffect::CustomEventDeadLetter,
            serde_json::json!({ "reason": "bad", "extra": 1 }),
        );
        assert!(CustomEventDisposition::try_from(&extra_field).is_err());
    }
}
