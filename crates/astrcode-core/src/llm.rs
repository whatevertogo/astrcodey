//! LLM 提供者抽象与消息类型。
//!
//! 本模块定义了与 LLM 交互所需的核心类型：
//! - [`LlmMessage`] / [`LlmContent`]：对话消息和内容类型
//! - [`LlmEvent`]：LLM 流式输出事件
//! - [`LlmProvider`] trait：所有 LLM 后端的统一接口
//! - [`LlmClientConfig`]：LLM 客户端配置
//! - [`LlmError`]：LLM 操作错误类型
//!
//! 本模块不含具体 provider 实现与 HTTP/重试逻辑（位于 `astrcode-ai`），也不含
//! 具体工具的展示特判（属于 server 投影层）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{
    blob::{InlineOrBlob, SessionBlobRef},
    message_attachment::MessageAttachment,
    tool::ToolDefinition,
    types::MessageId,
};

#[cfg(feature = "testing")]
pub mod testing;
pub mod thinking;

use thinking::{ThinkingCapability, ThinkingConfig};

/// LLM 对话消息中的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmRole {
    /// 系统指令消息。
    System,
    /// 用户消息。
    User,
    /// 助手回复消息。
    Assistant,
    /// 工具结果消息。
    Tool,
}

impl LlmRole {
    /// 返回角色的字符串表示，用于协议序列化。
    pub fn as_str(&self) -> &'static str {
        match self {
            LlmRole::System => "system",
            LlmRole::User => "user",
            LlmRole::Assistant => "assistant",
            LlmRole::Tool => "tool",
        }
    }
}

/// 带签名或密文载荷的结构化思维块（如 Anthropic `thinking`+`signature` / `redacted_thinking`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingBlock {
    Thinking { thinking: String, signature: String },
    RedactedThinking { data: String },
}

/// LLM 消息的内容——可以是文本、图片、工具调用、工具结果或结构化思维块。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LlmContent {
    /// 纯文本内容。
    Text { text: String },
    /// 图片内容（内联 Base64 或外置 `<session>/blobs/` 引用；送模前在 provider 边界水合）。
    Image {
        /// 载荷来源：送模时为 `InlineOrBlob::Inline(base64)`，持久化和读模型中可为
        /// `InlineOrBlob::Blob`。
        source: InlineOrBlob,
        /// 图片的 MIME 类型（如 `"image/png"`）。
        media_type: String,
        /// 原始文件名；旧持久化记录可能缺失。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    /// 外置到 `<session>/blobs/` 的非图片附件引用（如大文本或二进制文件；送模前水合为文本块）。
    Attachment {
        blob: SessionBlobRef,
        media_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    /// 助手请求的工具调用内容。
    ToolCall {
        /// 工具调用的唯一标识。
        call_id: String,
        /// Provider 的调用身份；运行时创建的调用使用独立 `call_id`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_call_id: Option<String>,
        /// 要调用的工具名称。
        name: String,
        /// 工具调用参数（JSON 值）。
        arguments: serde_json::Value,
        /// 模型参数原文；合成消息可以只提供解析后的 `arguments`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_arguments: Option<String>,
    },
    /// 工具执行结果内容。
    ToolResult {
        /// 对应的工具调用 ID。
        tool_call_id: String,
        /// 工具输出的内容文本。
        content: String,
        /// 是否为错误结果。
        is_error: bool,
    },
    /// 带签名的思维链内容块（回放给支持签名验证的 provider）。
    Thinking { thinking: String, signature: String },
    /// 加密的 redacted thinking 内容块（必须原样回放以保持签名链与 KV cache）。
    RedactedThinking { data: String },
    /// 原生延迟工具加载引用块（附着在 `LlmRole::Tool` 结果消息中，供支持 `defer_loading` 的
    /// provider 在消息尾部按需展开工具 schema，避免改写顶层 `tools[]` 破坏缓存）。
    ToolReference { tool_name: String },
}

impl From<ThinkingBlock> for LlmContent {
    fn from(block: ThinkingBlock) -> Self {
        match block {
            ThinkingBlock::Thinking {
                thinking,
                signature,
            } => Self::Thinking {
                thinking,
                signature,
            },
            ThinkingBlock::RedactedThinking { data } => Self::RedactedThinking { data },
        }
    }
}

impl LlmContent {
    /// 构造内联 Base64 图片块。
    pub fn image_base64(
        base64: impl Into<String>,
        media_type: impl Into<String>,
        filename: Option<String>,
    ) -> Self {
        Self::Image {
            source: InlineOrBlob::Inline(base64.into()),
            media_type: media_type.into(),
            filename,
        }
    }

    /// 返回纯文本内容；非文本块返回 `None`。
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    /// 按给定分隔符拼接内容集合中的纯文本块，忽略其他内容类型。
    pub fn join_text<'a>(contents: impl IntoIterator<Item = &'a Self>, separator: &str) -> String {
        let mut output = String::new();
        for (index, text) in contents.into_iter().filter_map(Self::as_text).enumerate() {
            if index > 0 {
                output.push_str(separator);
            }
            output.push_str(text);
        }
        output
    }

    /// 将内容转换为人类可读的纯文本展示。
    ///
    /// 这是有损转换——不可能完全还原原始渲染效果。
    /// - `Text` / `ToolResult`：原样输出。
    /// - `Image`：返回占位符 `[image]`。
    /// - `ToolCall`：只输出工具名；具体工具的展示特判属于投影层（如 server 对 `upsertSessionPlan`
    ///   提取 plan 正文），不在契约层硬编码。
    pub fn to_display_text(&self) -> String {
        match self {
            LlmContent::Text { text } => text.clone(),
            LlmContent::Image { .. } => "[image]".into(),
            LlmContent::Attachment { .. } => "[attachment]".into(),
            LlmContent::ToolCall { name, .. } => format!("tool call: {name}"),
            LlmContent::ToolResult { content, .. } => content.clone(),
            LlmContent::Thinking { .. }
            | LlmContent::RedactedThinking { .. }
            | LlmContent::ToolReference { .. } => String::new(),
        }
    }
}

/// LLM 对话中的一条消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmMessage {
    /// 消息角色。
    pub role: LlmRole,
    /// 消息内容列表（支持混合文本、图片、工具调用等）。
    pub content: Vec<LlmContent>,
    /// 可选的工具消息名称。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 推理内容（仅 assistant 消息）。部分 provider（如 DeepSeek）要求将此字段回传。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// Provider 不可见、但会随 transcript rewrite 与 fork 持久化的消息来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptMessageOrigin {
    TurnAborted,
    ToolCallFailed,
    ToolCallCancelled,
    ToolCallInterrupted,
    AssistantFailed,
    AssistantCancelled,
}

/// 一条 durable provider transcript 消息及其非 provider 元数据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptMessage {
    pub message: LlmMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<TranscriptMessageOrigin>,
}

impl TranscriptMessage {
    pub fn plain(message: LlmMessage) -> Self {
        Self {
            message,
            message_id: None,
            origin: None,
        }
    }
}

/// 运行时共享的 transcript 消息：与 [`TranscriptMessage`] 同构，但消息体经 `Arc`
/// 跨读模型与请求组装共享。
///
/// 共享消息构造后即不可变；任何改写必须先 `Arc::make_mut` copy-on-write，
/// 否则改动会跨快照泄漏。持久化/wire 格式不使用本类型。
#[derive(Debug, Clone)]
pub struct SharedTranscriptMessage {
    pub message: Arc<LlmMessage>,
    pub message_id: Option<MessageId>,
    pub origin: Option<TranscriptMessageOrigin>,
}

impl LlmMessage {
    /// 创建一条用户文本消息。
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: LlmRole::User,
            content: vec![LlmContent::Text { text: text.into() }],
            name: None,
            reasoning_content: None,
        }
    }

    /// 由文本与附件组装用户消息（图片统一走 [`LlmContent::Image`]，非图片内联附件用 XML
    /// 分隔符包装为文本块，外置非图片附件走 [`LlmContent::Attachment`]）。
    pub fn user_with_attachments(text: &str, attachments: &[MessageAttachment]) -> Self {
        let mut content = Vec::with_capacity(
            attachments.len() + usize::from(!text.is_empty() || attachments.is_empty()),
        );
        for att in attachments {
            if att.is_image() {
                content.push(LlmContent::Image {
                    source: att.data.clone(),
                    media_type: att.media_type.clone(),
                    filename: Some(att.filename.clone()),
                });
            } else {
                match &att.data {
                    InlineOrBlob::Inline(body) => {
                        content.push(LlmContent::Text {
                            text: format_text_attachment(&att.filename, &att.media_type, body),
                        });
                    },
                    InlineOrBlob::Blob(blob) => {
                        content.push(LlmContent::Attachment {
                            blob: blob.clone(),
                            media_type: att.media_type.clone(),
                            filename: Some(att.filename.clone()),
                        });
                    },
                }
            }
        }
        if !text.is_empty() {
            content.push(LlmContent::Text {
                text: text.to_string(),
            });
        }
        if content.is_empty() {
            content.push(LlmContent::Text {
                text: String::new(),
            });
        }
        Self {
            role: LlmRole::User,
            content,
            name: None,
            reasoning_content: None,
        }
    }

    /// 创建一条助手文本消息。
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: LlmRole::Assistant,
            content: vec![LlmContent::Text { text: text.into() }],
            name: None,
            reasoning_content: None,
        }
    }

    /// 创建一条系统指令消息。
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: LlmRole::System,
            content: vec![LlmContent::Text { text: text.into() }],
            name: None,
            reasoning_content: None,
        }
    }

    /// 创建一条工具结果消息。
    ///
    /// - `name`：工具名称
    /// - `tool_call_id`：对应的工具调用 ID
    /// - `content`：工具输出的内容
    /// - `is_error`：是否为错误结果
    pub fn tool(
        name: impl Into<String>,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: LlmRole::Tool,
            content: vec![LlmContent::ToolResult {
                tool_call_id: tool_call_id.into(),
                content: content.into(),
                is_error,
            }],
            name: Some(name.into()),
            reasoning_content: None,
        }
    }

    /// 将各可见 content 块经 [`LlmContent::to_display_text`] 转换后用 `separator`
    /// 拼接（跳过思维块）。
    pub fn joined_display_text(&self, separator: &str) -> String {
        self.content
            .iter()
            .filter_map(|content| match content {
                LlmContent::Thinking { .. }
                | LlmContent::RedactedThinking { .. }
                | LlmContent::ToolReference { .. } => None,
                other => Some(other.to_display_text()),
            })
            .collect::<Vec<_>>()
            .join(separator)
    }

    /// 判断该消息在去掉展示元数据后是否仍应发送给 provider。
    pub fn has_provider_visible_content(&self) -> bool {
        if self.content.iter().any(|content| match content {
            LlmContent::Text { text } => !text.trim_start().is_empty(),
            LlmContent::Image { .. }
            | LlmContent::Attachment { .. }
            | LlmContent::ToolCall { .. }
            | LlmContent::ToolResult { .. } => true,
            LlmContent::Thinking {
                thinking,
                signature,
            } => !thinking.trim_start().is_empty() || !signature.is_empty(),
            LlmContent::RedactedThinking { data } => !data.is_empty(),
            LlmContent::ToolReference { .. } => false,
        }) {
            return true;
        }
        self.reasoning_content
            .as_ref()
            .is_some_and(|r| !r.trim_start().is_empty())
    }
}

/// 将非图片附件文本按统一 XML 分隔符包装为模型输入块。
pub fn format_text_attachment(filename: &str, media_type: &str, content: &str) -> String {
    format!(
        "<attachment filename=\"{}\" media_type=\"{}\">\n{}\n</attachment>",
        xml_escape_attr(filename),
        xml_escape_attr(media_type),
        content
    )
}

fn xml_escape_attr(value: &str) -> String {
    value.replace('&', "&amp;").replace('"', "&quot;")
}

/// 从用户 LLM 消息中提取附件（与 [`LlmMessage::user_with_attachments`] 对称）。
pub fn attachments_from_user_message(message: &LlmMessage) -> Vec<MessageAttachment> {
    message
        .content
        .iter()
        .enumerate()
        .filter_map(|(index, content)| match content {
            LlmContent::Image {
                source,
                media_type,
                filename,
            } => Some(MessageAttachment {
                filename: filename
                    .clone()
                    .unwrap_or_else(|| format!("image-{}.png", index + 1)),
                media_type: media_type.clone(),
                data: source.clone(),
            }),
            LlmContent::Attachment {
                blob,
                media_type,
                filename,
            } => Some(MessageAttachment::from_blob(
                filename
                    .clone()
                    .unwrap_or_else(|| format!("attachment-{}", index + 1)),
                media_type.clone(),
                blob.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// 收集一批持久化 transcript 消息中引用的全部 session blob ID（去重、有序）。
pub fn collect_message_blob_ids(messages: &[TranscriptMessage]) -> Vec<String> {
    let mut ids = std::collections::BTreeSet::new();
    for entry in messages {
        for block in &entry.message.content {
            match block {
                LlmContent::Image {
                    source: InlineOrBlob::Blob(blob),
                    ..
                }
                | LlmContent::Attachment { blob, .. } => {
                    ids.insert(blob.blob_id.clone());
                },
                LlmContent::ToolResult { content, .. } => {
                    if let Some((blob, _)) =
                        crate::tool::read_image::ReadToolInlinePayload::parse_image_blob(content)
                    {
                        ids.insert(blob.blob_id);
                    }
                },
                _ => {},
            }
        }
    }
    ids.into_iter().collect()
}

const TURN_ABORTED_GUIDANCE: &str = concat!(
    "The user interrupted the previous turn on purpose. ",
    "Any running tools/commands may still be running in the background. ",
    "If any tools/commands were aborted, they may have partially executed."
);

pub fn turn_aborted_context_message() -> LlmMessage {
    LlmMessage::user(format!(
        "<turn_aborted>\n{}\n</turn_aborted>",
        TURN_ABORTED_GUIDANCE
    ))
}

/// 返回 provider 可见且满足 tool-call 协议的消息序列。
///
/// OpenAI Chat Completions 要求 assistant 的 `tool_calls` 后面紧跟对应的
/// tool result。这里是所有 provider request 的最后一道边界，负责过滤空消息、
/// 合并旧日志中的拆分 assistant/tool-call 消息，并裁掉尚未结算的半轮工具调用。
pub fn provider_visible_messages(messages: Vec<LlmMessage>) -> Vec<LlmMessage> {
    provider_visible_entries(messages, false)
}

/// [`provider_transcript_messages`] 的共享版本：未受归一化影响的消息零拷贝复用，
/// 仅被合并的 assistant 消息经 `Arc::make_mut` copy-on-write，不写穿共享快照。
pub fn provider_visible_shared_messages(messages: Vec<Arc<LlmMessage>>) -> Vec<Arc<LlmMessage>> {
    provider_visible_entries(messages, false)
}

/// 归一化 durable transcript 并剔除 System 角色，复用 `Arc<LlmMessage>` 避免深拷贝消息体。
pub fn provider_transcript_shared(messages: Vec<Arc<LlmMessage>>) -> Vec<Arc<LlmMessage>> {
    provider_visible_entries(messages, true)
}

/// 归一化 durable transcript，同时保持每条保留消息的来源元数据。
pub fn provider_transcript_messages(messages: Vec<TranscriptMessage>) -> Vec<TranscriptMessage> {
    provider_visible_entries(messages, true)
}

/// [`provider_transcript_messages`] 的共享版本，语义与 owned 路径一致。
pub fn provider_transcript_shared_messages(
    messages: Vec<SharedTranscriptMessage>,
) -> Vec<SharedTranscriptMessage> {
    provider_visible_entries(messages, true)
}

/// [`provider_transcript_shared`] 的前缀映射版本：单次归一化完整 transcript，
/// 同时返回原始前 `prefix_len` 条消息在归一化结果中仍与单独归一化该前缀完全一致的前缀条数。
pub fn provider_transcript_shared_with_prefix(
    messages: Vec<Arc<LlmMessage>>,
    prefix_len: usize,
) -> (Vec<Arc<LlmMessage>>, usize) {
    provider_transcript_entries_with_prefix(messages, prefix_len)
}

/// [`provider_transcript_shared_messages`] 的前缀映射版本：单次归一化完整 transcript，
/// 同时返回原始前 `prefix_len` 条消息在归一化结果中仍与单独归一化该前缀完全一致的前缀条数。
pub fn provider_transcript_shared_messages_with_prefix(
    messages: Vec<SharedTranscriptMessage>,
    prefix_len: usize,
) -> (Vec<SharedTranscriptMessage>, usize) {
    provider_transcript_entries_with_prefix(messages, prefix_len)
}

fn provider_transcript_entries_with_prefix<E: ProviderVisibleEntry>(
    mut messages: Vec<E>,
    prefix_len: usize,
) -> (Vec<E>, usize) {
    if let Some((keep_len, covered)) = try_fast_clean_normalize(&messages, true, prefix_len) {
        if keep_len < messages.len() {
            messages.truncate(keep_len);
        }
        return (messages, covered);
    }

    let mut prefixed: Vec<PrefixedEntry<E>> = messages
        .into_iter()
        .enumerate()
        .map(|(index, entry)| PrefixedEntry {
            entry,
            in_prefix: index < prefix_len,
        })
        .collect();
    let prefix_keep_len = provider_visible_entries_with_prefix(&mut prefixed);
    let mut covered = 0usize;
    let mut normalized = Vec::with_capacity(prefixed.len());
    for (index, item) in prefixed.into_iter().enumerate() {
        if item.entry.message().role != LlmRole::System {
            if index < prefix_keep_len {
                covered += 1;
            }
            normalized.push(item.entry);
        }
    }
    (normalized, covered)
}

/// `provider_visible_*` 归一化的条目抽象，让 owned 与 `Arc` 共享条目共用同一套
/// 过滤/合并/截断逻辑，保证两条路径输出一致。
trait ProviderVisibleEntry {
    fn message(&self) -> &LlmMessage;
    /// 将 `other`(assistant + tool calls)并入 self;`other` 随即被丢弃。
    fn absorb_assistant(&mut self, other: Self);
    /// 该条目及其合并来源是否全部落在调用方指定的前缀区间内。
    fn in_prefix(&self) -> bool {
        true
    }
}

struct PrefixedEntry<E> {
    entry: E,
    in_prefix: bool,
}

impl<E: ProviderVisibleEntry> ProviderVisibleEntry for PrefixedEntry<E> {
    fn message(&self) -> &LlmMessage {
        self.entry.message()
    }

    fn absorb_assistant(&mut self, other: Self) {
        self.entry.absorb_assistant(other.entry);
        self.in_prefix &= other.in_prefix;
    }

    fn in_prefix(&self) -> bool {
        self.in_prefix
    }
}

impl ProviderVisibleEntry for LlmMessage {
    fn message(&self) -> &LlmMessage {
        self
    }

    fn absorb_assistant(&mut self, mut other: Self) {
        self.content.append(&mut other.content);
        if self.reasoning_content.is_none() {
            self.reasoning_content = other.reasoning_content;
        }
    }
}

impl ProviderVisibleEntry for TranscriptMessage {
    fn message(&self) -> &LlmMessage {
        &self.message
    }

    fn absorb_assistant(&mut self, mut other: Self) {
        self.message.content.append(&mut other.message.content);
        if self.message.reasoning_content.is_none() {
            self.message.reasoning_content = other.message.reasoning_content;
        }
        self.message_id = self.message_id.take().or(other.message_id);
        self.origin = self.origin.or(other.origin);
    }
}

impl ProviderVisibleEntry for Arc<LlmMessage> {
    fn message(&self) -> &LlmMessage {
        self
    }

    fn absorb_assistant(&mut self, other: Self) {
        Arc::make_mut(self).append(other.message());
    }
}

impl ProviderVisibleEntry for SharedTranscriptMessage {
    fn message(&self) -> &LlmMessage {
        &self.message
    }

    fn absorb_assistant(&mut self, other: Self) {
        Arc::make_mut(&mut self.message).append(&other.message);
        self.message_id = self.message_id.take().or(other.message_id);
        self.origin = self.origin.or(other.origin);
    }
}

impl LlmMessage {
    /// 并入一条 assistant + tool calls 消息（`provider_visible_*` 的合并分支）。
    fn append(&mut self, other: &Self) {
        self.content.extend(other.content.iter().cloned());
        if self.reasoning_content.is_none() {
            self.reasoning_content = other.reasoning_content.clone();
        }
    }
}

fn provider_visible_entries<E: ProviderVisibleEntry>(
    mut messages: Vec<E>,
    drop_system: bool,
) -> Vec<E> {
    if let Some((keep_len, _)) = try_fast_clean_normalize(&messages, drop_system, messages.len()) {
        if keep_len < messages.len() {
            messages.truncate(keep_len);
        }
        return messages;
    }
    provider_visible_entries_with_prefix(&mut messages);
    if drop_system {
        messages.retain(|entry| entry.message().role != LlmRole::System);
    }
    messages
}

/// Single-pass zero-allocation fast path when every message is already visible, requires no
/// assistant merge, requires no tool-round reordering, and (when `drop_system`) contains no
/// system messages. Returns `Some((keep_len, covered_prefix_len))` or `None` to fall back to the
/// general multi-step normalizer.
fn try_fast_clean_normalize<E: ProviderVisibleEntry>(
    messages: &[E],
    drop_system: bool,
    raw_prefix_len: usize,
) -> Option<(usize, usize)> {
    let mut pending_start: Option<usize> = None;
    let mut pending_calls: Vec<(&str, bool)> = Vec::new();
    let mut unanswered_count = 0usize;
    let mut prev_was_assistant = false;
    let mut prefix_keep_len: Option<usize> = None;
    let mut keep_len = 0usize;

    for (index, entry) in messages.iter().enumerate() {
        let message = entry.message();
        if !message.has_provider_visible_content() {
            return None;
        }
        if drop_system && message.role == LlmRole::System {
            return None;
        }
        if index >= raw_prefix_len && prefix_keep_len.is_none() {
            prefix_keep_len = Some(pending_start.unwrap_or(keep_len));
        }

        match message.role {
            LlmRole::Tool => {
                prev_was_assistant = false;
                let mut has_result = false;
                let mut valid = pending_start.is_some();
                if valid {
                    for content in &message.content {
                        if let LlmContent::ToolResult { tool_call_id, .. } = content {
                            has_result = true;
                            let matched = pending_calls
                                .iter()
                                .any(|(id, answered)| *id == tool_call_id.as_str() && !*answered);
                            if !matched {
                                valid = false;
                                break;
                            }
                        }
                    }
                }
                if !has_result || !valid {
                    let cut = pending_start.unwrap_or(keep_len);
                    let covered = prefix_keep_len.unwrap_or(cut).min(cut);
                    return Some((cut, covered));
                }
                for content in &message.content {
                    if let LlmContent::ToolResult { tool_call_id, .. } = content {
                        for (id, answered) in &mut pending_calls {
                            if *id == tool_call_id.as_str() && !*answered {
                                *answered = true;
                                unanswered_count -= 1;
                            }
                        }
                    }
                }
                keep_len += 1;
                if unanswered_count == 0 {
                    pending_start = None;
                    pending_calls.clear();
                }
            },
            LlmRole::Assistant => {
                let has_tool_call = message
                    .content
                    .iter()
                    .any(|c| matches!(c, LlmContent::ToolCall { .. }));
                if (prev_was_assistant && has_tool_call) || pending_start.is_some() {
                    return None;
                }
                prev_was_assistant = true;
                if has_tool_call {
                    pending_calls.clear();
                    for content in &message.content {
                        if let LlmContent::ToolCall { call_id, .. } = content
                            && !pending_calls.iter().any(|(id, _)| *id == call_id.as_str())
                        {
                            pending_calls.push((call_id.as_str(), false));
                        }
                    }
                    unanswered_count = pending_calls.len();
                    pending_start = Some(keep_len);
                }
                keep_len += 1;
            },
            LlmRole::User | LlmRole::System => {
                prev_was_assistant = false;
                if pending_start.is_some() {
                    return None;
                }
                keep_len += 1;
            },
        }
    }

    if let Some(start) = pending_start {
        keep_len = start;
    }
    let covered = prefix_keep_len.unwrap_or(keep_len).min(keep_len);
    Some((keep_len, covered))
}

fn provider_visible_entries_with_prefix<E: ProviderVisibleEntry>(messages: &mut Vec<E>) -> usize {
    messages.retain(|entry| entry.message().has_provider_visible_content());
    normalize_tool_call_entries(messages);
    // 工具执行期间与崩溃修复前,assistant tool call 可以是合法的未结算尾部。
    // Provider 请求不应暴露该尾部,但它本身不代表持久化或写入侧损坏。
    truncate_incomplete_tool_entries(messages)
}

fn normalize_tool_call_entries<E: ProviderVisibleEntry>(messages: &mut Vec<E>) {
    let needs_merge = messages.windows(2).any(|pair| {
        pair[0].message().role == LlmRole::Assistant
            && pair[1].message().role == LlmRole::Assistant
            && pair[1]
                .message()
                .content
                .iter()
                .any(|c| matches!(c, LlmContent::ToolCall { .. }))
    });
    if !needs_merge {
        return;
    }

    let mut merged: Vec<E> = Vec::with_capacity(messages.len());
    for entry in messages.drain(..) {
        let has_tool_calls = entry.message().role == LlmRole::Assistant
            && entry
                .message()
                .content
                .iter()
                .any(|c| matches!(c, LlmContent::ToolCall { .. }));
        if has_tool_calls
            && let Some(last) = merged.last_mut()
            && last.message().role == LlmRole::Assistant
        {
            last.absorb_assistant(entry);
            continue;
        }
        merged.push(entry);
    }
    *messages = merged;
}

fn truncate_incomplete_tool_entries<E: ProviderVisibleEntry>(messages: &mut Vec<E>) -> usize {
    let mut keep: Vec<usize> = Vec::with_capacity(messages.len());
    // 未结算工具轮次:assistant 消息在 keep 中的起始位置与 (call_id, answered) 表（复用缓冲）。
    let mut pending_start: Option<usize> = None;
    let mut pending_calls: Vec<(&str, bool)> = Vec::new();
    let mut unanswered_count = 0usize;
    // 轮次未结算时到达的非 Tool 消息(典型:用户在工具执行中插话)。缓冲到该轮
    // 结算后移动到结果之后,保持「assistant tool_calls 后紧跟 tool results」的
    // 协议顺序;若该轮到结尾都未结算,则随截断一起丢弃(沿用旧语义)。
    let mut buffered: Vec<usize> = Vec::new();
    let mut reordered = false;
    let mut prefix_keep_len: Option<usize> = None;

    for (index, entry) in messages.iter().enumerate() {
        if prefix_keep_len.is_none() && !entry.in_prefix() {
            prefix_keep_len = Some(pending_start.unwrap_or(keep.len()));
        }
        let message = entry.message();
        if message.role == LlmRole::Tool {
            let mut has_result = false;
            let mut valid = pending_start.is_some();
            if valid {
                for content in &message.content {
                    if let LlmContent::ToolResult { tool_call_id, .. } = content {
                        has_result = true;
                        let matched = pending_calls
                            .iter()
                            .any(|(id, answered)| *id == tool_call_id.as_str() && !*answered);
                        if !matched {
                            valid = false;
                            break;
                        }
                    }
                }
            }
            if !has_result || !valid {
                // 协议异常(空结果、孤儿结果、重复结果)或新一轮 assistant 插断:
                // 裁掉未结算的那一轮,保持 provider 请求合法。
                let cut = pending_start.unwrap_or(keep.len());
                keep.truncate(cut);
                pending_start = None;
                break;
            }
            for content in &message.content {
                if let LlmContent::ToolResult { tool_call_id, .. } = content {
                    for (id, answered) in &mut pending_calls {
                        if *id == tool_call_id.as_str() && !*answered {
                            *answered = true;
                            unanswered_count -= 1;
                        }
                    }
                }
            }
            keep.push(index);
            if unanswered_count == 0 {
                pending_start = None;
                pending_calls.clear();
                if !buffered.is_empty() {
                    reordered = true;
                    keep.append(&mut buffered);
                }
            }
            continue;
        }

        if pending_start.is_some() {
            buffered.push(index);
            continue;
        }

        if message.role == LlmRole::Assistant {
            pending_calls.clear();
            for content in &message.content {
                if let LlmContent::ToolCall { call_id, .. } = content
                    && !pending_calls.iter().any(|(id, _)| *id == call_id.as_str())
                {
                    pending_calls.push((call_id.as_str(), false));
                }
            }
            if !pending_calls.is_empty() {
                unanswered_count = pending_calls.len();
                pending_start = Some(keep.len());
            }
        }
        keep.push(index);
    }

    if let Some(start) = pending_start {
        keep.truncate(start);
    }

    let prefix_len = prefix_keep_len.unwrap_or(keep.len());

    if !reordered {
        if keep.len() < messages.len() {
            messages.truncate(keep.len());
        }
        return prefix_len;
    }

    let mut slots: Vec<Option<E>> = messages.drain(..).map(Some).collect();
    messages.extend(keep.into_iter().filter_map(|index| slots[index].take()));
    prefix_len
}

/// 单次 LLM 调用的 token 使用统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmTokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// How provider input and cache counters relate to each other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_accounting: Option<LlmInputTokenAccounting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<LlmTokenUsageSource>,
}

/// Provider usage counter semantics, normalized at the provider wire boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmInputTokenAccounting {
    /// `input_tokens` contains cached input; cache counters are descriptive subsets.
    Inclusive,
    /// Regular, cache-read, and cache-creation inputs are independent components.
    Components,
}

/// token usage 的来源，用于区分 provider 原生统计与 fallback 估算。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmTokenUsageSource {
    ProviderUsage,
    ProviderCount,
    ProviderCountFallback,
    LocalEstimateFallback,
}

/// provider 预请求 input token 统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInputTokenCount {
    pub input_tokens: u64,
    pub source: LlmTokenUsageSource,
}

impl ProviderInputTokenCount {
    pub fn provider_count(input_tokens: u64) -> Self {
        Self {
            input_tokens,
            source: LlmTokenUsageSource::ProviderCount,
        }
    }
}

impl LlmTokenUsage {
    // Persisted usage predating `input_accounting` only populated cache-creation tokens for
    // component-style providers.
    fn uses_component_input_accounting(&self) -> bool {
        matches!(
            self.input_accounting,
            Some(LlmInputTokenAccounting::Components)
        ) || (self.input_accounting.is_none() && self.cache_creation_input_tokens.is_some())
    }

    /// Returns total input tokens across both inclusive and component accounting styles.
    pub fn total_input_tokens(&self) -> u64 {
        let base = self.input_tokens.unwrap_or_default();
        if self.uses_component_input_accounting() {
            base.saturating_add(self.cached_input_tokens.unwrap_or_default())
                .saturating_add(self.cache_creation_input_tokens.unwrap_or_default())
        } else {
            base
        }
    }

    /// Returns billable non-cache-read input plus generated output.
    pub fn non_cached_tokens(&self) -> Option<u64> {
        let cached = self.cached_input_tokens.unwrap_or_default();
        if self.uses_component_input_accounting() {
            let input = self
                .input_tokens
                .unwrap_or_default()
                .saturating_add(self.cache_creation_input_tokens.unwrap_or_default());
            return (self.input_tokens.is_some()
                || self.cache_creation_input_tokens.is_some()
                || self.output_tokens.is_some())
            .then(|| input.saturating_add(self.output_tokens.unwrap_or_default()));
        }

        self.total_tokens
            .map(|total| total.saturating_sub(cached))
            .or_else(|| {
                let input = self.input_tokens.map(|input| input.saturating_sub(cached));
                (input.is_some() || self.output_tokens.is_some()).then(|| {
                    input
                        .unwrap_or_default()
                        .saturating_add(self.output_tokens.unwrap_or_default())
                })
            })
    }

    /// 返回本次响应结束后占用的完整上下文 token。
    ///
    /// Provider 原生 `total_tokens` 优先；Anthropic 等未提供 total 的协议只有在
    /// input/output 都存在时才可形成可靠锚点。缓存字段在不同 provider 中可能是
    /// input 的子集或独立分量，缺少 total 时宁可保守相加。
    pub fn context_tokens_after_response(&self) -> Option<u64> {
        if let Some(total_tokens) = self.total_tokens.filter(|tokens| *tokens > 0) {
            return Some(total_tokens);
        }

        let input = self.input_tokens?;
        let output = self.output_tokens?;
        Some(match self.input_accounting {
            Some(LlmInputTokenAccounting::Inclusive) => input.saturating_add(output),
            Some(LlmInputTokenAccounting::Components) | None => input
                .saturating_add(self.cached_input_tokens.unwrap_or(0))
                .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
                .saturating_add(output),
        })
    }
}

/// Provider prompt cache 历史断点策略。
///
/// 默认把整条 `messages` 视为可复用前缀；当请求尾部带有仅生效一次的临时注入
/// （如去重提醒、extension `AppendMessages` 或 compact 指令）时，调用方将
/// `durable_prefix_len` 指向最后一条稳定对话消息之后，避免缓存断点落在瞬态尾部。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LlmCachePolicy {
    #[default]
    FullConversation,
    ConversationPrefix {
        durable_prefix_len: usize,
    },
}

/// 单次 LLM 生成请求。
///
/// `max_output_tokens` 是请求级上限；缺失时 provider 使用模型配置上限。该字段必须
/// 在最终消息和工具确定后计算，避免 input 与固定 output 上限共同挤爆上下文窗口。
///
/// `messages` 经 `Arc` 与读模型/context snapshot 共享;provider 侧只读并序列化,
/// 不得原地修改共享消息(需改写时 `Arc::make_mut` copy-on-write)。
#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub messages: Vec<Arc<LlmMessage>>,
    pub tools: Arc<[ToolDefinition]>,
    /// 供支持原生 `defer_loading` 的 provider 静态附在顶层 `tools[]` 末尾的延迟工具定义；
    /// 非原生 provider 忽略本字段。
    pub deferred_tools: Arc<[ToolDefinition]>,
    pub max_output_tokens: Option<usize>,
    pub cache_policy: LlmCachePolicy,
}

/// 按消息顺序将运行时 `call_id` 还原为出站 wire 所需的 `provider_call_id`。
///
/// 无重映射时 `HashMap::new()` 零堆分配；发生重映射时仅借用消息切片内的 `&'a str`，
/// 避免构造 [`LlmRequest`] 时深拷贝共享消息。
#[derive(Debug, Default)]
pub struct ProviderCallIdResolver<'a> {
    remapped: std::collections::HashMap<&'a str, &'a str>,
}

impl<'a> ProviderCallIdResolver<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve_tool_call(
        &mut self,
        call_id: &'a str,
        provider_call_id: Option<&'a str>,
    ) -> &'a str {
        match provider_call_id {
            Some(provider_id) if provider_id != call_id => {
                self.remapped.insert(call_id, provider_id);
                provider_id
            },
            Some(_) => {
                self.remapped.remove(call_id);
                call_id
            },
            None => call_id,
        }
    }

    pub fn resolve_tool_result(&self, tool_call_id: &'a str) -> &'a str {
        self.remapped
            .get(tool_call_id)
            .copied()
            .unwrap_or(tool_call_id)
    }
}

impl LlmRequest {
    pub fn new(messages: Vec<Arc<LlmMessage>>, tools: impl Into<Arc<[ToolDefinition]>>) -> Self {
        Self {
            messages,
            tools: tools.into(),
            deferred_tools: Arc::from([]),
            max_output_tokens: None,
            cache_policy: LlmCachePolicy::FullConversation,
        }
    }

    pub fn with_deferred_tools(mut self, deferred_tools: impl Into<Arc<[ToolDefinition]>>) -> Self {
        self.deferred_tools = deferred_tools.into();
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: usize) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    pub fn with_cache_policy(mut self, cache_policy: LlmCachePolicy) -> Self {
        self.cache_policy = cache_policy;
        self
    }
}

/// LLM 流式输出过程中的事件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LlmEvent {
    /// 远端返回瞬态 HTTP 或传输错误，当前请求将在退避后重试。
    Retrying {
        /// HTTP 状态码；连接或响应流中断时为空。
        status: Option<u16>,
        attempt: u32,
        max_retries: u32,
        delay_ms: u64,
    },
    /// 重试后已重新取得成功的 HTTP 响应。
    RetryRecovered,
    /// 文本增量（部分响应）。
    ContentDelta { delta: String },
    /// 推理模型思维链增量。
    ThinkingDelta { delta: String },
    /// 完整的签名/加密思维块（用于后续请求原样回放以保持缓存与签名链）。
    ThinkingBlock { block: ThinkingBlock },
    /// 工具调用已开始。
    ToolCallStart {
        /// 工具调用 ID。
        call_id: String,
        /// 工具名称。
        name: String,
        /// 初始参数片段。
        arguments: String,
    },
    /// 工具调用参数增量。
    ToolCallDelta {
        /// 工具调用 ID。
        call_id: String,
        /// 本次增量参数片段。
        delta: String,
    },
    /// 模型已生成完整工具参数；不表示工具已开始执行或执行完成。
    ToolCallArgumentsCompleted {
        /// 工具调用 ID。
        call_id: String,
    },
    /// 单次 LLM 调用的 token 使用统计。
    Usage { usage: LlmTokenUsage },
    /// 流式输出已完成。
    Done { finish_reason: String },
    /// 流式输出过程中发生错误（协议解析层文本错误）。
    Error { message: String },
    /// 后台请求任务返回的结构化提供者错误（保留 HTTP 状态码与可重试分类）。
    Failed { error: Box<LlmError> },
}

/// LLM 提供者操作产生的错误。
///
/// 跨 provider 的统一错误分类。HTTP 状态码与响应体在边界(`astrcode-ai` 的
/// `classify_error`)归一化为这些变体;[`LlmError::is_retryable`] 是连接期
/// 是否重试的唯一事实来源。同时实现 serde,以便将来作为结构化错误跨边界传输。
#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LlmError {
    /// API key 无效或缺失(401/403)。
    #[error("invalid api key ({status}): {message}")]
    InvalidApiKey { status: u16, message: String },
    /// 模型不存在(404)。
    #[error("model not found ({status}): {message}")]
    ModelNotFound { status: u16, message: String },
    /// 请求参数无效(400/422)。
    #[error("invalid parameter ({status}): {message}")]
    InvalidParameter { status: u16, message: String },
    /// 配额/计费耗尽(402,或 429 的配额类响应)。
    #[error("quota exceeded ({status}): {message}")]
    QuotaExceeded { status: u16, message: String },
    /// 提示词超出模型上下文长度限制。
    #[error("context window exceeded: {message}")]
    ContextWindowExceeded { message: String },
    /// 被限流(429)。`retry_after_ms` 来自 `Retry-After` 响应头(若提供)。
    #[error("rate limited ({status}): {message}")]
    RateLimited {
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        message: String,
    },
    /// 其他客户端错误(4xx)。
    #[error("client error ({status}): {message}")]
    ClientError { status: u16, message: String },
    /// 服务端错误(5xx,含 408 超时)。
    #[error("server error ({status}): {message}")]
    ServerError { status: u16, message: String },
    /// 网络传输错误(连接、TLS、DNS 等)。
    #[error("transport error: {message}")]
    Transport { message: String },
    /// 流式响应解析错误。
    #[error("stream parse error: {message}")]
    StreamParse { message: String },
    /// 响应被内容安全策略过滤。
    #[error("content filtered: {message}")]
    ContentFilter { message: String },
    /// 请求被中断(用户取消)。
    #[error("request interrupted")]
    Interrupted,
    /// 当前 provider 不支持该操作(能力缺口,非 HTTP 错误分类)。
    #[error("unsupported LLM operation: {message}")]
    Unsupported { message: String },
}

impl LlmError {
    /// 便捷构造传输错误。
    pub fn transport(message: impl Into<String>) -> Self {
        Self::Transport {
            message: message.into(),
        }
    }

    /// 便捷构造流解析错误。
    pub fn stream_parse(message: impl Into<String>) -> Self {
        Self::StreamParse {
            message: message.into(),
        }
    }

    /// 连接期重试是否值得;流内失败按设计不重试(无中途恢复)。
    ///
    /// 这是「是否重试」的单一事实来源:`astrcode-ai` 的共享传输层将 HTTP 状态码
    /// 预分类为本类型后调用本方法判定,不再有第二份状态码清单。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Transport { .. } => true,
            Self::ServerError { status, .. } => {
                matches!(status, 408 | 500 | 502 | 503 | 504 | 529)
            },
            _ => false,
        }
    }
}

/// 统一识别 provider HTTP/SSE 错误文本中的上下文窗口超限信号。
///
/// 显式排除 rate limit / quota / throttle / timeout，避免把限流或超时误判为可 compact 重试。
pub fn looks_like_context_window_exceeded(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let positive = [
        "context window",
        "context length",
        "context_length",
        "prompt too long",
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

/// Prompt cache retention / TTL 声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheRetention {
    /// OpenAI 短期内存缓存。
    InMemory,
    /// Anthropic 1 小时扩展缓存 TTL（`ttl: "1h"`）。
    #[serde(rename = "1h")]
    OneHour,
    /// OpenAI 24 小时扩展缓存。
    #[serde(rename = "24h")]
    TwentyFourHours,
}

/// LLM 客户端配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmClientConfig {
    /// API 端点的基础 URL。
    pub base_url: String,
    /// API 密钥。
    pub api_key: String,
    /// API key 的鉴权方式。
    pub auth_scheme: crate::config::ProviderAuthScheme,
    /// 连接超时时间（秒）。
    pub connect_timeout_secs: u64,
    /// 读取超时时间（秒）。
    pub read_timeout_secs: u64,
    /// 最大重试次数。
    pub max_retries: u32,
    /// 指数退避的基础延迟（毫秒）。
    pub retry_base_delay_ms: u64,
    /// 当前 profile 是否允许把工具的 strict 声明发送给 provider。
    pub supports_strict_tool_use: bool,
    /// 当前 provider 是否支持 OpenAI `prompt_cache_key`。
    #[serde(default)]
    pub supports_prompt_cache_key: bool,
    /// 当前 provider 是否支持流式 usage 统计。
    #[serde(default)]
    pub supports_stream_usage: bool,
    /// 可选的 prompt cache retention / TTL。
    #[serde(default)]
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    /// 标准化 thinking 配置。
    #[serde(default)]
    pub thinking: ThinkingConfig,
    /// 决定 thinking 配置如何映射到当前模型的 wire 请求。
    #[serde(default)]
    pub thinking_capability: Option<ThinkingCapability>,
    /// 是否显式配置了 thinking；false 时 provider 必须使用模型默认值并省略参数。
    #[serde(default)]
    pub thinking_configured: bool,
}

impl LlmClientConfig {
    /// 从解析后的 [`LlmSettings`](crate::config::LlmSettings) 构造客户端配置。
    ///
    /// 两个结构都在本 crate，由本函数集中完成边界映射；调用方不再逐字段拷贝。
    pub fn from_llm_settings(settings: &crate::config::LlmSettings) -> Self {
        let is_openai = matches!(
            settings.wire_format,
            crate::config::ProviderWireFormat::OpenAiChatCompletions
                | crate::config::ProviderWireFormat::OpenAiResponses
        );
        Self {
            base_url: settings.base_url.clone(),
            api_key: settings.api_key.clone(),
            auth_scheme: settings.auth_scheme,
            connect_timeout_secs: settings.connect_timeout_secs,
            read_timeout_secs: settings.read_timeout_secs,
            max_retries: settings.max_retries,
            retry_base_delay_ms: settings.retry_base_delay_ms,
            supports_strict_tool_use: settings.supports_strict_tool_use,
            supports_prompt_cache_key: is_openai && settings.supports_prompt_cache_key,
            supports_stream_usage: is_openai && settings.supports_stream_usage,
            prompt_cache_retention: settings.prompt_cache_retention,
            thinking: settings.thinking.clone(),
            thinking_capability: settings.thinking_capability.clone(),
            thinking_configured: settings.thinking_configured,
        }
    }

    /// wire 请求中生效的 thinking 能力;未显式配置 thinking 时为 `None`,
    /// provider 必须省略 thinking 参数并使用模型默认值。
    pub fn effective_thinking_capability(&self) -> Option<&ThinkingCapability> {
        self.thinking_configured
            .then_some(self.thinking_capability.as_ref())
            .flatten()
    }
}

impl Default for LlmClientConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.deepseek.com".into(),
            api_key: String::new(),
            auth_scheme: crate::config::ProviderAuthScheme::Bearer,
            connect_timeout_secs: crate::config::defaults::DEFAULT_LLM_CONNECT_TIMEOUT_SECS,
            read_timeout_secs: crate::config::defaults::DEFAULT_LLM_READ_TIMEOUT_SECS,
            max_retries: crate::config::defaults::DEFAULT_LLM_MAX_RETRIES,
            retry_base_delay_ms: crate::config::defaults::DEFAULT_LLM_RETRY_BASE_DELAY_MS,
            supports_strict_tool_use: false,
            supports_prompt_cache_key: false,
            supports_stream_usage: false,
            prompt_cache_retention: None,
            thinking: ThinkingConfig::default(),
            thinking_capability: None,
            thinking_configured: false,
        }
    }
}

/// `LlmProvider` trait——所有 LLM 后端都实现此接口。
#[async_trait::async_trait]
pub trait LlmProvider: Send + Sync {
    /// 生成流式 LLM 响应。
    ///
    /// 返回一个通道接收端，按到达顺序产生 [`LlmEvent`] 值。
    /// 当流式输出完成或出错时通道关闭。
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LlmEvent>, LlmError>;

    /// 统计一次 provider request 的 input token。
    async fn count_input_tokens(
        &self,
        _messages: Vec<Arc<LlmMessage>>,
        _tools: Arc<[ToolDefinition]>,
    ) -> Result<ProviderInputTokenCount, LlmError> {
        Err(LlmError::Unsupported {
            message: "input token counting is not supported by this provider".into(),
        })
    }

    /// Provider 能接受的最小输出上限。
    fn minimum_output_tokens(&self) -> usize {
        1
    }

    /// 是否原生支持 `defer_loading: true` + `tool_reference` 延迟工具展开。
    fn supports_native_deferred_tools(&self) -> bool {
        false
    }

    /// 返回模型的上下文窗口限制。
    fn model_limits(&self) -> ModelLimits;
}

/// 已配置的可用模型条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredModelInfo {
    pub profile_name: String,
    pub model_id: String,
    pub provider_kind: String,
}

/// 按 `(profile_name, model_id)` 惰性解析并发放 `LlmProvider` 的运行时端口。
pub trait ModelProviderResolver: Send + Sync {
    /// 按精确 `(profile_name, model_id)` 解析或构建对应 provider 与选择元数据。
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, crate::config::ModelSelection), String>;

    /// 解析自由文本模型偏好（支持 `"profile/model"` 或跨配置唯一的 `"model_id"`）。
    fn resolve_preference(
        &self,
        raw_preference: &str,
    ) -> Result<crate::config::SessionModelOverride, String>;

    /// 返回当前全局默认模型的完整 [`ModelSelection`]。
    fn default_selection(&self) -> Option<crate::config::ModelSelection> {
        None
    }

    /// 列出当前配置中所有可用模型。
    fn list_models(&self) -> Vec<ConfiguredModelInfo> {
        Vec::new()
    }
}

/// 模型的上下文窗口限制。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelLimits {
    /// 最大输入 token 数。
    pub max_input_tokens: usize,
    /// 最大输出 token 数。
    pub max_output_tokens: usize,
}

impl ModelLimits {
    /// 计算实际输出上限：请求值或模型上限，钳制到模型上限内且至少为 1。
    pub fn effective_output_cap(&self, requested: Option<usize>) -> usize {
        requested
            .unwrap_or(self.max_output_tokens)
            .min(self.max_output_tokens)
            .max(1)
    }
}

/// 从 LLM 事件流中收集所有文本增量，返回完整文本。
///
/// 遇到 `Retrying` 时清空此前未完成的文本片段避免重复拼接；遇到 `Error`/`Failed` 返回错误。
pub async fn collect_stream_text(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<LlmEvent>,
) -> Result<String, LlmError> {
    let mut text = String::new();
    while let Some(event) = rx.recv().await {
        match event {
            LlmEvent::ContentDelta { delta } => text.push_str(&delta),
            LlmEvent::Retrying { .. } => text.clear(),
            LlmEvent::Done { .. } => break,
            LlmEvent::Error { message } => return Err(LlmError::stream_parse(message)),
            LlmEvent::Failed { error } => return Err(*error),
            _ => {},
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_call_id_resolver_restores_ids_and_clears_reused_entries() {
        let mut resolver = ProviderCallIdResolver::new();
        assert_eq!(resolver.resolve_tool_call("runtime-0", Some("0")), "0");
        assert_eq!(resolver.resolve_tool_result("runtime-0"), "0");
        assert_eq!(resolver.resolve_tool_call("runtime-1", Some("0")), "0");
        assert_eq!(resolver.resolve_tool_result("runtime-1"), "0");

        // Reusing a previously remapped call_id with an identical provider_call_id clears
        // the stale mapping; `None` leaves synthetic calls untouched.
        assert_eq!(
            resolver.resolve_tool_call("runtime-0", Some("runtime-0")),
            "runtime-0"
        );
        assert_eq!(resolver.resolve_tool_result("runtime-0"), "runtime-0");
        assert_eq!(resolver.resolve_tool_call("synthetic", None), "synthetic");
        assert_eq!(resolver.resolve_tool_result("synthetic"), "synthetic");
        assert_eq!(resolver.resolve_tool_result("runtime-1"), "0");
    }

    #[test]
    fn token_usage_respects_inclusive_and_component_accounting() {
        let cases = [
            (
                LlmTokenUsage {
                    input_tokens: Some(100),
                    cached_input_tokens: Some(20),
                    output_tokens: Some(20),
                    total_tokens: Some(120),
                    input_accounting: Some(LlmInputTokenAccounting::Inclusive),
                    ..Default::default()
                },
                Some(100),
                Some(120),
            ),
            (
                LlmTokenUsage {
                    input_tokens: Some(100),
                    cached_input_tokens: Some(20),
                    cache_creation_input_tokens: Some(7),
                    output_tokens: Some(20),
                    input_accounting: Some(LlmInputTokenAccounting::Components),
                    ..Default::default()
                },
                Some(127),
                Some(147),
            ),
            (
                LlmTokenUsage {
                    input_tokens: Some(100),
                    cached_input_tokens: Some(20),
                    cache_creation_input_tokens: Some(7),
                    output_tokens: Some(20),
                    ..Default::default()
                },
                Some(127),
                Some(147),
            ),
            (
                LlmTokenUsage {
                    cached_input_tokens: Some(20),
                    total_tokens: Some(120),
                    ..Default::default()
                },
                Some(100),
                Some(120),
            ),
            (LlmTokenUsage::default(), None, None),
        ];

        for (usage, non_cached, context) in cases {
            assert_eq!(usage.non_cached_tokens(), non_cached, "usage: {usage:?}");
            assert_eq!(
                usage.context_tokens_after_response(),
                context,
                "usage: {usage:?}"
            );
        }
    }

    #[test]
    fn provider_visible_messages_truncates_dangling_tool_call_before_user_append() {
        let messages = vec![
            LlmMessage::user("start"),
            LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call-1".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({"command": "sleep"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            },
            LlmMessage::user("next request after abort"),
        ];

        let visible = provider_visible_messages(messages);

        assert_eq!(visible, vec![LlmMessage::user("start")]);
    }

    #[test]
    fn provider_visible_messages_moves_mid_tool_round_user_message_after_the_results() {
        let assistant_call = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: "call-1".into(),
                name: "readFile".into(),
                arguments: serde_json::json!({"path": "notes.md"}),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        };
        let interleaved_user = LlmMessage::user("typed while the tool was pending");
        let result = LlmMessage::tool("readFile", "call-1", "answer", false);
        let followup = LlmMessage::assistant("continued");
        let messages = vec![
            LlmMessage::user("start"),
            assistant_call.clone(),
            interleaved_user.clone(),
            result.clone(),
            followup.clone(),
        ];

        // 用户插话落在未结算的工具轮次里:截断会让之后的一切从 provider 上下文
        // 永久消失(模型因上下文冻结而原地复读)。正确做法是保持协议顺序,把插话
        // 移到结果之后,内容全部保留。
        let visible = provider_visible_messages(messages);
        assert_eq!(
            visible,
            vec![
                LlmMessage::user("start"),
                assistant_call.clone(),
                result.clone(),
                interleaved_user.clone(),
                followup.clone(),
            ]
        );

        let shared: Vec<Arc<LlmMessage>> = vec![
            LlmMessage::user("start"),
            assistant_call,
            interleaved_user,
            result,
            followup,
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let shared_visible = provider_visible_shared_messages(shared);
        assert_eq!(
            shared_visible
                .iter()
                .map(|message| (**message).clone())
                .collect::<Vec<_>>(),
            visible
        );
    }

    #[test]
    fn provider_visible_messages_drops_unsettled_round_before_orphan_result() {
        let messages = vec![
            LlmMessage::user("start"),
            LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call-1".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({"command": "sleep"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            },
            LlmMessage::tool("shell", "call-other", "orphan", false),
            LlmMessage::user("after corruption"),
        ];

        // 孤儿结果属日志损坏:未结算的轮次本身不合法,一并裁掉。
        let visible = provider_visible_messages(messages);
        assert_eq!(visible, vec![LlmMessage::user("start")]);
    }

    #[test]
    fn provider_transcript_shared_messages_with_prefix_matches_reference_across_boundaries() {
        let tool_call = |call_id: &str| LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: call_id.into(),
                name: "read".into(),
                arguments: serde_json::json!({ "call": call_id }),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        };
        let entry = |message: LlmMessage| SharedTranscriptMessage {
            message: Arc::new(message),
            message_id: None,
            origin: None,
        };

        let cases = [
            // 覆盖 system / 空消息 / 跨边界 assistant 合并 / 跨边界工具轮次 / 轮次内用户插话。
            vec![
                entry(LlmMessage::system("stale-0")),
                entry(LlmMessage::user("u1")),
                entry(LlmMessage::assistant("")),
                entry(LlmMessage::assistant("thinking")),
                entry(tool_call("c1")),
                entry(LlmMessage::user("mid-round steer")),
                entry(LlmMessage::tool("read", "c1", "ok-1", false)),
                entry(LlmMessage::system("stale-mid")),
                entry(LlmMessage::assistant("after-1")),
                entry(tool_call("c2")),
                entry(LlmMessage::tool("read", "c2", "ok-2", false)),
                entry(LlmMessage::assistant("done")),
            ],
            // 覆盖跨边界孤儿 tool 结果截断与未结算尾部含插话缓冲。
            vec![
                entry(LlmMessage::user("u1")),
                entry(tool_call("c1")),
                entry(LlmMessage::user("mid-1")),
                entry(LlmMessage::tool("read", "c1", "ok-1", false)),
                entry(tool_call("c2")),
                entry(LlmMessage::user("mid-unsettled")),
                entry(LlmMessage::tool("read", "orphan", "bad", false)),
                entry(LlmMessage::user("unreachable")),
            ],
            // 覆盖末尾未结算工具调用且带插话（不触发重排，直接回退截断）。
            vec![
                entry(LlmMessage::user("u1")),
                entry(LlmMessage::assistant("a1")),
                entry(tool_call("c-dangling")),
                entry(LlmMessage::user("mid-dangling")),
            ],
        ];

        for (case_idx, transcript) in cases.iter().enumerate() {
            let expected_full = provider_transcript_shared_messages(transcript.clone());
            for prefix_len in 0..=transcript.len() + 1 {
                let (actual_full, actual_covered) =
                    provider_transcript_shared_messages_with_prefix(transcript.clone(), prefix_len);
                let actual_values: Vec<_> = actual_full
                    .iter()
                    .map(|item| (item.message.as_ref(), item.origin))
                    .collect();
                let expected_values: Vec<_> = expected_full
                    .iter()
                    .map(|item| (item.message.as_ref(), item.origin))
                    .collect();
                assert_eq!(
                    actual_values, expected_values,
                    "case {case_idx} prefix_len {prefix_len}: normalized transcript diverged"
                );
                let clamped = prefix_len.min(transcript.len());
                let expected_prefix =
                    provider_transcript_shared_messages(transcript[..clamped].to_vec());
                let expected_covered = expected_prefix
                    .iter()
                    .zip(expected_full.iter())
                    .take_while(|(lhs, rhs)| lhs.message.as_ref() == rhs.message.as_ref())
                    .count();
                assert_eq!(
                    actual_covered, expected_covered,
                    "case {case_idx} prefix_len {prefix_len}: covered count diverged"
                );
            }
        }
    }

    #[test]
    fn provider_visible_filters_empty_system_messages() {
        let messages = vec![LlmMessage::user("hello"), LlmMessage::system("")];
        let visible = provider_visible_messages(messages);
        assert_eq!(visible.len(), 1);
        assert!(matches!(visible[0].role, LlmRole::User));
    }

    #[test]
    fn provider_visible_shared_matches_owned_and_never_writes_through() {
        let assistant_text = LlmMessage::assistant("text");
        let assistant_tool_call = LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: "call-1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "sleep"}),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        };
        let tool_result = LlmMessage::tool("shell", "call-1", "ok", false);
        let messages = vec![
            LlmMessage::user("start"),
            assistant_text.clone(),
            assistant_tool_call.clone(),
            tool_result.clone(),
        ];
        let shared: Vec<Arc<LlmMessage>> = messages.iter().cloned().map(Arc::new).collect();

        let visible = provider_visible_shared_messages(shared.clone());

        // 与 owned 路径输出一致(assistant 文本并入带 tool call 的前一条)。
        assert_eq!(
            visible.iter().map(|m| (**m).clone()).collect::<Vec<_>>(),
            provider_visible_messages(messages)
        );
        // 合并走 copy-on-write:共享输入的消息体不被写穿。
        assert_eq!(*shared[1], assistant_text);
        assert_eq!(*shared[2], assistant_tool_call);
        assert!(Arc::ptr_eq(&shared[3], &visible[2]));
    }

    #[test]
    fn llm_request_keeps_shared_messages_and_transcript_shared_drops_system() {
        let call = Arc::new(LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                call_id: "call-1".into(),
                provider_call_id: Some("call-1".into()),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        });
        let result = Arc::new(LlmMessage::tool("read", "call-1", "payload", false));
        let request = LlmRequest::new(vec![Arc::clone(&call), Arc::clone(&result)], Vec::new());
        assert!(Arc::ptr_eq(&call, &request.messages[0]));
        assert!(Arc::ptr_eq(&result, &request.messages[1]));

        let system = Arc::new(LlmMessage::system("sys"));
        let user = Arc::new(LlmMessage::user("hi"));
        let transcript = provider_transcript_shared(vec![system, Arc::clone(&user)]);
        assert_eq!(transcript.len(), 1);
        assert!(Arc::ptr_eq(&user, &transcript[0]));
    }

    #[test]
    fn attachments_round_trip_preserves_image_filename() {
        let attachments = vec![MessageAttachment::image_png("screenshot.png", "abc123")];
        let message = LlmMessage::user_with_attachments("hello", &attachments);
        let round_trip = attachments_from_user_message(&message);
        assert_eq!(round_trip, attachments);
    }

    #[test]
    fn externalized_image_and_attachment_round_trip_and_collect_blob_ids() {
        let img_blob = SessionBlobRef {
            blob_id: format!("sha256-{}", "1".repeat(64)),
            byte_len: 128,
        };
        let doc_blob = SessionBlobRef {
            blob_id: format!("sha256-{}", "2".repeat(64)),
            byte_len: 2048,
        };
        let tool_blob = SessionBlobRef {
            blob_id: format!("sha256-{}", "3".repeat(64)),
            byte_len: 512,
        };

        let attachments = vec![
            MessageAttachment::from_blob("photo.png", "image/png", img_blob.clone()),
            MessageAttachment::from_blob("report.pdf", "application/pdf", doc_blob.clone()),
        ];
        let user_msg = LlmMessage::user_with_attachments("check these", &attachments);
        assert!(matches!(
            &user_msg.content[0],
            LlmContent::Image {
                source: InlineOrBlob::Blob(blob),
                media_type,
                filename,
            } if blob == &img_blob
                && media_type == "image/png"
                && filename.as_deref() == Some("photo.png")
        ));
        assert!(matches!(
            &user_msg.content[1],
            LlmContent::Attachment {
                blob,
                media_type,
                filename,
            } if blob == &doc_blob
                && media_type == "application/pdf"
                && filename.as_deref() == Some("report.pdf")
        ));
        assert_eq!(attachments_from_user_message(&user_msg), attachments);

        let serialized = serde_json::to_string(&user_msg).expect("serialize message");
        let deserialized: LlmMessage =
            serde_json::from_str(&serialized).expect("deserialize message");
        assert_eq!(deserialized, user_msg);

        let tool_msg = LlmMessage::tool(
            "read",
            "call-1",
            crate::tool::read_image::ReadToolInlinePayload::image_blob(
                "image/webp",
                tool_blob.clone(),
            )
            .to_content_string()
            .expect("serialize tool blob"),
            false,
        );
        let inline_only = LlmMessage::user_with_attachments(
            "inline",
            &[MessageAttachment::image_png("inline.png", "AAAA")],
        );
        let collected = collect_message_blob_ids(&[
            TranscriptMessage::plain(user_msg),
            TranscriptMessage::plain(tool_msg),
            TranscriptMessage::plain(inline_only),
        ]);
        assert_eq!(
            collected,
            vec![img_blob.blob_id, doc_blob.blob_id, tool_blob.blob_id]
        );
    }

    #[test]
    fn attachment_framing_preserves_semantics() {
        let message = LlmMessage::user_with_attachments(
            "",
            &[MessageAttachment::inline("note.txt", "body", "text/plain")],
        );
        let text = message
            .content
            .iter()
            .find_map(LlmContent::as_text)
            .expect("text attachment");
        assert!(text.starts_with("<attachment filename=\"note.txt\" media_type=\"text/plain\">"));
        assert!(text.ends_with("</attachment>"));
    }

    #[test]
    fn is_retryable_classifies_correctly() {
        // 恒可重试
        assert!(
            LlmError::Transport {
                message: "x".into()
            }
            .is_retryable()
        );
        assert!(
            LlmError::RateLimited {
                status: 429,
                retry_after_ms: None,
                message: "x".into(),
            }
            .is_retryable()
        );

        // ServerError 仅 408/500/502/503/504/529 可重试
        for retryable in [408, 500, 502, 503, 504, 529] {
            assert!(
                LlmError::ServerError {
                    status: retryable,
                    message: "x".into(),
                }
                .is_retryable(),
                "{retryable} should be retryable"
            );
        }
        assert!(
            !LlmError::ServerError {
                status: 501,
                message: "x".into(),
            }
            .is_retryable()
        );

        // 其余变体不可重试
        assert!(
            !LlmError::InvalidApiKey {
                status: 401,
                message: "x".into(),
            }
            .is_retryable()
        );
        assert!(
            !LlmError::ContextWindowExceeded {
                message: "x".into()
            }
            .is_retryable()
        );
        assert!(
            !LlmError::Unsupported {
                message: "x".into()
            }
            .is_retryable()
        );
        assert!(!LlmError::Interrupted.is_retryable());
    }

    #[test]
    fn llm_error_serializes_with_snake_case_kind_tag() {
        // 内部 tag = "kind",变体名 snake_case;struct 字段内联。
        let json = serde_json::to_value(LlmError::ContextWindowExceeded {
            message: "too big".into(),
        })
        .unwrap();
        assert_eq!(json["kind"], "context_window_exceeded");
        assert_eq!(json["message"], "too big");

        // RateLimited 省略 None 的 retry_after_ms
        let json = serde_json::to_value(LlmError::RateLimited {
            status: 429,
            retry_after_ms: None,
            message: "slow down".into(),
        })
        .unwrap();
        assert_eq!(json["kind"], "rate_limited");
        assert_eq!(json["status"], 429);
        assert!(json.get("retry_after_ms").is_none());

        // retry_after_ms 有值时序列化
        let json = serde_json::to_value(LlmError::RateLimited {
            status: 429,
            retry_after_ms: Some(1500),
            message: "slow down".into(),
        })
        .unwrap();
        assert_eq!(json["retry_after_ms"], 1500);

        // unit 变体只带 tag
        let json = serde_json::to_value(LlmError::Interrupted).unwrap();
        assert_eq!(json, serde_json::json!({"kind": "interrupted"}));
    }

    #[tokio::test]
    async fn collect_stream_text_clears_partial_output_on_retry() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(LlmEvent::ContentDelta {
            delta: "stale attempt ".into(),
        })
        .unwrap();
        tx.send(LlmEvent::Retrying {
            status: Some(502),
            attempt: 1,
            max_retries: 3,
            delay_ms: 10,
        })
        .unwrap();
        tx.send(LlmEvent::ContentDelta {
            delta: "fresh summary".into(),
        })
        .unwrap();
        tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        })
        .unwrap();
        drop(tx);

        let collected = collect_stream_text(rx).await.unwrap();
        assert_eq!(collected, "fresh summary");
    }
}
