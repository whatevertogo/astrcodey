use std::sync::Arc;

use astrcode_core::llm::{LlmMessage, ModelLimits};

use crate::{
    ContextSettings,
    token_budget::{
        PromptTokenSnapshot, compact_threshold_tokens, estimate_turn_growth, should_compact,
        should_compact_predictive,
    },
};

pub fn should_auto_compact(
    settings: &ContextSettings,
    messages: &[Arc<LlmMessage>],
    model_limits: &ModelLimits,
    input_tokens: usize,
) -> bool {
    let snapshot = PromptTokenSnapshot {
        context_tokens: input_tokens,
        threshold_tokens: compact_threshold_tokens(
            model_limits.max_input_tokens,
            settings.compact_threshold_percent,
        ),
        max_input_tokens: model_limits.max_input_tokens,
    };
    should_compact(snapshot)
        || (settings.predictive_compact_enabled
            && should_compact_predictive(
                snapshot,
                estimate_turn_growth(
                    messages.iter().map(Arc::as_ref),
                    settings.predictive_compact_baseline_growth_tokens,
                ),
            ))
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::ModelLimits;

    use super::*;

    #[test]
    fn auto_compact_honors_input_tokens_and_request_limits() {
        let settings = ContextSettings::default();
        let messages = [LlmMessage::user("hello")].map(Arc::new);
        let limits = ModelLimits {
            max_input_tokens: 10_000,
            max_output_tokens: 1_024,
        };

        assert!(!should_auto_compact(&settings, &messages, &limits, 4_200));
        assert!(should_auto_compact(&settings, &messages, &limits, 9_500));
    }
}
