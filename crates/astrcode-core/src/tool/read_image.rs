//! read 工具成功时图片结果的 tool result content 契约。
//!
//! Provider-facing image result helpers shared by extension-authored tools.
//! - 扩展工具返回 [`ReadToolInlinePayload::Image`]（内联 base64）；
//! - Session 提交边界将其外置为 `<session>/blobs/<blobId>`，并在 durable `ToolCallSettled`
//!   中持久化为轻量 [`ReadToolInlinePayload::ImageBlob`]；
//! - 送模前由 `astrcode-session` 水合回 [`ReadToolInlinePayload::Image`]，再由
//!   `astrcode_ai::tool_result_wire` 映射为各 provider 图片块。

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::blob::validate_blob_id;

/// read 工具图片载荷；扩展新 variant 会强制更新消费方 match。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ReadToolInlinePayload {
    /// 内联 base64 图片（扩展原始输出或送模水合后的形态）。
    #[serde(rename = "image")]
    Image {
        #[serde(rename = "mediaType")]
        media_type: String,
        /// Standard base64（RFC 4648），无 `data:` URL 前缀。
        data: String,
    },
    /// 外置到 `<session>/blobs/<blobId>` 的内容寻址图片引用（durable 持久化形态）。
    #[serde(rename = "image_blob")]
    ImageBlob {
        #[serde(rename = "mediaType")]
        media_type: String,
        #[serde(rename = "blobId")]
        blob_id: String,
        #[serde(rename = "byteLen")]
        byte_len: u64,
    },
}

impl ReadToolInlinePayload {
    pub fn image(media_type: impl Into<String>, base64_data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            data: base64_data.into(),
        }
    }

    pub fn image_blob(
        media_type: impl Into<String>,
        blob_id: impl Into<String>,
        byte_len: u64,
    ) -> Self {
        Self::ImageBlob {
            media_type: media_type.into(),
            blob_id: blob_id.into(),
            byte_len,
        }
    }

    pub fn to_content_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// 从 tool result content 解析内联 base64 图片；非内联图片或字段无效时返回 `None`。
    pub fn parse_image(content: &str) -> Option<(String, String)> {
        let trimmed = content.trim_start();
        if !trimmed.starts_with('{') || !trimmed.contains("\"image\"") {
            return None;
        }
        match serde_json::from_str(trimmed).ok()? {
            Self::Image { media_type, data } if !media_type.is_empty() && !data.is_empty() => {
                Some((data, media_type))
            },
            _ => None,
        }
    }

    /// 从 tool result content 解析外置图片 blob 引用；返回 `(blob_id, media_type, byte_len)`。
    pub fn parse_image_blob(content: &str) -> Option<(String, String, u64)> {
        let trimmed = content.trim_start();
        if !trimmed.starts_with('{') || !trimmed.contains("\"image_blob\"") {
            return None;
        }
        match serde_json::from_str(trimmed).ok()? {
            Self::ImageBlob {
                media_type,
                blob_id,
                byte_len,
            } if !media_type.is_empty() && validate_blob_id(&blob_id).is_ok() => {
                Some((blob_id, media_type, byte_len))
            },
            _ => None,
        }
    }

    /// 轻量判定 content 是否为合法的图片 JSON（内联 `image` 或外置 `image_blob`）。
    pub fn is_inline_image_json(content: &str) -> bool {
        Self::estimated_base64_len(content).is_some()
    }

    /// 若 content 是合法图片 JSON（内联或外置 blob），返回估算的 base64 字符数，
    /// 供 token 估算与 compact 摘要在零磁盘 I/O 下使用。
    pub fn estimated_base64_len(content: &str) -> Option<usize> {
        let trimmed = content.trim_start();
        if !trimmed.starts_with('{') {
            return None;
        }
        if trimmed.contains("\"image\"")
            && let Ok(probe) = serde_json::from_str::<InlineImageProbe<'_>>(trimmed)
            && probe.kind == "image"
            && !probe.media_type.is_empty()
            && !probe.data.is_empty()
        {
            return Some(probe.data.len());
        }
        if trimmed.contains("\"image_blob\"")
            && let Ok(probe) = serde_json::from_str::<ImageBlobProbe<'_>>(trimmed)
            && probe.kind == "image_blob"
            && !probe.media_type.is_empty()
            && validate_blob_id(&probe.blob_id).is_ok()
        {
            let raw = usize::try_from(probe.byte_len).unwrap_or(usize::MAX);
            return Some(raw.div_ceil(3).saturating_mul(4));
        }
        None
    }
}

#[derive(Deserialize)]
struct InlineImageProbe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(rename = "mediaType", borrow)]
    media_type: Cow<'a, str>,
    #[serde(borrow)]
    data: Cow<'a, str>,
}

#[derive(Deserialize)]
struct ImageBlobProbe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(rename = "mediaType", borrow)]
    media_type: Cow<'a, str>,
    #[serde(rename = "blobId", borrow)]
    blob_id: Cow<'a, str>,
    #[serde(rename = "byteLen")]
    byte_len: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_preserves_wire_shape() {
        let payload = ReadToolInlinePayload::image("image/png", "aGVsbG8=");
        let json = payload.to_content_string().expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["type"], "image");
        assert_eq!(value["mediaType"], "image/png");
        assert_eq!(value["data"], "aGVsbG8=");
    }

    #[test]
    fn parse_image_extracts_base64_and_media_type() {
        let json = ReadToolInlinePayload::image("image/png", "aGVsbG8=")
            .to_content_string()
            .expect("serialize");
        let (data, media) = ReadToolInlinePayload::parse_image(&json).expect("image");
        assert_eq!(data, "aGVsbG8=");
        assert_eq!(media, "image/png");
    }

    #[test]
    fn parse_image_rejects_plain_text() {
        assert!(ReadToolInlinePayload::parse_image("line 1\nline 2").is_none());
    }

    #[test]
    fn is_inline_image_json_detects_valid_payload_only() {
        let json = ReadToolInlinePayload::image("image/png", "aGVsbG8=")
            .to_content_string()
            .expect("serialize");
        let padded = format!("  \n{json}");
        let empty_data = r#"{"type":"image","mediaType":"image/png","data":""}"#;
        let wrong_shape = r#"{"kind":"image","note":"not an inline image"}"#;
        assert!(ReadToolInlinePayload::is_inline_image_json(&json));
        assert!(ReadToolInlinePayload::is_inline_image_json(&padded));
        assert!(!ReadToolInlinePayload::is_inline_image_json("plain text"));
        assert!(!ReadToolInlinePayload::is_inline_image_json(empty_data));
        assert!(!ReadToolInlinePayload::is_inline_image_json(wrong_shape));
    }
}
