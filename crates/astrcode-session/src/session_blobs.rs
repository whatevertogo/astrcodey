//! Session-level blob externalization (before durable persistence) and hydration
//! (at the outbound provider boundary).

use std::sync::Arc;

use astrcode_core::{
    blob::{InlineOrBlob, SessionBlobRef},
    llm::{LlmContent, LlmMessage, format_text_attachment},
    message_attachment::MessageAttachment,
    tool::read_image::ReadToolInlinePayload,
    user_input::UserInput,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use crate::{session::Session, session_error::SessionError, tool_types::ToolResultCommit};

/// Externalize image/non-text/oversized attachments in `input` to `<session>/blobs/` before
/// durable persistence (`UserInputAccepted` / `UserMessage`). Idempotent on already-externalized
/// attachments.
pub(crate) async fn externalize_user_input(
    session: &Session,
    mut input: UserInput,
) -> Result<UserInput, SessionError> {
    input.attachments = externalize_attachments(session, input.attachments).await?;
    Ok(input)
}

/// Externalize eligible attachments into content-addressed session blobs.
pub(crate) async fn externalize_attachments(
    session: &Session,
    attachments: Vec<MessageAttachment>,
) -> Result<Vec<MessageAttachment>, SessionError> {
    if !attachments
        .iter()
        .any(MessageAttachment::should_externalize)
    {
        return Ok(attachments);
    }
    let mut result = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if !attachment.should_externalize() {
            result.push(attachment);
            continue;
        }
        let is_image = attachment.is_image();
        let InlineOrBlob::Inline(content) = attachment.data else {
            result.push(attachment);
            continue;
        };
        let raw_bytes = if is_image {
            BASE64_STANDARD.decode(&content).map_err(|error| {
                SessionError::Storage(astrcode_storage::StorageError::InvalidEvent(format!(
                    "invalid base64 image attachment `{}`: {error}",
                    attachment.filename
                )))
            })?
        } else {
            content.into_bytes()
        };
        let blob_ref = session.write_session_blob(raw_bytes).await?;
        result.push(MessageAttachment::from_blob(
            attachment.filename,
            attachment.media_type,
            blob_ref,
        ));
    }
    Ok(result)
}

/// Externalize inline base64 image payloads produced by tools (e.g., `read` on image files)
/// into `<session>/blobs/` and rewrite the committed content to an externalized `image` blob ref.
pub(crate) async fn externalize_image_tool_result(
    session: &Session,
    result: &mut ToolResultCommit,
) -> Result<(), SessionError> {
    if result.result().is_error {
        return Ok(());
    }
    let Some((base64_data, media_type)) =
        ReadToolInlinePayload::parse_image(&result.result().content)
    else {
        return Ok(());
    };
    let raw_bytes = BASE64_STANDARD.decode(&base64_data).map_err(|error| {
        SessionError::Storage(astrcode_storage::StorageError::InvalidEvent(format!(
            "invalid base64 image tool result: {error}"
        )))
    })?;
    let blob_ref = session.write_session_blob(raw_bytes).await?;
    let compact_ref = ReadToolInlinePayload::image_blob(media_type, blob_ref)
        .to_content_string()
        .map_err(|error| {
            SessionError::Storage(astrcode_storage::StorageError::InvalidEvent(format!(
                "serialize image blob reference: {error}"
            )))
        })?;
    result.replace_content(compact_ref);
    Ok(())
}

/// Maximum number of recent images hydrated inline per outbound provider request.
///
/// Older already-seen image blob references are replaced with lightweight deterministic text
/// markers (without deleting blobs on disk) to prevent runaway vision-token inflation and
/// provider image-count limits.
pub(crate) const MAX_INLINE_HISTORY_IMAGES: usize = 6;

/// Hydrate any externalized `LlmContent::Image`, `LlmContent::Attachment`, or
/// `ReadToolInlinePayload::Image` blob ref right before sending to a provider.
/// Zero-allocation fast path when no blob refs exist.
pub(crate) async fn hydrate_messages_for_provider(
    session: &Session,
    messages: Vec<Arc<LlmMessage>>,
) -> Result<Vec<Arc<LlmMessage>>, SessionError> {
    hydrate_messages_for_store_with_image_limit(
        session.runtime().store().as_ref(),
        session.id(),
        messages,
        MAX_INLINE_HISTORY_IMAGES,
    )
    .await
}

/// Hydrate blob references for any session stored in `store` without requiring a live `Session`.
pub async fn hydrate_messages_for_store(
    store: &dyn astrcode_storage::SessionStore,
    session_id: &astrcode_core::types::SessionId,
    messages: Vec<Arc<LlmMessage>>,
) -> Result<Vec<Arc<LlmMessage>>, SessionError> {
    hydrate_messages_for_store_with_image_limit(
        store,
        session_id,
        messages,
        MAX_INLINE_HISTORY_IMAGES,
    )
    .await
}

#[cfg(test)]
async fn hydrate_messages_for_provider_with_image_limit(
    session: &Session,
    messages: Vec<Arc<LlmMessage>>,
    max_inline_images: usize,
) -> Result<Vec<Arc<LlmMessage>>, SessionError> {
    hydrate_messages_for_store_with_image_limit(
        session.runtime().store().as_ref(),
        session.id(),
        messages,
        max_inline_images,
    )
    .await
}

enum HydrationTarget {
    ImageBlob {
        image_ordinal: usize,
    },
    Attachment,
    ToolImageBlob {
        image_ordinal: usize,
        blob_ref: SessionBlobRef,
        media_type: String,
    },
}

struct HydrationOp {
    msg_idx: usize,
    block_idx: usize,
    target: HydrationTarget,
}

async fn hydrate_messages_for_store_with_image_limit(
    store: &dyn astrcode_storage::SessionStore,
    session_id: &astrcode_core::types::SessionId,
    mut messages: Vec<Arc<LlmMessage>>,
    max_inline_images: usize,
) -> Result<Vec<Arc<LlmMessage>>, SessionError> {
    // 单遍扫描完成图片计数与需要水合的块规划，避免对每个工具结果反复 JSON 解析 `parse_image_blob`。
    let mut total_images = 0usize;
    let mut ops = Vec::new();
    for (msg_idx, message) in messages.iter().enumerate() {
        for (block_idx, block) in message.content.iter().enumerate() {
            match block {
                LlmContent::Image { source, .. } => {
                    let image_ordinal = total_images;
                    total_images += 1;
                    if source.is_blob() {
                        ops.push(HydrationOp {
                            msg_idx,
                            block_idx,
                            target: HydrationTarget::ImageBlob { image_ordinal },
                        });
                    }
                },
                LlmContent::Attachment { .. } => {
                    ops.push(HydrationOp {
                        msg_idx,
                        block_idx,
                        target: HydrationTarget::Attachment,
                    });
                },
                LlmContent::ToolResult {
                    content,
                    is_error: false,
                    ..
                } => {
                    if let Some((blob_ref, media_type)) =
                        ReadToolInlinePayload::parse_image_blob(content)
                    {
                        let image_ordinal = total_images;
                        total_images += 1;
                        ops.push(HydrationOp {
                            msg_idx,
                            block_idx,
                            target: HydrationTarget::ToolImageBlob {
                                image_ordinal,
                                blob_ref,
                                media_type,
                            },
                        });
                    } else if ReadToolInlinePayload::is_inline_image_json(content) {
                        total_images += 1;
                    }
                },
                _ => {},
            }
        }
    }

    if ops.is_empty() {
        return Ok(messages);
    }

    let offload_before_ordinal = total_images.saturating_sub(max_inline_images);
    let mut ops_iter = ops.into_iter().peekable();
    while let Some(first_op) = ops_iter.next() {
        let msg_idx = first_op.msg_idx;
        let mut next = (*messages[msg_idx]).clone();
        apply_hydration_op(
            store,
            session_id,
            &mut next,
            first_op,
            offload_before_ordinal,
        )
        .await?;
        while let Some(op) = ops_iter.next_if(|op| op.msg_idx == msg_idx) {
            apply_hydration_op(store, session_id, &mut next, op, offload_before_ordinal).await?;
        }
        messages[msg_idx] = Arc::new(next);
    }
    Ok(messages)
}

async fn apply_hydration_op(
    store: &dyn astrcode_storage::SessionStore,
    session_id: &astrcode_core::types::SessionId,
    message: &mut LlmMessage,
    op: HydrationOp,
    offload_before_ordinal: usize,
) -> Result<(), SessionError> {
    let Some(block) = message.content.get_mut(op.block_idx) else {
        return Ok(());
    };
    match op.target {
        HydrationTarget::ImageBlob { image_ordinal } => {
            if let LlmContent::Image {
                media_type, source, ..
            } = block
                && let InlineOrBlob::Blob(blob_ref) = source
            {
                if image_ordinal < offload_before_ordinal {
                    *block = LlmContent::Text {
                        text: format_offloaded_image_notice(&blob_ref.blob_id, media_type, false),
                    };
                } else {
                    let raw_bytes = store
                        .read_session_blob(session_id, &blob_ref.blob_id)
                        .await?;
                    *source = InlineOrBlob::Inline(BASE64_STANDARD.encode(&raw_bytes));
                }
            }
        },
        HydrationTarget::Attachment => {
            if let LlmContent::Attachment {
                blob,
                media_type,
                filename,
            } = block
            {
                let raw_bytes = store.read_session_blob(session_id, &blob.blob_id).await?;
                let name = filename.as_deref().unwrap_or(blob.blob_id.as_str());
                let text = String::from_utf8_lossy(&raw_bytes);
                *block = LlmContent::Text {
                    text: format_text_attachment(name, media_type, &text),
                };
            }
        },
        HydrationTarget::ToolImageBlob {
            image_ordinal,
            blob_ref,
            media_type,
        } => {
            if let LlmContent::ToolResult { content, .. } = block {
                if image_ordinal < offload_before_ordinal {
                    *content = format_offloaded_image_notice(&blob_ref.blob_id, &media_type, true);
                } else {
                    let raw_bytes = store
                        .read_session_blob(session_id, &blob_ref.blob_id)
                        .await?;
                    let base64 = BASE64_STANDARD.encode(&raw_bytes);
                    *content = ReadToolInlinePayload::image(media_type, base64)
                        .to_content_string()
                        .map_err(|error| {
                            SessionError::Storage(astrcode_storage::StorageError::InvalidEvent(
                                format!("serialize hydrated image tool result: {error}"),
                            ))
                        })?;
                }
            }
        },
    }
    Ok(())
}

fn format_offloaded_image_notice(blob_id: &str, media_type: &str, from_tool: bool) -> String {
    if from_tool {
        format!(
            "[Earlier image read omitted from context to save vision tokens; blob_id={blob_id}, \
             media_type={media_type}. Re-read the file if you need to inspect it again.]"
        )
    } else {
        format!(
            "[Earlier image omitted from context to save vision tokens; blob_id={blob_id}, \
             media_type={media_type}]"
        )
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::LlmRole;

    use super::*;

    #[tokio::test]
    async fn hydrate_messages_offloads_older_images_and_preserves_recent_window() {
        use astrcode_core::types::new_session_id;
        use astrcode_storage::in_memory::InMemoryEventStore;

        use crate::{
            session::SessionCreateParams, session_runtime::SessionRuntimeState,
            test_support::test_runtime_services,
        };

        let store = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new(new_session_id(), store));
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: test_runtime_services(),
        })
        .await
        .unwrap();

        let b1 = session.write_session_blob(b"img-1".to_vec()).await.unwrap();
        let b2 = session.write_session_blob(b"img-2".to_vec()).await.unwrap();
        let b3 = session.write_session_blob(b"img-3".to_vec()).await.unwrap();
        let b4 = session.write_session_blob(b"img-4".to_vec()).await.unwrap();

        let messages = vec![
            Arc::new(LlmMessage {
                role: LlmRole::User,
                content: vec![LlmContent::Image {
                    media_type: "image/png".into(),
                    source: InlineOrBlob::Blob(b1.clone()),
                    filename: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool(
                "read",
                "c2",
                ReadToolInlinePayload::image_blob("image/png", b2.clone())
                    .to_content_string()
                    .unwrap(),
                false,
            )),
            Arc::new(LlmMessage {
                role: LlmRole::User,
                content: vec![LlmContent::Image {
                    media_type: "image/png".into(),
                    source: InlineOrBlob::Blob(b3.clone()),
                    filename: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            Arc::new(LlmMessage::tool(
                "read",
                "c4",
                ReadToolInlinePayload::image_blob("image/png", b4.clone())
                    .to_content_string()
                    .unwrap(),
                false,
            )),
        ];

        let hydrated = hydrate_messages_for_provider_with_image_limit(&session, messages, 2)
            .await
            .unwrap();

        // Oldest two images (b1 user image, b2 tool image) are offloaded to text placeholders.
        match &hydrated[0].content[0] {
            LlmContent::Text { text } => {
                assert!(text.contains(&b1.blob_id));
                assert!(text.contains("omitted from context"));
            },
            other => panic!("expected offloaded text placeholder for b1, got {other:?}"),
        }
        match &hydrated[1].content[0] {
            LlmContent::ToolResult { content, .. } => {
                assert!(content.contains(&b2.blob_id));
                assert!(content.contains("Re-read the file"));
            },
            other => panic!("expected offloaded tool result placeholder for b2, got {other:?}"),
        }
        // Newest two images (b3, b4) remain inline base64.
        match &hydrated[2].content[0] {
            LlmContent::Image {
                source: InlineOrBlob::Inline(b64),
                ..
            } => assert_eq!(b64, &BASE64_STANDARD.encode(b"img-3")),
            other => panic!("expected hydrated inline image for b3, got {other:?}"),
        }
        match &hydrated[3].content[0] {
            LlmContent::ToolResult { content, .. } => {
                let (b64, mt) = ReadToolInlinePayload::parse_image(content).expect("inline image");
                assert_eq!(mt, "image/png");
                assert_eq!(b64, BASE64_STANDARD.encode(b"img-4"));
            },
            other => panic!("expected hydrated tool image for b4, got {other:?}"),
        }
    }
}
