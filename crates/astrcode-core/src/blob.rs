//! Content-addressed session blob references (`<session>/blobs/sha256-<hex>`).
//!
//! Pure contract types and boundary validation only; filesystem I/O lives in `astrcode-storage`.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// Prefix for content-addressed session blob identifiers.
pub const BLOB_ID_PREFIX: &str = "sha256-";

/// Maximum raw byte size of one session blob.
pub const MAX_SESSION_BLOB_BYTES: usize = crate::message_attachment::MAX_ATTACHMENT_CONTENT_BYTES;

/// Lightweight reference to an immutable raw binary/text blob stored in `<session>/blobs/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionBlobRef {
    /// Content-addressed blob identifier (`sha256-<64 lowercase hex>`).
    pub blob_id: String,
    /// Exact raw byte length of the stored blob.
    pub byte_len: u64,
}

impl SessionBlobRef {
    /// Exact raw byte length saturated to `usize`.
    pub fn byte_len_usize(&self) -> usize {
        usize::try_from(self.byte_len).unwrap_or(usize::MAX)
    }

    /// Estimated Base64 character length with zero disk I/O (3 raw bytes -> 4 base64 chars).
    pub fn estimated_base64_len(&self) -> usize {
        self.byte_len_usize().div_ceil(3).saturating_mul(4)
    }
}

/// Orthogonal payload location for an immutable image or attachment: either inline data
/// (Base64 for images, UTF-8 text for text attachments) or a content-addressed `<session>/blobs/`
/// reference.
///
/// Encoding the storage form as a sum type makes dual-populated or ambiguous states
/// unrepresentable at compile time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlineOrBlob {
    /// Inline payload string (standard RFC 4648 Base64 for images; UTF-8 text for text
    /// attachments).
    Inline(String),
    /// Content-addressed reference stored in `<session>/blobs/<blob_id>`.
    Blob(SessionBlobRef),
}

impl InlineOrBlob {
    pub fn as_inline(&self) -> Option<&str> {
        match self {
            Self::Inline(data) => Some(data.as_str()),
            Self::Blob(_) => None,
        }
    }

    pub fn as_blob(&self) -> Option<&SessionBlobRef> {
        match self {
            Self::Inline(_) => None,
            Self::Blob(blob_ref) => Some(blob_ref),
        }
    }

    pub fn is_blob(&self) -> bool {
        matches!(self, Self::Blob(_))
    }

    /// Estimated Base64 character length with zero disk I/O (used for image token & page budgets).
    pub fn estimated_base64_len(&self) -> usize {
        match self {
            Self::Inline(base64) => base64.len(),
            Self::Blob(blob_ref) => blob_ref.estimated_base64_len(),
        }
    }

    /// Estimated UTF-8 byte length with zero disk I/O (used for non-image text budgets).
    pub fn estimated_raw_bytes(&self) -> usize {
        match self {
            Self::Inline(text) => text.len(),
            Self::Blob(blob_ref) => blob_ref.byte_len_usize(),
        }
    }
}

/// Validate a session blob ID as a single safe content-addressed filename component.
pub fn validate_blob_id(blob_id: &str) -> Result<(), &'static str> {
    let mut components = Path::new(blob_id).components();
    if blob_id.is_empty()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err("blob id must be one non-empty file-name component");
    }
    let Some(hex) = blob_id.strip_prefix(BLOB_ID_PREFIX) else {
        return Err("blob id must start with `sha256-`");
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err("blob id digest must be 64 lowercase hex characters");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_id_validation_accepts_sha256_hex_and_rejects_traversal() {
        let valid = format!("sha256-{}", "a".repeat(64));
        assert!(validate_blob_id(&valid).is_ok());

        for invalid in [
            "",
            "sha256-",
            "sha256-abc",
            &format!("sha256-{}", "A".repeat(64)),
            &format!("sha256-{}", "g".repeat(64)),
            &format!("../sha256-{}", "a".repeat(64)),
            &format!("sub/sha256-{}", "a".repeat(64)),
            &format!("md5-{}", "a".repeat(64)),
        ] {
            assert!(validate_blob_id(invalid).is_err(), "{invalid}");
        }
    }
}
