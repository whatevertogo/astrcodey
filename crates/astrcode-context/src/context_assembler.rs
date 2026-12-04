use std::sync::Arc;

use astrcode_core::llm::{LlmMessage, ModelLimits};

use crate::{
    ContextSettings,
    token_budget::{
        PromptTokenSnapshot, build_prompt_snapshot, compact_threshold_tokens, estimate_turn_growth,
        should_compact, should_compact_predictive,
    },
};

/// 一次 provider request 的上下文准备输入。
///
/// `model_limits` 由调用方按请求传入，避免切换模型后沿用旧窗口。
#[derive(Debug, Clone)]
pub struct ContextPrepareInput<'a> {
    /// 不包含 system prompt 的可见对话消息。
    pub messages: &'a [Arc<LlmMessage>],
    /// 已组装好的 system prompt，仅参与 token 估算。
    pub system_prompt: Option<&'a str>,
    pub model_limits: ModelLimits,
    /// provider 返回的 input token 统计；缺失时回退本地估算。
    pub provider_input_tokens: Option<usize>,
}

fn build_input_token_snapshot(
    settings: &ContextSettings,
    input: &ContextPrepareInput<'_>,
) -> PromptTokenSnapshot {
    if let Some(context_tokens) = input.provider_input_tokens {
        return PromptTokenSnapshot {
            context_tokens,
            threshold_tokens: compact_threshold_tokens(
                input.model_limits.max_input_tokens,
                settings.compact_threshold_percent,
            ),
            max_input_tokens: input.model_limits.max_input_tokens,
            max_output_tokens: input.model_limits.max_output_tokens,
        };
    }
    build_prompt_snapshot(
        input.messages,
        input.system_prompt,
        input.model_limits.clone(),
        settings.compact_threshold_percent,
    )
}

pub fn should_auto_compact(settings: &ContextSettings, input: &ContextPrepareInput<'_>) -> bool {
    let snapshot = build_input_token_snapshot(settings, input);
    should_compact(snapshot)
        || (settings.predictive_compact_enabled
            && should_compact_predictive(
                snapshot,
                estimate_turn_growth(
                    input.messages.iter().map(|message| message.as_ref()),
                    settings.predictive_compact_baseline_growth_tokens,
                ),
                input.model_limits.clone(),
            ))
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::ModelLimits;

    use super::*;

    #[test]
    fn auto_compact_honors_provider_input_tokens() {
        let settings = ContextSettings::default();
        let messages = [LlmMessage::user("hello")].map(Arc::new);
        let input = |provider_input_tokens| ContextPrepareInput {
            messages: &messages,
            system_prompt: Some("current system"),
            model_limits: ModelLimits {
                max_input_tokens: 10_000,
                max_output_tokens: 1_024,
            },
            provider_input_tokens,
        };

        assert!(!should_auto_compact(&settings, &input(Some(4_200))));
        assert!(should_auto_compact(&settings, &input(Some(9_500))));
    }

    #[test]
    fn auto_compact_uses_limits_from_each_request() {
        let settings = ContextSettings::default();
        let messages = vec![
            LlmMessage::user("old user ".repeat(400)),
            LlmMessage::assistant("old answer ".repeat(400)),
            LlmMessage::user("current"),
        ]
        .into_iter()
        .map(Arc::new)
        .collect::<Vec<_>>();
        let input = |max_input_tokens| ContextPrepareInput {
            messages: &messages,
            system_prompt: None,
            model_limits: ModelLimits {
                max_input_tokens,
                max_output_tokens: 1_024,
            },
            provider_input_tokens: None,
        };

        assert!(!should_auto_compact(&settings, &input(200_000)));
        assert!(should_auto_compact(&settings, &input(100)));
    }
}
