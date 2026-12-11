//! 用户消息附件（图片、文本文件等），用于 prompt 与 durable `UserMessage`。

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};

use crate::blob::{InlineOrBlob, SessionBlobRef, validate_blob_id};

/// 单条附件内容上限（原始字节；与 TUI / 前端一致）。
///
/// 图片在线缆上以 Base64 传输，校验与 HTTP body 上限按
/// [`MAX_ATTACHMENT_WIRE_CONTENT_BYTES`] 折算，避免编码膨胀误拒合法图片。
pub const MAX_ATTACHMENT_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// 单条附件在线缆上的内容上限：Base64 每 3 字节编码为 4 个字符。
pub const MAX_ATTACHMENT_WIRE_CONTENT_BYTES: usize = MAX_ATTACHMENT_CONTENT_BYTES.div_ceil(3) * 4;

/// 纯文本附件直接内联进 JSONL 的字节上限；超过此阈值或属于图片/非纯文本附件时外置到
/// `<session>/blobs/`。
pub const ATTACHMENT_INLINE_LIMIT_BYTES: usize = 32 * 1024;

/// 单次 prompt 附件数量上限。
pub const MAX_ATTACHMENTS: usize = 4;

/// 用户消息或 `SubmitPrompt` 附带的资源。
///
/// - 入站/线缆形态携带 [`InlineOrBlob::Inline`]；
/// - 落盘到 durable 事件前，图片、非纯文本及大文本附件会被外置为 [`InlineOrBlob::Blob`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachment {
    /// 文件名（含扩展名）。
    pub filename: String,
    /// MIME 类型（如 `image/png`、`text/plain`）。
    pub media_type: String,
    /// 附件载荷：内联字符串或 `<session>/blobs/` 内容寻址引用。
    pub data: InlineOrBlob,
}

/// 附件校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentValidationError {
    TooMany { max: usize },
    ContentTooLarge { index: usize, max_bytes: usize },
    InvalidImageEncoding { index: usize },
    InvalidBlobReference { index: usize, reason: &'static str },
}

impl fmt::Display for AttachmentValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMany { max } => write!(f, "at most {max} attachments allowed"),
            Self::ContentTooLarge { index, max_bytes } => write!(
                f,
                "attachment {index} exceeds size limit of {max_bytes} bytes"
            ),
            Self::InvalidImageEncoding { index } => {
                write!(f, "attachment {index} is not valid Base64 image content")
            },
            Self::InvalidBlobReference { index, reason } => {
                write!(f, "attachment {index} has invalid blob reference: {reason}")
            },
        }
    }
}

impl std::error::Error for AttachmentValidationError {}

/// 校验 prompt 附件数量与单条大小（服务端权威上限）。
pub fn validate_attachments(
    attachments: &[MessageAttachment],
) -> Result<(), AttachmentValidationError> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(AttachmentValidationError::TooMany {
            max: MAX_ATTACHMENTS,
        });
    }
    for (index, attachment) in attachments.iter().enumerate() {
        match &attachment.data {
            InlineOrBlob::Blob(blob_ref) => {
                if let Err(reason) = validate_blob_id(&blob_ref.blob_id) {
                    return Err(AttachmentValidationError::InvalidBlobReference { index, reason });
                }
                if blob_ref.byte_len > MAX_ATTACHMENT_CONTENT_BYTES as u64 {
                    return Err(AttachmentValidationError::ContentTooLarge {
                        index,
                        max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                    });
                }
            },
            InlineOrBlob::Inline(content) if !attachment.is_image() => {
                if content.len() > MAX_ATTACHMENT_CONTENT_BYTES {
                    return Err(AttachmentValidationError::ContentTooLarge {
                        index,
                        max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                    });
                }
            },
            InlineOrBlob::Inline(content) => {
                if content.len() > MAX_ATTACHMENT_WIRE_CONTENT_BYTES {
                    return Err(AttachmentValidationError::ContentTooLarge {
                        index,
                        max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                    });
                }
                let decoded_len = validate_base64_decoded_len(content)
                    .map_err(|()| AttachmentValidationError::InvalidImageEncoding { index })?;
                if decoded_len > MAX_ATTACHMENT_CONTENT_BYTES {
                    return Err(AttachmentValidationError::ContentTooLarge {
                        index,
                        max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                    });
                }
            },
        }
    }
    Ok(())
}

/// Validates standard Base64 in fixed-size chunks without allocating a full decoded buffer,
/// returning the exact decoded byte count.
fn validate_base64_decoded_len(content: &str) -> Result<usize, ()> {
    const CHUNK_ENCODED_LEN: usize = 4 * 1024;
    // `decode_slice` requires at least `decoded_len_estimate(CHUNK_ENCODED_LEN)` bytes
    // (`(4096 / 4 + 1) * 3 = 3075`); a 4 KiB stack buffer stays above that without heap alloc.
    let mut scratch = [0_u8; CHUNK_ENCODED_LEN];
    let mut chunks = content.as_bytes().chunks(CHUNK_ENCODED_LEN).peekable();
    let mut total_decoded = 0usize;

    while let Some(chunk) = chunks.next() {
        let is_last = chunks.peek().is_none();
        let decoded_len = BASE64_STANDARD
            .decode_slice(chunk, &mut scratch)
            .map_err(|_| ())?;
        if !is_last && decoded_len != (chunk.len() / 4) * 3 {
            // Padding (`=`) is only valid in the final quantum.
            return Err(());
        }
        total_decoded += decoded_len;
    }

    Ok(total_decoded)
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

impl MessageAttachment {
    pub fn image_png(filename: impl Into<String>, base64: impl Into<String>) -> Self {
        Self::inline(filename, base64, "image/png")
    }

    pub fn inline(
        filename: impl Into<String>,
        content: impl Into<String>,
        media_type: impl Into<String>,
    ) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            data: InlineOrBlob::Inline(content.into()),
        }
    }

    pub fn from_blob(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        blob_ref: SessionBlobRef,
    ) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            data: InlineOrBlob::Blob(blob_ref),
        }
    }

    pub fn inline_content(&self) -> Option<&str> {
        self.data.as_inline()
    }

    pub fn blob_ref(&self) -> Option<&SessionBlobRef> {
        self.data.as_blob()
    }

    pub fn is_externalized(&self) -> bool {
        self.data.is_blob()
    }

    pub fn is_image(&self) -> bool {
        starts_with_ignore_ascii_case(&self.media_type, "image/")
    }

    pub fn is_text_media_type(&self) -> bool {
        starts_with_ignore_ascii_case(&self.media_type, "text/")
            || [
                "application/json",
                "application/xml",
                "application/javascript",
                "application/toml",
                "application/yaml",
                "application/x-yaml",
            ]
            .iter()
            .any(|candidate| self.media_type.eq_ignore_ascii_case(candidate))
    }

    /// 零磁盘 I/O 估算水合为线缆字符串（图片 Base64 / 非图片 UTF-8）后的字节数。
    pub fn estimated_hydrated_bytes(&self) -> usize {
        if self.is_image() {
            self.data.estimated_base64_len()
        } else {
            self.data.estimated_raw_bytes()
        }
    }

    /// 是否应在 durable 落盘前外置到 `<session>/blobs/`。
    pub fn should_externalize(&self) -> bool {
        match &self.data {
            InlineOrBlob::Inline(content) => {
                !content.is_empty()
                    && (self.is_image()
                        || !self.is_text_media_type()
                        || content.len() > ATTACHMENT_INLINE_LIMIT_BYTES)
            },
            InlineOrBlob::Blob(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_too_many_attachments() {
        let attachments = vec![MessageAttachment::image_png("a.png", "x"); MAX_ATTACHMENTS + 1];
        assert!(matches!(
            validate_attachments(&attachments),
            Err(AttachmentValidationError::TooMany { .. })
        ));
    }

    #[test]
    fn rejects_oversized_content() {
        let attachment = MessageAttachment::inline(
            "big.bin",
            "x".repeat(MAX_ATTACHMENT_CONTENT_BYTES + 1),
            "application/octet-stream",
        );
        assert!(matches!(
            validate_attachments(&[attachment]),
            Err(AttachmentValidationError::ContentTooLarge {
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn accepts_base64_image_at_raw_content_limit() {
        let attachment = MessageAttachment::image_png(
            "limit.png",
            BASE64_STANDARD.encode(vec![0_u8; MAX_ATTACHMENT_CONTENT_BYTES]),
        );
        assert!(validate_attachments(&[attachment]).is_ok());
    }

    #[test]
    fn rejects_image_with_invalid_base64_payload() {
        let attachment = MessageAttachment::image_png("broken.png", "not base64 !");
        assert!(matches!(
            validate_attachments(&[attachment]),
            Err(AttachmentValidationError::InvalidImageEncoding { index: 0 })
        ));
    }

    #[test]
    fn rejects_image_decoded_above_raw_content_limit() {
        let attachment = MessageAttachment::image_png(
            "padded.png",
            "A".repeat(MAX_ATTACHMENT_WIRE_CONTENT_BYTES),
        );
        assert!(matches!(
            validate_attachments(&[attachment]),
            Err(AttachmentValidationError::ContentTooLarge {
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn rejects_base64_image_above_wire_content_limit() {
        let attachment = MessageAttachment::image_png(
            "too-big.png",
            "A".repeat(MAX_ATTACHMENT_WIRE_CONTENT_BYTES + 4),
        );
        assert!(matches!(
            validate_attachments(&[attachment]),
            Err(AttachmentValidationError::ContentTooLarge {
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn validates_blob_ref_attachments_and_externalization_policy() {
        let valid_blob = SessionBlobRef {
            blob_id: format!("sha256-{}", "a".repeat(64)),
            byte_len: 1024,
        };
        let externalized =
            MessageAttachment::from_blob("photo.png", "image/png", valid_blob.clone());
        assert!(validate_attachments(std::slice::from_ref(&externalized)).is_ok());
        assert!(!externalized.should_externalize());
        assert!(externalized.is_externalized());
        assert_eq!(externalized.blob_ref(), Some(&valid_blob));
        assert_eq!(externalized.inline_content(), None);

        let bad_id = MessageAttachment::from_blob(
            "bad.png",
            "image/png",
            SessionBlobRef {
                blob_id: "../escape".into(),
                byte_len: 10,
            },
        );
        assert!(matches!(
            validate_attachments(&[bad_id]),
            Err(AttachmentValidationError::InvalidBlobReference { index: 0, .. })
        ));

        let small_text = MessageAttachment::inline("note.txt", "hello", "text/plain");
        assert!(!small_text.should_externalize());
        let big_text = MessageAttachment::inline(
            "big.txt",
            "x".repeat(ATTACHMENT_INLINE_LIMIT_BYTES + 1),
            "text/plain",
        );
        assert!(big_text.should_externalize());
        assert!(MessageAttachment::image_png("a.png", "AAAA").should_externalize());
        assert!(MessageAttachment::inline("a.pdf", "pdf", "application/pdf").should_externalize());
    }

    #[test]
    fn media_type_checks_are_ascii_case_insensitive() {
        let upper_image = MessageAttachment::inline("pic.PNG", "AAAA", "IMAGE/PNG");
        assert!(upper_image.is_image());
        assert!(upper_image.should_externalize());
        assert!(validate_attachments(std::slice::from_ref(&upper_image)).is_ok());

        let broken_upper = MessageAttachment::inline("pic.PNG", "not base64!", "IMAGE/PNG");
        assert!(matches!(
            validate_attachments(&[broken_upper]),
            Err(AttachmentValidationError::InvalidImageEncoding { index: 0 })
        ));

        let oversized_upper = MessageAttachment::inline(
            "huge.PNG",
            BASE64_STANDARD.encode(vec![0_u8; MAX_ATTACHMENT_CONTENT_BYTES + 1]),
            "IMAGE/PNG",
        );
        assert!(matches!(
            validate_attachments(&[oversized_upper]),
            Err(AttachmentValidationError::ContentTooLarge {
                index: 0,
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
            })
        ));

        let upper_text = MessageAttachment::inline("note.txt", "hello", "TEXT/PLAIN");
        assert!(upper_text.is_text_media_type());
        assert!(!upper_text.should_externalize());

        let mixed_json = MessageAttachment::inline("data.json", "{}", "Application/JSON");
        assert!(mixed_json.is_text_media_type());
        assert!(!mixed_json.should_externalize());
    }

    #[test]
    fn streaming_base64_validation_rejects_mid_stream_padding_across_chunks() {
        let mut bad = "A".repeat(4092);
        bad.push_str("AA==");
        bad.push_str("AAAA");
        let attachment = MessageAttachment::image_png("bad-pad.png", bad);
        assert!(matches!(
            validate_attachments(&[attachment]),
            Err(AttachmentValidationError::InvalidImageEncoding { index: 0 })
        ));
    }
}
