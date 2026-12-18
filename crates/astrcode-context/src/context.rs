use std::sync::Arc;

use astrcode_core::{
    event::ContextTokenAnchor,
    llm::{
        LlmError, LlmMessage, SharedTranscriptMessage, TranscriptMessage, TranscriptMessageOrigin,
        provider_transcript_messages, provider_transcript_shared,
        provider_transcript_shared_messages, provider_transcript_shared_messages_with_prefix,
        provider_transcript_shared_with_prefix, provider_visible_shared_messages,
    },
    types::MessageId,
};

use crate::{
    compaction::{ToolResultPrunePolicy, prune_tool_results_before},
    prompt_engine::system_messages_from_prompt,
    token_estimate::estimate_provider_message_tokens,
};

/// 同一 durable revision 下的完整 provider context。
///
/// Compact candidate 从该 snapshot 生成；提交时 `source_seq` 用于保留之后到达的 transcript tail。
///
/// `origins` 与 `messages` 等长平行存储,避免 transcript 元数据导致消息双份存放。
///
/// `messages` 经 `Arc` 与读模型共享,构造后不可变;请求组装只 clone `Arc` 指针,
/// 不复制消息体。
#[derive(Debug, Clone)]
pub struct ContextSnapshot {
    pub source_seq: u64,
    system_prompt: String,
    system_messages: Arc<[Arc<LlmMessage>]>,
    messages: Vec<Arc<LlmMessage>>,
    message_ids: Vec<Option<MessageId>>,
    origins: Vec<Option<TranscriptMessageOrigin>>,
    input_token_anchor: Option<ContextTokenAnchor>,
}

fn build_shared_system_messages(system_prompt: &str) -> Arc<[Arc<LlmMessage>]> {
    system_messages_from_prompt(system_prompt)
        .into_iter()
        .map(Arc::new)
        .collect()
}

fn shared_messages_eq(lhs: &[Arc<LlmMessage>], rhs: &[Arc<LlmMessage>]) -> bool {
    lhs.len() == rhs.len()
        && lhs
            .iter()
            .zip(rhs)
            .all(|(a, b)| Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref())
}

impl ContextSnapshot {
    pub fn new(source_seq: u64, system_prompt: String, messages: Vec<LlmMessage>) -> Self {
        Self::from_transcript(
            source_seq,
            system_prompt,
            messages.into_iter().map(TranscriptMessage::plain).collect(),
        )
    }

    pub fn from_transcript(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<TranscriptMessage>,
    ) -> Self {
        let system_messages = build_shared_system_messages(&system_prompt);
        let normalized = provider_transcript_messages(messages);
        let mut shared_messages = Vec::with_capacity(normalized.len());
        let mut message_ids = Vec::with_capacity(normalized.len());
        let mut origins = Vec::with_capacity(normalized.len());
        for entry in normalized {
            shared_messages.push(Arc::new(entry.message));
            message_ids.push(entry.message_id);
            origins.push(entry.origin);
        }
        Self {
            source_seq,
            system_prompt,
            system_messages,
            messages: shared_messages,
            message_ids,
            origins,
            input_token_anchor: None,
        }
    }

    /// 从读模型的共享 transcript 构建;与 [`Self::from_transcript`] 走同一归一化,
    /// 消息体经 `Arc` 零拷贝复用。
    pub fn from_shared_transcript(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<SharedTranscriptMessage>,
    ) -> Self {
        Self::from_normalized_shared(
            source_seq,
            system_prompt,
            provider_transcript_shared_messages(messages),
        )
    }

    /// 从读模型的共享 transcript 构建，并同步映射原始前 `raw_prefix_len` 条消息对应的
    /// 归一化前缀长度，避免调用方对前缀再做一次全量归一化。
    pub fn from_shared_transcript_with_prefix(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<SharedTranscriptMessage>,
        raw_prefix_len: usize,
    ) -> (Self, usize) {
        let (normalized, covered_prefix_len) =
            provider_transcript_shared_messages_with_prefix(messages, raw_prefix_len);
        (
            Self::from_normalized_shared(source_seq, system_prompt, normalized),
            covered_prefix_len,
        )
    }

    /// 仅携带共享 `Arc<LlmMessage>` 的轻量快照构造（跳过 `message_id`/`origin` 克隆），
    /// 供不需要 durable 尾部元数据回写的普通请求准备路径使用。
    pub fn from_shared_messages(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<Arc<LlmMessage>>,
    ) -> Self {
        Self::from_normalized_messages(
            source_seq,
            system_prompt,
            provider_transcript_shared(messages),
        )
    }

    /// [`Self::from_shared_messages`] 的前缀映射版本。
    pub fn from_shared_messages_with_prefix(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<Arc<LlmMessage>>,
        raw_prefix_len: usize,
    ) -> (Self, usize) {
        let (normalized, covered_prefix_len) =
            provider_transcript_shared_with_prefix(messages, raw_prefix_len);
        (
            Self::from_normalized_messages(source_seq, system_prompt, normalized),
            covered_prefix_len,
        )
    }

    fn from_normalized_messages(
        source_seq: u64,
        system_prompt: String,
        messages: Vec<Arc<LlmMessage>>,
    ) -> Self {
        let system_messages = build_shared_system_messages(&system_prompt);
        Self {
            source_seq,
            system_prompt,
            system_messages,
            messages,
            message_ids: Vec::new(),
            origins: Vec::new(),
            input_token_anchor: None,
        }
    }

    fn from_normalized_shared(
        source_seq: u64,
        system_prompt: String,
        normalized: Vec<SharedTranscriptMessage>,
    ) -> Self {
        let system_messages = build_shared_system_messages(&system_prompt);
        let mut messages = Vec::with_capacity(normalized.len());
        let mut message_ids = Vec::with_capacity(normalized.len());
        let mut origins = Vec::with_capacity(normalized.len());
        for entry in normalized {
            messages.push(entry.message);
            message_ids.push(entry.message_id);
            origins.push(entry.origin);
        }
        Self {
            source_seq,
            system_prompt,
            system_messages,
            messages,
            message_ids,
            origins,
            input_token_anchor: None,
        }
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn messages(&self) -> &[Arc<LlmMessage>] {
        &self.messages
    }

    pub fn into_messages(self) -> Vec<Arc<LlmMessage>> {
        self.messages
    }

    /// 返回 compact 原样保留的 provider transcript 尾部及其 durable 元数据。
    pub fn retained_transcript_messages(
        &self,
        retained_messages: &[LlmMessage],
    ) -> Option<Vec<TranscriptMessage>> {
        let start = self.messages.len().checked_sub(retained_messages.len())?;
        if self.message_ids.len() != self.messages.len()
            || self.origins.len() != self.messages.len()
        {
            return None;
        }
        if self.messages[start..]
            .iter()
            .map(|message| message.as_ref())
            .ne(retained_messages.iter())
        {
            return None;
        }
        Some(
            self.messages[start..]
                .iter()
                .zip(&self.message_ids[start..])
                .zip(&self.origins[start..])
                .map(|((message, message_id), origin)| TranscriptMessage {
                    message: (**message).clone(),
                    message_id: message_id.clone(),
                    origin: *origin,
                })
                .collect(),
        )
    }

    /// 绑定 provider usage 覆盖的 transcript 前缀。
    pub fn with_input_token_anchor(
        mut self,
        context_tokens: usize,
        model_context_window: usize,
        covered_message_count: usize,
    ) -> Self {
        if covered_message_count <= self.messages.len() {
            self.input_token_anchor = Some(ContextTokenAnchor {
                context_tokens,
                model_context_window,
                covered_message_count,
            });
        }
        self
    }

    /// 将本 snapshot 已归一化的 transcript 与当前 system prompt 组装为完整 provider 请求。
    ///
    /// `self.system_messages` 与 `self.messages` 均在构造时保证满足 provider 可见性不变式，
    /// 直接拼装即可，无需二次扫描。
    pub fn own_request_messages(&self) -> Vec<Arc<LlmMessage>> {
        let mut request = Vec::with_capacity(
            self.system_messages
                .len()
                .saturating_add(self.messages.len()),
        );
        request.extend(self.system_messages.iter().cloned());
        request.extend(self.messages.iter().cloned());
        request
    }

    /// 对 `cutoff` 之前的旧超大工具结果做确定性剪枝。
    ///
    /// 仅改写 `ToolResult` 文本内容，保持角色与 tool-call 配对不变，因此剪枝结果仍满足
    /// provider 可见性不变式；实际发生剪枝时返回清除旧 `input_token_anchor` 的新快照，
    /// 未改写任何消息时返回 `None`。
    pub fn with_pruned_tool_results(
        &self,
        cutoff: usize,
        policy: &ToolResultPrunePolicy,
    ) -> (Option<Self>, usize, usize) {
        let report = prune_tool_results_before(&self.messages, cutoff, policy);
        if report.pruned_count == 0 {
            return (None, 0, 0);
        }
        let pruned = Self {
            source_seq: self.source_seq,
            system_prompt: self.system_prompt.clone(),
            system_messages: Arc::clone(&self.system_messages),
            messages: report.messages,
            message_ids: self.message_ids.clone(),
            origins: self.origins.clone(),
            input_token_anchor: None,
        };
        (Some(pruned), report.pruned_count, report.chars_saved)
    }

    /// 将可见 transcript 与当前 system prompt 组装为完整 provider 请求。
    pub fn request_messages(&self, messages: Vec<Arc<LlmMessage>>) -> Vec<Arc<LlmMessage>> {
        let mut request =
            Vec::with_capacity(self.system_messages.len().saturating_add(messages.len()));
        request.extend(self.system_messages.iter().cloned());
        request.extend(messages);
        provider_visible_shared_messages(request)
    }

    fn estimate_with_anchor<'a>(
        &self,
        model_context_window: usize,
        trailing_for_anchor: impl FnOnce(&ContextTokenAnchor) -> Option<&'a [Arc<LlmMessage>]>,
        full_estimate: impl FnOnce() -> usize,
    ) -> usize {
        let Some(anchor) = &self.input_token_anchor else {
            return full_estimate();
        };
        if anchor.model_context_window != model_context_window {
            return full_estimate();
        }
        let Some(trailing_messages) = trailing_for_anchor(anchor) else {
            return full_estimate();
        };
        anchor
            .context_tokens
            .saturating_add(estimate_provider_message_tokens(
                trailing_messages.iter().map(Arc::as_ref),
            ))
    }

    /// 估算由本 snapshot 直接组装的请求的输入 token，不物化请求 Vec。
    ///
    /// 与 [`Self::estimate_input_tokens`] 的锚点快路径等价：请求由 snapshot
    /// 自身构建时前缀必然匹配，跳过物化后的前缀验证。命中 provider usage 锚点时，
    /// 锚点已涵盖 `system_prompt`、`tools` 与已覆盖消息，仅累加新增尾部消息，
    /// 避免把已计入锚点的 `tools_tokens` 重复相加。
    pub fn estimate_own_input_tokens(
        &self,
        tools_tokens: usize,
        model_context_window: usize,
    ) -> usize {
        self.estimate_with_anchor(
            model_context_window,
            |anchor| self.messages.get(anchor.covered_message_count..),
            || {
                estimate_provider_message_tokens(
                    self.system_messages
                        .iter()
                        .chain(self.messages.iter())
                        .map(Arc::as_ref),
                )
                .saturating_add(tools_tokens)
            },
        )
    }

    /// 估算最终 provider 请求输入。优先复用最近 provider usage，仅估算新增尾部消息。
    pub fn estimate_input_tokens(
        &self,
        request_messages: &[Arc<LlmMessage>],
        tools_tokens: usize,
        model_context_window: usize,
    ) -> usize {
        self.estimate_with_anchor(
            model_context_window,
            |anchor| {
                let system_len = self.system_messages.len();
                let covered_messages = self.messages.get(..anchor.covered_message_count)?;
                let prefix_len = system_len.saturating_add(covered_messages.len());
                let request_prefix = request_messages.get(..prefix_len)?;
                // `LlmMessage` 仅实现 `PartialEq`（不含 `Eq`），std 的 `Arc::eq` 不会走指针快路径；
                // 显式用 `Arc::ptr_eq` 短路避免每次都深比较整段历史 JSON。
                if !shared_messages_eq(&request_prefix[..system_len], &self.system_messages)
                    || !shared_messages_eq(&request_prefix[system_len..], covered_messages)
                {
                    return None;
                }
                Some(&request_messages[prefix_len..])
            },
            || {
                estimate_provider_message_tokens(request_messages.iter().map(Arc::as_ref))
                    .saturating_add(tools_tokens)
            },
        )
    }
}

/// compact summary 渲染选项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactSummaryRenderOptions {
    pub transcript_path: Option<String>,
    pub custom_instructions: Vec<String>,
}

pub use astrcode_core::hooks::CompactRetainedContext;

/// 压缩操作的结果。
///
/// 记录压缩前后的 token 数量以及生成的摘要文本。
#[derive(Debug, Clone)]
pub struct CompactResult {
    /// 压缩前的 token 数量。
    pub pre_tokens: usize,
    /// 压缩后的 token 数量。
    pub post_tokens: usize,
    /// 生成的对话摘要。
    pub summary: String,
    /// 压缩掉的可见消息数量。
    pub messages_removed: usize,
    /// 供 provider 使用的合成上下文消息。
    pub summary_messages: Vec<LlmMessage>,
    /// 保留的可见消息尾部。
    pub retained_messages: Vec<LlmMessage>,
    /// compact 前 transcript snapshot 的可读路径。
    pub transcript_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactSkipReason {
    /// 没有任何可压缩消息。
    Empty,
    /// 有消息，但根据当前切分策略没有安全的历史前缀可压缩。
    NothingToCompact,
}

#[derive(Debug)]
pub enum CompactError {
    Skip(CompactSkipReason),
    Parse(String),
    Llm(LlmError),
}

impl std::fmt::Display for CompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skip(reason) => write!(f, "compact skipped: {reason:?}"),
            Self::Parse(error) => write!(f, "compact parse error: {error}"),
            Self::Llm(error) => write!(f, "compact llm error: {error}"),
        }
    }
}

impl std::error::Error for CompactError {}

impl From<CompactSkipReason> for CompactError {
    fn from(value: CompactSkipReason) -> Self {
        Self::Skip(value)
    }
}

impl From<LlmError> for CompactError {
    fn from(value: LlmError) -> Self {
        Self::Llm(value)
    }
}

/// 粗略识别 provider 返回的上下文过长错误。
///
/// 这里故意排除 rate limit / quota 等错误，避免把限流误判为可 compact 重试。
pub fn is_prompt_too_long_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let positive = [
        "prompt too long",
        "context length",
        "maximum context",
        "too many tokens",
        "input is too long",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let negative = ["rate limit", "quota", "throttle", "timeout"]
        .iter()
        .any(|needle| lower.contains(needle));
    positive && !negative
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::{ToolDefinition, ToolOrigin};
    use serde_json::json;

    use super::*;
    use crate::token_estimate::estimate_tool_definition_tokens;

    #[test]
    fn input_estimate_reuses_only_matching_provider_usage_prefix() {
        let shared = |messages: Vec<LlmMessage>| messages.into_iter().map(Arc::new).collect();
        let covered_messages = vec![LlmMessage::user("first"), LlmMessage::assistant("response")];
        let snapshot = ContextSnapshot::new(2, "system".into(), covered_messages)
            .with_input_token_anchor(655_859, 1_000_000, 2);
        let request_messages = snapshot.request_messages(shared(vec![
            LlmMessage::user("first"),
            LlmMessage::assistant("response"),
            LlmMessage::user("tail"),
        ]));
        let tools = vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }];
        let tools_tokens = estimate_tool_definition_tokens(&tools);

        let anchored = snapshot.estimate_input_tokens(&request_messages, tools_tokens, 1_000_000);
        let local = estimate_provider_message_tokens(request_messages.iter().map(Arc::as_ref))
            .saturating_add(tools_tokens);
        assert!(anchored > 655_859);
        assert!(anchored > local);
        // 锚点已涵盖工具定义，不应重复累加 tools_tokens。
        assert_eq!(
            snapshot.estimate_own_input_tokens(tools_tokens, 1_000_000),
            655_859
        );
        assert_eq!(
            snapshot.estimate_input_tokens(&request_messages, tools_tokens, 200_000),
            local
        );

        let changed_prefix = snapshot.request_messages(shared(vec![LlmMessage::user("changed")]));
        assert_eq!(
            snapshot.estimate_input_tokens(&changed_prefix, tools_tokens, 1_000_000),
            estimate_provider_message_tokens(changed_prefix.iter().map(Arc::as_ref))
                .saturating_add(tools_tokens)
        );
    }

    #[test]
    fn own_request_messages_and_pruned_snapshot_preserve_invariants() {
        let big_tool_output = "x".repeat(12_000);
        let assistant_call = Arc::new(LlmMessage {
            role: astrcode_core::llm::LlmRole::Assistant,
            content: vec![astrcode_core::llm::LlmContent::ToolCall {
                provider_call_id: None,
                call_id: "c1".into(),
                name: "read".into(),
                arguments: json!({"path": "a.rs"}),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        });
        let raw_transcript = vec![
            SharedTranscriptMessage {
                message: Arc::new(LlmMessage::user("turn 1")),
                message_id: None,
                origin: None,
            },
            SharedTranscriptMessage {
                message: Arc::clone(&assistant_call),
                message_id: None,
                origin: None,
            },
            SharedTranscriptMessage {
                message: Arc::new(LlmMessage::tool("read", "c1", &big_tool_output, false)),
                message_id: None,
                origin: None,
            },
            SharedTranscriptMessage {
                message: Arc::new(LlmMessage::assistant("done 1")),
                message_id: None,
                origin: None,
            },
            SharedTranscriptMessage {
                message: Arc::new(LlmMessage::user("turn 2")),
                message_id: None,
                origin: None,
            },
        ];

        let (snapshot, covered) = ContextSnapshot::from_shared_transcript_with_prefix(
            5,
            "system".into(),
            raw_transcript,
            4,
        );
        assert_eq!(covered, 4);
        let snapshot = snapshot.with_input_token_anchor(90_000, 200_000, covered);

        let own = snapshot.own_request_messages();
        let normalized = snapshot.request_messages(snapshot.messages().to_vec());
        assert_eq!(own, normalized);
        assert!(
            own[1..]
                .iter()
                .zip(snapshot.messages().iter())
                .all(|(lhs, rhs)| Arc::ptr_eq(lhs, rhs))
        );

        let policy = ToolResultPrunePolicy::default();
        let (no_prune, count, saved) = snapshot.with_pruned_tool_results(1, &policy);
        assert!(no_prune.is_none());
        assert_eq!((count, saved), (0, 0));

        let (pruned, count, saved) = snapshot.with_pruned_tool_results(4, &policy);
        let pruned = pruned.expect("oversized tool result before cutoff must be pruned");
        assert_eq!(count, 1);
        assert!(saved > 0);
        // 剪枝后应清除旧 usage 锚点，避免把未剪枝前的高 token 数继续套用到已缩小的请求上。
        assert!(pruned.estimate_own_input_tokens(0, 200_000) < 90_000);
        assert_eq!(
            pruned.own_request_messages(),
            pruned.request_messages(pruned.messages().to_vec())
        );
    }
}
