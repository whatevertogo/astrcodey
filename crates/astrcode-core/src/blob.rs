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
