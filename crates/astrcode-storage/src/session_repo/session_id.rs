//! Session ID validation for filesystem use.
//!
//! Moved from `astrcode-core::types`: the only consumer is the storage
//! boundary, which must reject IDs that could escape the session directory.

const MAX_SESSION_ID_BYTES: usize = 128;

/// 标识符验证错误类型。
#[derive(Debug, Clone, thiserror::Error)]
pub(super) enum IdError {
    /// ID 中包含无效字符。
    #[error("Invalid characters in ID: {0}")]
    InvalidCharacters(String),
    /// ID 中存在路径遍历尝试。
    #[error("Path traversal attempt in ID: {0}")]
    PathTraversal(String),
    /// ID 超出文件系统安全长度上限。
    #[error("ID length {len} exceeds maximum {max} bytes")]
    TooLong { len: usize, max: usize },
    /// ID 与 Windows 保留设备名冲突。
    #[error("Reserved device name not allowed in ID: {0}")]
    ReservedName(String),
}

/// 验证会话 ID 是否可安全用于文件系统操作。
///
/// 仅允许 ASCII 字母数字、连字符和下划线，限制最大长度并拒绝 Windows 保留设备名。
/// 拒绝 `.` 和 `:` 以防止路径遍历攻击。
pub(super) fn validate_session_id(id: &str) -> Result<(), IdError> {
    if id.is_empty() {
        return Err(IdError::InvalidCharacters("empty ID".into()));
    }
    if id.len() > MAX_SESSION_ID_BYTES {
        return Err(IdError::TooLong {
            len: id.len(),
            max: MAX_SESSION_ID_BYTES,
        });
    }
    // 检查路径遍历和路径分隔符
    if id.contains("..") || id.contains('/') || id.contains('\\') {
        return Err(IdError::PathTraversal(id.into()));
    }
    // 逐字符检查，仅允许安全字符
    for ch in id.chars() {
        if !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_' {
            return Err(IdError::InvalidCharacters(format!(
                "character '{}' not allowed in ID",
                ch
            )));
        }
    }
    if is_windows_reserved_name(id) {
        return Err(IdError::ReservedName(id.into()));
    }
    Ok(())
}

fn is_windows_reserved_name(id: &str) -> bool {
    let bytes = id.as_bytes();
    match bytes.len() {
        3 => {
            id.eq_ignore_ascii_case("CON")
                || id.eq_ignore_ascii_case("PRN")
                || id.eq_ignore_ascii_case("AUX")
                || id.eq_ignore_ascii_case("NUL")
        },
        4 => {
            matches!(bytes[3], b'1'..=b'9')
                && (id[..3].eq_ignore_ascii_case("COM") || id[..3].eq_ignore_ascii_case("LPT"))
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_safe_session_ids() {
        let max_len = "a".repeat(MAX_SESSION_ID_BYTES);
        for id in [
            "abc123",
            "abc-123_xyz",
            "ABC",
            "COM0",
            "LPT0",
            "COM10",
            "console",
            "con-1",
            max_len.as_str(),
        ] {
            assert!(validate_session_id(id).is_ok(), "{id} should pass");
        }
    }

    #[test]
    fn rejects_traversal_unsafe_length_and_windows_reserved_names() {
        let too_long = "a".repeat(MAX_SESSION_ID_BYTES + 1);
        for id in [
            "",
            "..",
            "a/b",
            "a\\b",
            "a:b",
            "a.b",
            "a b",
            "a?b",
            too_long.as_str(),
            "CON",
            "con",
            "Prn",
            "AUX",
            "nul",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
        ] {
            assert!(validate_session_id(id).is_err(), "{id} should fail");
        }
    }
}
