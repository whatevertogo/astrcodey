//! 持久事件、实时事件及其信封类型。

mod envelope;
mod fingerprint;
mod ingress;
mod outcome;
mod payload;

pub use envelope::{
    DurableEvent, EVENT_FORMAT_VERSION, Event, EventEnvelope, EventPayload, LiveEvent, Phase,
    StoredEvent, ToolOutputStream,
};
pub use fingerprint::{
    CanonicalJson, Fnv1a64, rendered_system_prompt_fingerprint, transcript_prefix_fingerprint,
};
pub use ingress::{EventDeliveryReceipt, EventPublisher, EventSendError, EventSender};
pub use outcome::{
    AgentSessionOutcome, AssistantAttemptOutcome, CompactionOutcome, StepEndReason,
    ToolCallOutcome, TurnCompletionReason, TurnEndReason,
};
pub use payload::{
    AssistantDelta, CompactionDetails, CustomEventAudience, DurableEventPayload,
    LegacyCustomEventData, LiveEventPayload, ParentSessionRef, SessionStarted,
    TranscriptRewriteReason,
};
use serde::{Deserialize, Serialize};

use crate::llm::LlmMessage;

/// Provider 用量覆盖的 transcript 前缀，可随 fork 一起持久化。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextTokenAnchor {
    pub context_tokens: usize,
    pub model_context_window: usize,
    pub covered_message_count: usize,
}

/// 按 KV-cache 稳定性分组渲染后的结构化 system prompt。
///
/// 直接区分稳定前缀与动态后缀，消除先拼接成纯文本再靠标题反解析的往返。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RenderedSystemPrompt {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stable: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dynamic: String,
}

impl RenderedSystemPrompt {
    pub fn new(stable: impl Into<String>, dynamic: impl Into<String>) -> Self {
        Self {
            stable: stable.into(),
            dynamic: dynamic.into(),
        }
    }

    pub fn dynamic_only(dynamic: impl Into<String>) -> Self {
        Self {
            stable: String::new(),
            dynamic: dynamic.into(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.stable.trim().is_empty() && self.dynamic.trim().is_empty()
    }

    /// 渲染为面向 provider 的 system messages（稳定前缀在前，动态后缀在后）。
    pub fn to_system_messages(&self) -> Vec<LlmMessage> {
        let mut messages = Vec::with_capacity(2);
        if !self.stable.trim().is_empty() {
            messages.push(LlmMessage::system(&self.stable));
        }
        if !self.dynamic.trim().is_empty() {
            messages.push(LlmMessage::system(&self.dynamic));
        }
        messages
    }

    /// 面向日志、检查接口与人类可读快照的合并文本表示。
    pub fn combined_text(&self) -> String {
        match (
            self.stable.trim().is_empty(),
            self.dynamic.trim().is_empty(),
        ) {
            (true, true) => String::new(),
            (false, true) => self.stable.clone(),
            (true, false) => self.dynamic.clone(),
            (false, false) => format!("{}\n\n{}", self.stable, self.dynamic),
        }
    }

    pub fn fingerprint(&self) -> String {
        rendered_system_prompt_fingerprint(self)
    }
}

/// 持久化的 system prompt 及其恢复语义。
///
/// 指纹由 [`RenderedSystemPrompt::fingerprint`] 确定性派生，不单独冗余存储，避免脱节。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersistedSystemPrompt {
    pub prompt: RenderedSystemPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_system_prompt: Option<String>,
    pub source: SystemPromptSource,
}

impl PersistedSystemPrompt {
    pub fn new(
        prompt: RenderedSystemPrompt,
        extra_system_prompt: Option<String>,
        source: SystemPromptSource,
    ) -> Self {
        Self {
            prompt,
            extra_system_prompt,
            source,
        }
    }

    pub fn fingerprint(&self) -> String {
        self.prompt.fingerprint()
    }

    pub fn combined_text(&self) -> String {
        self.prompt.combined_text()
    }
}

/// system prompt 的生命周期来源。
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SystemPromptSource {
    #[default]
    Native,
    Inherited,
}

#[cfg(test)]
mod tests;
