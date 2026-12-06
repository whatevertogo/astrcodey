//! Session-level blob externalization (before durable persistence) and hydration
//! (at the outbound provider boundary).

use std::sync::Arc;

use astrcode_core::{
    blob::InlineOrBlob,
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

/// Hydrate any externalized `LlmContent::Image`, `LlmContent::Attachment`, or
/// `ReadToolInlinePayload::Image` blob ref right before sending to a provider.
/// Zero-allocation fast path when no blob refs exist.
pub(crate) async fn hydrate_messages_for_provider(
    session: &Session,
    messages: Vec<Arc<LlmMessage>>,
) -> Result<Vec<Arc<LlmMessage>>, SessionError> {
    if !messages.iter().any(|msg| message_needs_hydration(msg)) {
        return Ok(messages);
    }

    let mut hydrated = Vec::with_capacity(messages.len());
    for message in messages {
        if !message_needs_hydration(&message) {
            hydrated.push(message);
            continue;
        }
        let mut next = (*message).clone();
        for block in &mut next.content {
            match block {
                LlmContent::Image { source, .. } => {
                    if let InlineOrBlob::Blob(blob_ref) = source {
                        let raw_bytes = session.read_session_blob(&blob_ref.blob_id).await?;
                        *source = InlineOrBlob::Inline(BASE64_STANDARD.encode(&raw_bytes));
                    }
                },
                LlmContent::Attachment {
                    blob,
                    media_type,
                    filename,
                } => {
                    let raw_bytes = session.read_session_blob(&blob.blob_id).await?;
                    let name = filename.as_deref().unwrap_or(blob.blob_id.as_str());
                    let text = String::from_utf8_lossy(&raw_bytes);
                    *block = LlmContent::Text {
                        text: format_text_attachment(name, media_type, &text),
                    };
                },
                LlmContent::ToolResult {
                    content, is_error, ..
                } if !*is_error => {
                    if let Some((blob_ref, media_type)) =
                        ReadToolInlinePayload::parse_image_blob(content)
                    {
                        let raw_bytes = session.read_session_blob(&blob_ref.blob_id).await?;
                        let base64 = BASE64_STANDARD.encode(&raw_bytes);
                        *content = ReadToolInlinePayload::image(media_type, base64)
                            .to_content_string()
                            .map_err(|error| {
                                SessionError::Storage(astrcode_storage::StorageError::InvalidEvent(
                                    format!("serialize hydrated image tool result: {error}"),
                                ))
                            })?;
                    }
                },
                _ => {},
            }
        }
        hydrated.push(Arc::new(next));
    }
    Ok(hydrated)
}

fn message_needs_hydration(message: &LlmMessage) -> bool {
    message.content.iter().any(|block| match block {
        LlmContent::Image { source, .. } => source.is_blob(),
        LlmContent::Attachment { .. } => true,
        LlmContent::ToolResult {
            content, is_error, ..
        } if !*is_error => ReadToolInlinePayload::parse_image_blob(content).is_some(),
        _ => false,
    })
}
