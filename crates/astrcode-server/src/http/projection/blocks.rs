//! 把 LLM message 历史与 EventPayload 投影成 ConversationBlockDto。

use std::collections::BTreeMap;

use astrcode_core::{
    event::{
        AssistantAttemptOutcome, DurableEventPayload, Event, EventPayload, LiveEventPayload,
        ToolCallOutcome, TranscriptRewriteReason,
    },
    llm::{
        LlmContent, LlmMessage, TranscriptMessage, TranscriptMessageOrigin,
        attachments_from_user_message,
    },
    tool::ToolResult,
    types::{EventId, ToolCallId},
};
use astrcode_protocol::http::{
    ConversationBlockDto, ConversationBlockStatusDto, ConversationDeltaDto, PromptAttachmentDto,
    ToolCallStatusDto,
};
use astrcode_session_projection::{TranscriptItem, TranscriptWalkOptions, walk_persisted_messages};

use super::{
    args::{format_args_inline, project_tool_arguments},
    tool_terminal_metadata,
};

/// 对话 UI 中 compact 卡片的稳定 block id（多次 compact 时 upsert / 刷新替换）。
pub(in crate::http) const COMPACT_SUMMARY_BLOCK_ID: &str = "compact-current";

/// 构建 live、replay 和 state 共用的流式助手 block。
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
            attachments: attachments
                .iter()
                .map(PromptAttachmentDto::unhydrated_from)
                .collect(),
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

pub(in crate::http) fn persisted_transcript_blocks(
    messages: &[TranscriptMessage],
    source_seq: u64,
) -> Vec<ConversationBlockDto> {
    let mut blocks = Vec::new();
    let mut tool_block_indices: BTreeMap<&str, usize> = BTreeMap::new();

    walk_persisted_messages(
        messages,
        TranscriptWalkOptions {
            skip_synthetic: true,
            distinguish_compact_summary: false,
        },
        |item| match item {
            TranscriptItem::User { index, message } => blocks.push(ConversationBlockDto::User {
                id: format!("snapshot-message-{index}"),
                text: visible_ui_text(message),
                attachments: attachments_from_user_message(message)
                    .iter()
                    .map(PromptAttachmentDto::unhydrated_from)
                    .collect(),
            }),
            TranscriptItem::AssistantMessage {
                index,
                message,
                origin,
            } => {
                let text = visible_ui_text(message);
                if !text.trim().is_empty() || message.reasoning_content.is_some() {
                    blocks.push(ConversationBlockDto::Assistant {
                        id: format!("snapshot-message-{index}"),
                        text,
                        reasoning_content: message.reasoning_content.clone(),
                        storage_seq: Some(source_seq),
                        status: match origin {
                            Some(TranscriptMessageOrigin::AssistantFailed) => {
                                ConversationBlockStatusDto::Error
                            },
                            Some(TranscriptMessageOrigin::AssistantCancelled) => {
                                ConversationBlockStatusDto::Cancelled
                            },
                            _ => ConversationBlockStatusDto::Complete,
                        },
                    });
                }
            },
            TranscriptItem::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let block_index = blocks.len();
                blocks.push(tool_call_block(
                    call_id.to_owned(),
                    name,
                    Some(arguments.clone()),
                    ToolCallStatusDto::Pending,
                ));
                tool_block_indices.insert(call_id, block_index);
            },
            TranscriptItem::ToolResult {
                message,
                origin,
                tool_call_id,
                content,
                ..
            } => {
                let status = tool_status_from_message(origin);
                if let Some(&block_index) = tool_block_indices.get(tool_call_id)
                    && let Some(ConversationBlockDto::ToolCall {
                        text,
                        status: block_status,
                        ..
                    }) = blocks.get_mut(block_index)
                {
                    text.clear();
                    text.push_str(content);
                    *block_status = status;
                } else {
                    let fallback_name = message.name.clone().unwrap_or_else(|| "tool".into());
                    blocks.push(fallback_tool_block(
                        tool_call_id.to_owned(),
                        fallback_name,
                        content.to_owned(),
                        status,
                    ));
                }
            },
            TranscriptItem::UnstructuredTool {
                index,
                message,
                origin,
            } => {
                let fallback_name = message.name.clone().unwrap_or_else(|| "tool".into());
                blocks.push(fallback_tool_block(
                    format!("snapshot-message-{index}"),
                    fallback_name,
                    visible_ui_text(message),
                    tool_status_from_message(origin),
                ));
            },
            TranscriptItem::System { index, message } => {
                blocks.push(ConversationBlockDto::SystemNote {
                    id: format!("snapshot-message-{index}"),
                    text: visible_ui_text(message),
                });
            },
            TranscriptItem::CompactSummary { .. } => {},
        },
    );

    blocks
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
        dtos.push(PromptAttachmentDto::from_message_attachment_with_content(
            attachment, content,
        ));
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

#[cfg(test)]
mod tests {
    use astrcode_core::llm::{
        LlmContent, LlmMessage, LlmRole, TranscriptMessage, TranscriptMessageOrigin,
        turn_aborted_context_message,
    };

    use super::*;

    #[test]
    fn persisted_transcript_blocks_interprets_message_origins() {
        let messages = vec![
            TranscriptMessage {
                message_id: None,
                message: LlmMessage::user("visible"),
                origin: None,
            },
            TranscriptMessage {
                message_id: None,
                message: turn_aborted_context_message(),
                origin: Some(TranscriptMessageOrigin::TurnAborted),
            },
        ];

        let blocks = persisted_transcript_blocks(&messages, 1);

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
        let mut messages = vec![TranscriptMessage {
            message_id: None,
            message: LlmMessage {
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
            },
            origin: None,
        }];
        messages.extend(
            cases
                .iter()
                .map(|(call_id, origin, is_error, _)| TranscriptMessage {
                    message_id: None,
                    message: LlmMessage::tool("probe", *call_id, *call_id, *is_error),
                    origin: *origin,
                }),
        );

        let statuses = persisted_transcript_blocks(&messages, 1)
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
            let messages = [TranscriptMessage {
                message_id: None,
                message: LlmMessage::assistant("partial answer"),
                origin: Some(origin),
            }];
            assert!(matches!(
                persisted_transcript_blocks(&messages, 4).as_slice(),
                [ConversationBlockDto::Assistant {
                    status,
                    text,
                    storage_seq: Some(4),
                    ..
                }] if *status == expected_status && text == "partial answer"
            ));
        }
    }
}
