//! read 工具成功时图片结果的 tool result content 契约。
//!
//! Provider-facing image result helpers shared by extension-authored tools.
//! - 扩展工具返回 [`ReadToolInlinePayload::Image`]（`source = InlineOrBlob::Inline(base64)`）；
//! - Session 提交边界将其外置为 `<session>/blobs/<blobId>`，并在 durable `ToolCallSettled`
//!   中持久化为 `source = InlineOrBlob::Blob(SessionBlobRef)`；
//! - 送模前由 `astrcode-session` 原地水合回 `InlineOrBlob::Inline(base64)`，再由
//!   `astrcode_ai::tool_result_wire` 映射为各 provider 图片块。

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::blob::{InlineOrBlob, SessionBlobRef, validate_blob_id};

/// read 工具图片载荷；使用正交的 [`InlineOrBlob`] 表达内联与外置两种存储形态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ReadToolInlinePayload {
    #[serde(rename = "image")]
    Image {
        #[serde(rename = "mediaType")]
        media_type: String,
        source: InlineOrBlob,
    },
}

/// Shortest valid `ReadToolInlinePayload` JSON:
/// `{"type":"image","mediaType":"a","source":{"inline":"a"}}` (56 bytes).
const MIN_INLINE_PAYLOAD_BYTES: usize = 56;
const CANONICAL_IMAGE_PREFIX: &str = "{\"type\":\"image\",\"mediaType\":\"";

fn looks_like_image_payload(trimmed: &str, required_marker: &str) -> bool {
    if trimmed.len() < MIN_INLINE_PAYLOAD_BYTES
        || !trimmed.starts_with('{')
        || !trimmed.trim_end().ends_with('}')
    {
        return false;
    }
    if trimmed.starts_with(CANONICAL_IMAGE_PREFIX) {
        return required_marker.is_empty() || trimmed.contains(required_marker);
    }
    trimmed.contains("\"image\"")
        && (required_marker.is_empty() || trimmed.contains(required_marker))
}

impl ReadToolInlinePayload {
    pub fn image(media_type: impl Into<String>, base64_data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: InlineOrBlob::Inline(base64_data.into()),
        }
    }

    pub fn image_blob(media_type: impl Into<String>, blob_ref: SessionBlobRef) -> Self {
        Self::Image {
            media_type: media_type.into(),
            source: InlineOrBlob::Blob(blob_ref),
        }
    }

    pub fn to_content_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// 从 tool result content 解析内联 base64 图片（零拷贝借用）；非内联图片或字段无效时返回
    /// `None`。
    pub fn parse_image_borrowed(content: &str) -> Option<(Cow<'_, str>, Cow<'_, str>)> {
        let trimmed = content.trim_start();
        if !looks_like_image_payload(trimmed, "\"inline\"") {
            return None;
        }
        let probe = serde_json::from_str::<ImagePayloadProbe<'_>>(trimmed).ok()?;
        if probe.kind != "image" || probe.media_type.is_empty() {
            return None;
        }
        match probe.source {
            InlineOrBlobProbe::Inline(data) if !data.is_empty() => Some((data, probe.media_type)),
            _ => None,
        }
    }

    /// 从 tool result content 解析内联 base64 图片；非内联图片或字段无效时返回 `None`。
    pub fn parse_image(content: &str) -> Option<(String, String)> {
        Self::parse_image_borrowed(content)
            .map(|(data, media_type)| (data.into_owned(), media_type.into_owned()))
    }

    /// 从 tool result content 解析外置图片 blob 引用；返回 `(blob_ref, media_type)`。
    pub fn parse_image_blob(content: &str) -> Option<(SessionBlobRef, String)> {
        let trimmed = content.trim_start();
        if !looks_like_image_payload(trimmed, "\"blob\"") {
            return None;
        }
        match serde_json::from_str(trimmed).ok()? {
            Self::Image {
                media_type,
                source: InlineOrBlob::Blob(blob_ref),
            } if !media_type.is_empty() && validate_blob_id(&blob_ref.blob_id).is_ok() => {
                Some((blob_ref, media_type))
            },
            _ => None,
        }
    }

    /// 轻量判定 content 是否为合法的图片 JSON（内联或外置 blob）。
    pub fn is_inline_image_json(content: &str) -> bool {
        Self::estimated_base64_len(content).is_some()
    }

    /// 若 content 是合法图片 JSON（内联或外置 blob），返回估算的 base64 字符数，
    /// 供 token 估算与 compact 摘要在零磁盘 I/O、零大字符串拷贝下使用。
    pub fn estimated_base64_len(content: &str) -> Option<usize> {
        let trimmed = content.trim_start();
        if !looks_like_image_payload(trimmed, "") {
            return None;
        }
        let probe = serde_json::from_str::<ImagePayloadProbe<'_>>(trimmed).ok()?;
        if probe.kind != "image" || probe.media_type.is_empty() {
            return None;
        }
        match probe.source {
            InlineOrBlobProbe::Inline(data) if !data.is_empty() => Some(data.len()),
            InlineOrBlobProbe::Blob(blob_ref) if validate_blob_id(&blob_ref.blob_id).is_ok() => {
                Some(blob_ref.estimated_base64_len())
            },
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ImagePayloadProbe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(rename = "mediaType", borrow)]
    media_type: Cow<'a, str>,
    #[serde(borrow)]
    source: InlineOrBlobProbe<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum InlineOrBlobProbe<'a> {
    Inline(#[serde(borrow)] Cow<'a, str>),
    Blob(SessionBlobRef),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_preserves_wire_shape_for_inline_and_blob() {
        let inline = ReadToolInlinePayload::image("image/png", "aGVsbG8=");
        let json = inline.to_content_string().expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["type"], "image");
        assert_eq!(value["mediaType"], "image/png");
        assert_eq!(value["source"]["inline"], "aGVsbG8=");
        assert_eq!(
            ReadToolInlinePayload::parse_image(&json),
            Some(("aGVsbG8=".into(), "image/png".into()))
        );
        assert!(ReadToolInlinePayload::parse_image("line 1\nline 2").is_none());

        let blob_ref = SessionBlobRef {
            blob_id: format!("sha256-{}", "b".repeat(64)),
            byte_len: 12,
        };
        let external = ReadToolInlinePayload::image_blob("image/webp", blob_ref.clone());
        let blob_json = external.to_content_string().expect("serialize blob");
        assert_eq!(
            ReadToolInlinePayload::parse_image_blob(&blob_json),
            Some((blob_ref, "image/webp".into()))
        );
        assert!(ReadToolInlinePayload::parse_image(&blob_json).is_none());
        assert_eq!(
            ReadToolInlinePayload::estimated_base64_len(&blob_json),
            Some(16)
        );
    }

    #[test]
    fn is_inline_image_json_detects_valid_payload_only() {
        let json = ReadToolInlinePayload::image("image/png", "aGVsbG8=")
            .to_content_string()
            .expect("serialize");
        let padded = format!("  \n{json}");
        let empty_data = r#"{"type":"image","mediaType":"image/png","source":{"inline":""}}"#;
        let bad_blob = r#"{"type":"image","mediaType":"image/png","source":{"blob":{"blobId":"../bad","byteLen":4}}}"#;
        let wrong_shape = r#"{"kind":"image","note":"not an inline image"}"#;
        assert!(ReadToolInlinePayload::is_inline_image_json(&json));
        assert!(ReadToolInlinePayload::is_inline_image_json(&padded));
        assert!(!ReadToolInlinePayload::is_inline_image_json("plain text"));
        assert!(!ReadToolInlinePayload::is_inline_image_json(empty_data));
        assert!(!ReadToolInlinePayload::is_inline_image_json(bad_blob));
        assert!(!ReadToolInlinePayload::is_inline_image_json(wrong_shape));
    }
}
