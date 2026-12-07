//! 把 LLM message 历史与 EventPayload 投影成 ConversationBlockDto。

use std::collections::BTreeMap;

use astrcode_context::is_synthetic_context_message;
use astrcode_core::{
    event::{
        AssistantAttemptOutcome, DurableEventPayload, Event, EventPayload, LiveEventPayload,
        ToolCallOutcome, TranscriptRewriteReason,
    },
    llm::{
        LlmContent, LlmMessage, LlmRole, TranscriptMessage, TranscriptMessageOrigin,
        attachments_from_user_message,
    },
    tool::ToolResult,
    types::{EventId, ToolCallId},
};
use astrcode_protocol::http::{
    ConversationBlockDto, ConversationBlockStatusDto, ConversationDeltaDto, ToolCallStatusDto,
};
use astrcode_session_projection::{CompactionView, SequencedLlmMessage, SessionArtifactView};

use super::{
    args::{format_args_inline, project_tool_arguments},
    tool_terminal_metadata,
};

/// 对话 UI 中 compact 卡片的稳定 block id（多次 compact 时 upsert / 刷新替换）。
pub(in crate::http) const COMPACT_SUMMARY_BLOCK_ID: &str = "compact-current";

/// 仅用于对话展示：返回最近一次 compact 记录。
pub(in crate::http) fn latest_compaction(
    compactions: &[CompactionView],
) -> Option<&CompactionView> {
    compactions.iter().max_by_key(|compaction| compaction.seq)
}

/// 将 compact 记录投影为对话 block（插在保留消息之前）。
pub(in crate::http) fn compact_summary_block(compaction: &CompactionView) -> ConversationBlockDto {
    ConversationBlockDto::CompactSummary {
        id: COMPACT_SUMMARY_BLOCK_ID.to_string(),
        summary: compaction.summary.clone(),
        trigger: compaction.trigger.clone(),
        pre_tokens: compaction.pre_tokens,
        post_tokens: compaction.post_tokens,
        transcript_path: compaction.transcript_path.clone(),
    }
}

/// 构建 live、replay 和 snapshot 共用的流式助手 block。
pub(in crate::http) fn streaming_assistant_block(
    id: String,
    text: String,
    reasoning_content: Option<String>,
) -> ConversationBlockDto {
    ConversationBlockDto::Assistant {
        id,
        text,
        reasoning_content,
        storage_seq: None,
        status: ConversationBlockStatusDto::Streaming,
    }
}

pub(in crate::http) fn tool_call_block(
    id: String,
    name: &str,
    arguments: Option<serde_json::Value>,
    status: ToolCallStatusDto,
) -> ConversationBlockDto {
    ConversationBlockDto::ToolCall {
        id,
        name: name.to_owned(),
        arguments: arguments
            .as_ref()
            .map_or_else(String::new, format_args_inline),
        text: String::new(),
        status,
        metadata: None,
        approval: None,
        arguments_json: arguments.map(Box::new),
    }
}

/// 为单个可见 block 的 payload 构建共享投影。
pub(in crate::http) fn block_from_payload(event: &Event) -> Option<ConversationBlockDto> {
    match &event.payload {
        EventPayload::Durable(payload) => durable_block_from_payload(payload, &event.id, event.seq),
        EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
            Some(ConversationBlockDto::Error {
                id: event.id.to_string(),
                message: message.clone(),
            })
        },
        EventPayload::Live(_) => None,
    }
}

pub(in crate::http) fn durable_block_from_payload(
    payload: &DurableEventPayload,
    event_id: &EventId,
    seq: Option<u64>,
) -> Option<ConversationBlockDto> {
    match payload {
        DurableEventPayload::UserMessage {
            message_id,
            text,
            attachments,
            ..
        } => Some(ConversationBlockDto::User {
            id: message_id.to_string(),
            text: text.clone(),
            attachments: attachments.iter().cloned().map(Into::into).collect(),
        }),
        DurableEventPayload::AssistantMessage {
            message_id,
            text,
            reasoning_content,
            outcome,
            ..
        } => Some(ConversationBlockDto::Assistant {
            id: message_id.to_string(),
            text: text.clone(),
            reasoning_content: reasoning_content.clone(),
            storage_seq: seq,
            status: match outcome {
                AssistantAttemptOutcome::Completed => ConversationBlockStatusDto::Complete,
                AssistantAttemptOutcome::Failed { .. } => ConversationBlockStatusDto::Error,
                AssistantAttemptOutcome::Cancelled => ConversationBlockStatusDto::Cancelled,
            },
        }),
        DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        } => Some(tool_call_block(
            call_id.to_string(),
            tool_name,
            Some(project_tool_arguments(arguments)),
            ToolCallStatusDto::Pending,
        )),
        DurableEventPayload::ErrorOccurred { message, .. }
        | DurableEventPayload::UserInputDiscarded {
            reason: message, ..
        } => Some(ConversationBlockDto::Error {
            id: event_id.to_string(),
            message: message.clone(),
        }),
        DurableEventPayload::TranscriptRewritten {
            reason: TranscriptRewriteReason::Compaction(details),
            ..
        } => Some(ConversationBlockDto::CompactSummary {
            id: COMPACT_SUMMARY_BLOCK_ID.to_string(),
            summary: details.summary.clone(),
            trigger: details.trigger.clone(),
            pre_tokens: details.pre_tokens,
            post_tokens: details.post_tokens,
            transcript_path: details.transcript_path.clone(),
        }),
        DurableEventPayload::RecapGenerated { text, source } => Some(ConversationBlockDto::Recap {
            id: event_id.to_string(),
            text: text.clone(),
            source: source.clone(),
        }),
        _ => None,
    }
}

pub(in crate::http) fn tool_call_status(outcome: ToolCallOutcome) -> ToolCallStatusDto {
    match outcome {
        ToolCallOutcome::Completed => ToolCallStatusDto::Complete,
        ToolCallOutcome::Failed => ToolCallStatusDto::Failed,
        ToolCallOutcome::Cancelled => ToolCallStatusDto::Cancelled,
        ToolCallOutcome::Interrupted => ToolCallStatusDto::Interrupted,
    }
}

pub(super) fn tool_settlement_delta(
    call_id: &ToolCallId,
    outcome: ToolCallOutcome,
    result: &ToolResult,
) -> ConversationDeltaDto {
    ConversationDeltaDto::ToolCallSettled {
        call_id: call_id.to_string(),
        status: tool_call_status(outcome),
        text: result.content.clone(),
        metadata: tool_terminal_metadata(&result.metadata, result.duration_ms),
    }
}

pub(in crate::http) fn transcript_blocks(
    messages: &[SequencedLlmMessage],
    artifacts: &[SessionArtifactView],
    forkable_after_seq: Option<u64>,
) -> Vec<ConversationBlockDto> {
    let mut blocks = sequenced_message_blocks(messages, forkable_after_seq);
    blocks.extend(artifacts.iter().map(|artifact| SequencedConversationBlock {
        seq: artifact.seq(),
        block: transcript_artifact_block(artifact),
    }));
    blocks.sort_by_key(|entry| entry.seq);
    blocks.into_iter().map(|entry| entry.block).collect()
}

pub(in crate::http) fn persisted_transcript_blocks(
    messages: &[TranscriptMessage],
    source_seq: u64,
) -> Vec<ConversationBlockDto> {
    message_entries_to_blocks(
        messages
            .iter()
            .map(|entry| (&entry.message, source_seq, entry.origin)),
        None,
    )
    .into_iter()
    .map(|entry| entry.block)
    .collect()
}

struct SequencedConversationBlock {
    seq: u64,
    block: ConversationBlockDto,
}

fn sequenced_message_blocks(
    messages: &[SequencedLlmMessage],
    forkable_after_seq: Option<u64>,
) -> Vec<SequencedConversationBlock> {
    message_entries_to_blocks(
        messages
            .iter()
            .map(|entry| (entry.message.as_ref(), entry.updated_seq, entry.origin)),
        forkable_after_seq,
    )
}

fn message_entries_to_blocks<'a>(
    entries: impl Iterator<Item = (&'a LlmMessage, u64, Option<TranscriptMessageOrigin>)>,
    forkable_after_seq: Option<u64>,
) -> Vec<SequencedConversationBlock> {
    let mut blocks = Vec::new();
    let mut tool_block_indices = BTreeMap::new();

    for (index, (message, updated_seq, origin)) in entries.enumerate() {
        if origin == Some(TranscriptMessageOrigin::TurnAborted)
            || is_synthetic_context_message(message)
        {
            continue;
        }
        let id = format!("snapshot-message-{index}");
        match message.role {
            LlmRole::User => blocks.push(SequencedConversationBlock {
                seq: updated_seq,
                block: ConversationBlockDto::User {
                    id,
                    text: visible_ui_text(message),
                    attachments: attachments_from_user_message(message)
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                },
            }),
            LlmRole::Assistant => {
                let text = visible_ui_text(message);
                if !text.trim().is_empty() || message.reasoning_content.is_some() {
                    blocks.push(SequencedConversationBlock {
                        seq: updated_seq,
                        block: ConversationBlockDto::Assistant {
                            id,
                            text,
                            reasoning_content: message.reasoning_content.clone(),
                            storage_seq: forkable_after_seq
                                .is_none_or(|seq| updated_seq > seq)
                                .then_some(updated_seq),
                            status: match origin {
                                Some(TranscriptMessageOrigin::AssistantFailed) => {
                                    ConversationBlockStatusDto::Error
                                },
                                Some(TranscriptMessageOrigin::AssistantCancelled) => {
                                    ConversationBlockStatusDto::Cancelled
                                },
                                _ => ConversationBlockStatusDto::Complete,
                            },
                        },
                    });
                }
                for content in &message.content {
                    let LlmContent::ToolCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } = content
                    else {
                        continue;
                    };
                    let block_index = blocks.len();
                    blocks.push(SequencedConversationBlock {
                        seq: updated_seq,
                        block: tool_call_block(
                            call_id.clone(),
                            name,
                            Some(arguments.clone()),
                            ToolCallStatusDto::Pending,
                        ),
                    });
                    tool_block_indices.insert(call_id.clone(), block_index);
                }
            },
            LlmRole::Tool => {
                push_tool_result_block(
                    &mut blocks,
                    &tool_block_indices,
                    message,
                    id,
                    updated_seq,
                    origin,
                );
            },
            LlmRole::System => blocks.push(SequencedConversationBlock {
                seq: updated_seq,
                block: ConversationBlockDto::SystemNote {
                    id,
                    text: visible_ui_text(message),
                },
            }),
        }
    }

    blocks
}

fn push_tool_result_block(
    blocks: &mut Vec<SequencedConversationBlock>,
    tool_block_indices: &BTreeMap<String, usize>,
    message: &LlmMessage,
    fallback_id: String,
    seq: u64,
    origin: Option<TranscriptMessageOrigin>,
) {
    let fallback_name = message.name.clone().unwrap_or_else(|| "tool".into());
    let mut pushed_result = false;

    for content in &message.content {
        let LlmContent::ToolResult {
            tool_call_id,
            content,
            ..
        } = content
        else {
            continue;
        };
        let status = tool_status_from_message(origin);
        if let Some(block_index) = tool_block_indices.get(tool_call_id)
            && let Some(SequencedConversationBlock {
                block:
                    ConversationBlockDto::ToolCall {
                        text,
                        status: block_status,
                        ..
                    },
                ..
            }) = blocks.get_mut(*block_index)
        {
            text.clone_from(content);
            *block_status = status;
            pushed_result = true;
            continue;
        }
        blocks.push(SequencedConversationBlock {
            seq,
            block: fallback_tool_block(
                tool_call_id.clone(),
                fallback_name.clone(),
                content.clone(),
                status,
            ),
        });
        pushed_result = true;
    }

    if !pushed_result {
        blocks.push(SequencedConversationBlock {
            seq,
            block: fallback_tool_block(
                fallback_id,
                fallback_name,
                visible_ui_text(message),
                tool_status_from_message(origin),
            ),
        });
    }
}

/// 无匹配 block 时的兜底 ToolCall 呈现，字段除 id/name/text/status 外均为空。
fn fallback_tool_block(
    id: String,
    name: String,
    text: String,
    status: ToolCallStatusDto,
) -> ConversationBlockDto {
    ConversationBlockDto::ToolCall {
        id,
        name,
        arguments: String::new(),
        text,
        status,
        metadata: None,
        approval: None,
        arguments_json: None,
    }
}

fn tool_status_from_message(origin: Option<TranscriptMessageOrigin>) -> ToolCallStatusDto {
    match origin {
        Some(TranscriptMessageOrigin::ToolCallFailed) => ToolCallStatusDto::Failed,
        Some(TranscriptMessageOrigin::ToolCallCancelled) => ToolCallStatusDto::Cancelled,
        Some(TranscriptMessageOrigin::ToolCallInterrupted) => ToolCallStatusDto::Interrupted,
        // `ToolResult.is_error` describes result semantics, not tool-call lifecycle.
        _ => ToolCallStatusDto::Complete,
    }
}

fn transcript_artifact_block(artifact: &SessionArtifactView) -> ConversationBlockDto {
    match artifact {
        SessionArtifactView::Error { id, message, .. } => ConversationBlockDto::Error {
            id: id.clone(),
            message: message.clone(),
        },
        SessionArtifactView::Recap {
            id, text, source, ..
        } => ConversationBlockDto::Recap {
            id: id.clone(),
            text: text.clone(),
            source: source.clone(),
        },
    }
}

/// 提取 UI 可展示的文本：跳过 ToolCall/Image（与 compaction 用的
/// `visible_message_text` 不同——后者会把工具调用渲染成文本给摘要模型读）。
fn visible_ui_text(message: &LlmMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            LlmContent::ToolCall { .. }
            | LlmContent::Image { .. }
            | LlmContent::Attachment { .. }
            | LlmContent::Thinking { .. }
            | LlmContent::RedactedThinking { .. }
            | LlmContent::ToolReference { .. } => None,
            other => Some(other.to_display_text()),
        })
        .collect()
}

async fn hydrate_attachment_content(
    session_id: &astrcode_core::types::SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    attachment: &astrcode_core::message_attachment::MessageAttachment,
) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    let blob_ref = attachment.blob_ref()?;
    Some(
        match store.read_session_blob(session_id, &blob_ref.blob_id).await {
            Ok(bytes) if attachment.is_image() => BASE64_STANDARD.encode(&bytes),
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    blob_id = %blob_ref.blob_id,
                    %error,
                    "failed to hydrate session attachment blob for HTTP response"
                );
                String::new()
            },
        },
    )
}

pub(in crate::http) async fn hydrate_attachments_to_dtos(
    session_id: &astrcode_core::types::SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    attachments: &[astrcode_core::message_attachment::MessageAttachment],
) -> Vec<astrcode_protocol::http::PromptAttachmentDto> {
    let mut dtos = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let content = match hydrate_attachment_content(session_id, store, attachment).await {
            Some(hydrated) => hydrated,
            None => attachment.inline_content().unwrap_or_default().to_owned(),
        };
        dtos.push(astrcode_protocol::http::PromptAttachmentDto {
            filename: attachment.filename.clone(),
            content,
            media_type: attachment.media_type.clone(),
        });
    }
    dtos
}

pub(in crate::http) async fn hydrate_event_for_http(
    session_id: &astrcode_core::types::SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    event: &astrcode_core::event::Event,
) -> Option<astrcode_core::event::Event> {
    let EventPayload::Durable(DurableEventPayload::UserMessage { attachments, .. }) =
        &event.payload
    else {
        return None;
    };
    if !attachments.iter().any(|att| att.is_externalized()) {
        return None;
    }
    let mut cloned = event.clone();
    if let EventPayload::Durable(DurableEventPayload::UserMessage { attachments, .. }) =
        &mut cloned.payload
    {
        for attachment in attachments {
            if let Some(content) = hydrate_attachment_content(session_id, store, attachment).await {
                attachment.data = astrcode_core::blob::InlineOrBlob::Inline(content);
            }
        }
    }
    Some(cloned)
}

pub(in crate::http) fn collect_snapshot_externalized_attachments(
    messages: &[SequencedLlmMessage],
) -> std::collections::HashMap<String, Vec<astrcode_core::message_attachment::MessageAttachment>> {
    let mut raw_by_block_id = std::collections::HashMap::new();
    for (index, seq_msg) in messages.iter().enumerate() {
        if seq_msg.message.role != LlmRole::User
            || seq_msg.origin == Some(TranscriptMessageOrigin::TurnAborted)
            || is_synthetic_context_message(&seq_msg.message)
        {
            continue;
        }
        let raw = attachments_from_user_message(&seq_msg.message);
        if raw.iter().any(|att| att.is_externalized()) {
            raw_by_block_id.insert(format!("snapshot-message-{index}"), raw);
        }
    }
    raw_by_block_id
}

pub(in crate::http) async fn hydrate_collected_snapshot_user_blocks(
    session_id: &astrcode_core::types::SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    raw_by_block_id: std::collections::HashMap<
        String,
        Vec<astrcode_core::message_attachment::MessageAttachment>,
    >,
    blocks: &mut [ConversationBlockDto],
) {
    if raw_by_block_id.is_empty() {
        return;
    }
    for block in blocks {
        if let ConversationBlockDto::User {
            id, attachments, ..
        } = block
            && let Some(raw) = raw_by_block_id.get(id.as_str())
        {
            *attachments = hydrate_attachments_to_dtos(session_id, store, raw).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_core::llm::{
        LlmContent, LlmMessage, LlmRole, TranscriptMessageOrigin, turn_aborted_context_message,
    };
    use astrcode_session_projection::SequencedLlmMessage;

    use super::*;

    #[test]
    fn transcript_blocks_interprets_message_origins() {
        let messages = vec![
            SequencedLlmMessage {
                message: Arc::new(LlmMessage::user("visible")),
                updated_seq: 1,
                origin: None,
            },
            SequencedLlmMessage {
                message: Arc::new(turn_aborted_context_message()),
                updated_seq: 2,
                origin: Some(TranscriptMessageOrigin::TurnAborted),
            },
        ];

        let blocks = transcript_blocks(&messages, &[], None);

        assert_eq!(blocks.len(), 1);
        assert!(matches!(
            &blocks[0],
            ConversationBlockDto::User { text, .. } if text == "visible"
        ));

        let cases = [
            ("complete", None, false, ToolCallStatusDto::Complete),
            (
                "completed-error-result",
                None,
                true,
                ToolCallStatusDto::Complete,
            ),
            (
                "failed",
                Some(TranscriptMessageOrigin::ToolCallFailed),
                true,
                ToolCallStatusDto::Failed,
            ),
            (
                "cancelled",
                Some(TranscriptMessageOrigin::ToolCallCancelled),
                true,
                ToolCallStatusDto::Cancelled,
            ),
        ];
        let mut messages = vec![SequencedLlmMessage {
            message: Arc::new(LlmMessage {
                role: LlmRole::Assistant,
                content: cases
                    .iter()
                    .map(|(call_id, ..)| LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: (*call_id).into(),
                        name: "probe".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    })
                    .collect(),
                name: None,
                reasoning_content: None,
            }),
            updated_seq: 1,
            origin: None,
        }];
        messages.extend(
            cases
                .iter()
                .enumerate()
                .map(
                    |(index, (call_id, origin, is_error, _))| SequencedLlmMessage {
                        message: Arc::new(LlmMessage::tool("probe", *call_id, *call_id, *is_error)),
                        updated_seq: index as u64 + 2,
                        origin: *origin,
                    },
                ),
        );

        let statuses = transcript_blocks(&messages, &[], None)
            .iter()
            .map(|block| {
                let ConversationBlockDto::ToolCall { status, .. } = block else {
                    panic!("expected tool block");
                };
                *status
            })
            .collect::<Vec<_>>();

        assert_eq!(
            statuses,
            cases
                .into_iter()
                .map(|(_, _, _, status)| status)
                .collect::<Vec<_>>()
        );
        for (origin, expected_status) in [
            (
                TranscriptMessageOrigin::AssistantFailed,
                ConversationBlockStatusDto::Error,
            ),
            (
                TranscriptMessageOrigin::AssistantCancelled,
                ConversationBlockStatusDto::Cancelled,
            ),
        ] {
            let messages = [SequencedLlmMessage {
                message: Arc::new(LlmMessage::assistant("partial answer")),
                updated_seq: 1,
                origin: Some(origin),
            }];
            assert!(
                matches!(transcript_blocks(&messages, &[], None).as_slice(), [ConversationBlockDto::Assistant { status, text, .. }] if *status == expected_status && text == "partial answer")
            );
        }
    }

    #[test]
    fn transcript_blocks_only_exposes_precise_fork_points() {
        let messages = [
            SequencedLlmMessage {
                message: Arc::new(LlmMessage::assistant("compacted reply")),
                updated_seq: 5,
                origin: None,
            },
            SequencedLlmMessage {
                message: Arc::new(LlmMessage::assistant("tail reply")),
                updated_seq: 8,
                origin: None,
            },
        ];

        let blocks = transcript_blocks(&messages, &[], Some(5));

        assert!(matches!(
            blocks.as_slice(),
            [
                ConversationBlockDto::Assistant {
                    storage_seq: None,
                    ..
                },
                ConversationBlockDto::Assistant {
                    storage_seq: Some(8),
                    ..
                }
            ]
        ));
    }
}
