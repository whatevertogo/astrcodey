//! 用户消息附件（图片、文本文件等），用于 prompt 与 durable `UserMessage`。

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};

use crate::blob::{SessionBlobRef, validate_blob_id};

/// 单条附件内容上限（原始字节；与 TUI / 前端一致）。
///
/// 图片在线缆上以 Base64 传输，校验与 HTTP body 上限按
/// [`MAX_ATTACHMENT_WIRE_CONTENT_BYTES`] 折算，避免编码膨胀误拒合法图片。
pub const MAX_ATTACHMENT_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// 单条附件在线缆上的内容上限：Base64 每 3 字节编码为 4 个字符。
pub const MAX_ATTACHMENT_WIRE_CONTENT_BYTES: usize = MAX_ATTACHMENT_CONTENT_BYTES.div_ceil(3) * 4;

/// 纯文本附件直接内联进 JSONL 的字节上限；超过此阈值或属于图片/二进制附件时外置到
/// `<session>/blobs/`。
pub const ATTACHMENT_INLINE_LIMIT_BYTES: usize = 32 * 1024;

/// 单次 prompt 附件数量上限。
pub const MAX_ATTACHMENTS: usize = 4;

/// 用户消息或 `SubmitPrompt` 附带的资源。
///
/// - 入站/线缆形态携带内联 `content`（`blob_ref == None`）；
/// - 落盘到 durable 事件前，图片、二进制及大文本附件会被外置为 `<session>/blobs/`
///   下的内容寻址文件（`content` 置空，`blob_ref == Some(...)`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachment {
    /// 文件名（含扩展名）。
    pub filename: String,
    /// 内联载荷：图片为 Base64；非图片附件为 UTF-8 文本；外置到 blob 后为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    /// MIME 类型（如 `image/png`、`text/plain`）。
    pub media_type: String,
    /// 已外置到 `<session>/blobs/<blob_id>` 的内容寻址引用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_ref: Option<SessionBlobRef>,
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
        if let Some(blob_ref) = &attachment.blob_ref {
            if !attachment.content.is_empty() {
                return Err(AttachmentValidationError::InvalidBlobReference {
                    index,
                    reason: "externalized attachment must not also carry inline content",
                });
            }
            if let Err(reason) = validate_blob_id(&blob_ref.blob_id) {
                return Err(AttachmentValidationError::InvalidBlobReference { index, reason });
            }
            if blob_ref.byte_len > MAX_ATTACHMENT_CONTENT_BYTES as u64 {
                return Err(AttachmentValidationError::ContentTooLarge {
                    index,
                    max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                });
            }
            continue;
        }
        if !attachment.is_image() {
            if attachment.content.len() > MAX_ATTACHMENT_CONTENT_BYTES {
                return Err(AttachmentValidationError::ContentTooLarge {
                    index,
                    max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
                });
            }
            continue;
        }
        if attachment.content.len() > MAX_ATTACHMENT_WIRE_CONTENT_BYTES {
            return Err(AttachmentValidationError::ContentTooLarge {
                index,
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
            });
        }
        let decoded = BASE64_STANDARD
            .decode(&attachment.content)
            .map_err(|_| AttachmentValidationError::InvalidImageEncoding { index })?;
        if decoded.len() > MAX_ATTACHMENT_CONTENT_BYTES {
            return Err(AttachmentValidationError::ContentTooLarge {
                index,
                max_bytes: MAX_ATTACHMENT_CONTENT_BYTES,
            });
        }
    }
    Ok(())
}

impl MessageAttachment {
    pub fn image_png(filename: impl Into<String>, base64: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            content: base64.into(),
            media_type: "image/png".into(),
            blob_ref: None,
        }
    }

    pub fn inline(
        filename: impl Into<String>,
        content: impl Into<String>,
        media_type: impl Into<String>,
    ) -> Self {
        Self {
            filename: filename.into(),
            content: content.into(),
            media_type: media_type.into(),
            blob_ref: None,
        }
    }

    pub fn from_blob(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        blob_ref: SessionBlobRef,
    ) -> Self {
        Self {
            filename: filename.into(),
            content: String::new(),
            media_type: media_type.into(),
            blob_ref: Some(blob_ref),
        }
    }

    pub fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }

    pub fn is_text_media_type(&self) -> bool {
        self.media_type.starts_with("text/")
            || matches!(
                self.media_type.as_str(),
                "application/json"
                    | "application/xml"
                    | "application/javascript"
                    | "application/toml"
                    | "application/yaml"
                    | "application/x-yaml"
            )
    }

    /// 是否应在 durable 落盘前外置到 `<session>/blobs/`。
    pub fn should_externalize(&self) -> bool {
        self.blob_ref.is_none()
            && !self.content.is_empty()
            && (self.is_image()
                || !self.is_text_media_type()
                || self.content.len() > ATTACHMENT_INLINE_LIMIT_BYTES)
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

        let mixed = MessageAttachment {
            filename: "mixed.png".into(),
            content: "abc".into(),
            media_type: "image/png".into(),
            blob_ref: Some(valid_blob),
        };
        assert!(matches!(
            validate_attachments(&[mixed]),
            Err(AttachmentValidationError::InvalidBlobReference { index: 0, .. })
        ));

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
}
