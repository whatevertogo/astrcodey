//! 核心共享标识符和数据类型。
//!
//! 这些类型在 astrcode 平台的所有 crate 中通用。
//!
//! 本模块定义了：
//! - 类型安全的 ID newtype（[`SessionId`]、[`EventId`]、[`TurnId`] 等）
//! - ID 生成函数 [`new_session_id`]、[`new_event_id`] 等
//! - 项目标识符派生函数 [`project_key_from_path`]

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

pub use astrcode_infra::encode_lower_hex;
use serde::{Deserialize, Serialize};

macro_rules! id_newtype {
    ($(#[$meta:meta])* pub struct $name:ident;) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// 从字符串构造 ID。构造本身不做校验；边界安全性由调用方负责。
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// 返回底层字符串视图。
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// 消耗 ID 并返回底层字符串。
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self::new(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self::new(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl ::std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = ::std::convert::Infallible;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self::from(value))
            }
        }
    };
}

pub(crate) use id_newtype;

id_newtype! {
    /// 会话的唯一标识符。
    ///
    /// 会话是基于事件溯源的持久化工作单元，
    /// 所有 Agent 交互都在会话中发生。
    pub struct SessionId;
}

id_newtype! {
    /// 会话事件日志中事件的唯一标识符。
    pub struct EventId;
}

id_newtype! {
    /// 轮次的唯一标识符（一个"用户提示 + Agent 回复"的交互周期）。
    pub struct TurnId;
}

id_newtype! {
    /// 轮次内消息（用户或助手）的唯一标识符。
    pub struct MessageId;
}

id_newtype! {
    /// 轮次内工具调用的唯一标识符。
    pub struct ToolCallId;
}

/// 会话事件日志中的位置游标。
/// 对客户端不透明；服务器用于分页和恢复。
pub type Cursor = String;

/// 生成新的唯一会话 ID（基于 UUID v4）。
pub fn new_session_id() -> SessionId {
    SessionId::new(uuid::Uuid::new_v4().to_string())
}

/// 生成新的唯一事件 ID（基于 UUID v4）。
pub(crate) fn new_event_id() -> EventId {
    EventId::new(uuid::Uuid::new_v4().to_string())
}

/// 生成新的唯一轮次 ID（基于 UUID v4）。
pub fn new_turn_id() -> TurnId {
    TurnId::new(uuid::Uuid::new_v4().to_string())
}

/// 生成新的唯一消息 ID（基于 UUID v4）。
pub fn new_message_id() -> MessageId {
    MessageId::new(uuid::Uuid::new_v4().to_string())
}

pub fn new_tool_call_id() -> ToolCallId {
    ToolCallId::new(uuid::Uuid::new_v4().to_string())
}

/// 从工作目录路径派生可读的稳定项目标识符。
///
/// 目录名不能直接包含 Windows 路径中的 `:` 和 `\` 等字符。路径分隔符会转换为
/// `-`，路径片段内部只对文件系统不安全字符和 `-` 做百分号编码。
pub fn project_key_from_path(path: &Path) -> String {
    let canonical = canonical_project_path(path);
    let display_path = display_project_path(&canonical.to_string_lossy());
    human_project_key(&display_path)
}

fn canonical_project_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn display_project_path(path: &str) -> String {
    crate::config::defaults::strip_windows_verbatim_prefix(path)
}

fn human_project_key(path: &str) -> String {
    let trimmed = path.trim_matches(['/', '\\']);
    let mut parts = Vec::new();
    for (index, raw_part) in trimmed.split(['/', '\\']).enumerate() {
        let part = if index == 0 {
            raw_part.strip_suffix(':').unwrap_or(raw_part)
        } else {
            raw_part
        };
        if !part.is_empty() {
            parts.push(encode_project_path_component(part));
        }
    }
    if parts.is_empty() {
        encode_project_path_component(trimmed)
    } else {
        parts.join("-")
    }
}

fn encode_project_path_component(path: &str) -> String {
    let mut encoded = String::new();
    for ch in path.chars() {
        if is_project_key_component_safe(ch) {
            encoded.push(ch);
        } else {
            push_percent_encoded(&mut encoded, ch);
        }
    }
    encoded
}

fn is_project_key_component_safe(ch: char) -> bool {
    is_project_key_safe(ch) && ch != '-'
}

fn is_project_key_safe(ch: char) -> bool {
    !ch.is_control()
        && !matches!(
            ch,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%'
        )
}

/// 按字节上限截取最长合法 UTF-8 前缀（不拷贝字符串）。
pub fn utf8_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Collapse whitespace into single spaces and truncate to at most `max_chars` Unicode scalar
/// values (including the trailing `…` when truncated).
pub fn inline_preview(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut preview = String::with_capacity(max_chars.min(text.len()));
    let mut count = 0usize;
    let mut pending_space = false;
    let mut started = false;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if started {
                pending_space = true;
            }
            continue;
        }
        started = true;
        if pending_space {
            if count == max_chars {
                preview.pop();
                preview.push('…');
                return preview;
            }
            preview.push(' ');
            count += 1;
            pending_space = false;
        }
        if count == max_chars {
            preview.pop();
            preview.push('…');
            return preview;
        }
        preview.push(ch);
        count += 1;
    }
    preview
}

/// 零分配统计 `serde_json::Value` 紧凑 JSON 序列化后的 Unicode 标量字符数。
pub fn serialized_json_char_len(value: &serde_json::Value) -> usize {
    struct Utf8CharCountWriter(usize);

    impl std::io::Write for Utf8CharCountWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            // `serde_json::to_writer` 仅输出合法 UTF-8；非续字节数精确等于 `str::chars().count()`。
            self.0 += buf.iter().filter(|&&b| (b & 0xC0) != 0x80).count();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Utf8CharCountWriter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

fn push_percent_encoded(output: &mut String, ch: char) {
    let mut buffer = [0_u8; 4];
    for byte in ch.encode_utf8(&mut buffer).as_bytes() {
        let _ = write!(output, "%{byte:02X}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_prefix_truncates_at_char_boundary() {
        assert_eq!(utf8_prefix("hello", 10), "hello");
        assert_eq!(utf8_prefix("a界bc", 0), "");
        assert_eq!(utf8_prefix("a界bc", 2), "a");
        assert_eq!(utf8_prefix("a界bc", 4), "a界");
    }

    #[test]
    fn inline_preview_collapses_whitespace_and_truncates_by_chars() {
        let cases = [
            ("  hello\n\tworld  ", 20, "hello world"),
            ("hello  界bc", 7, "hello …"),
            ("hello  界bc", 8, "hello 界…"),
            ("hello   \n\t ", 5, "hello"),
            ("hello world", 5, "hell…"),
            ("hello world", 6, "hello…"),
            ("   ", 0, ""),
            ("a", 0, ""),
            ("a", 1, "a"),
            ("ab", 1, "…"),
            ("a b", 1, "…"),
        ];
        for (input, max_chars, expected) in cases {
            let preview = inline_preview(input, max_chars);
            assert_eq!(preview, expected, "input={input:?} max_chars={max_chars}");
            assert!(
                preview.chars().count() <= max_chars,
                "preview {preview:?} exceeded max_chars={max_chars}"
            );
        }
    }

    #[test]
    fn typed_id_serializes_as_plain_string() {
        let session_id = SessionId::from("session-1");
        let by_id = std::collections::BTreeMap::from([(session_id.clone(), 1)]);

        assert_eq!(serde_json::to_string(&session_id).unwrap(), "\"session-1\"");
        assert_eq!(session_id.to_string(), "session-1");
        assert_eq!(session_id.as_str(), "session-1");
        assert_eq!(by_id.get("session-1"), Some(&1));
        assert_eq!(session_id.into_string(), "session-1");
    }

    #[test]
    fn project_key_keeps_path_readable_while_encoding_separators() {
        let key = project_key_from_path(Path::new(r"D:\work\astrcode"));

        assert_eq!(key, "D-work-astrcode");
    }

    #[test]
    fn project_key_preserves_unicode_path_segments() {
        let key = project_key_from_path(Path::new(r"D:\简历\astrcode%lab"));

        assert!(key.contains("简历"));
        assert!(key.contains("%25lab"));
    }

    #[test]
    fn project_key_omits_windows_verbatim_prefix() {
        let key = human_project_key(&display_project_path(r"\\?\D:\work\astrcode"));

        assert_eq!(key, "D-work-astrcode");
    }

    #[test]
    fn project_key_encodes_delimiter_inside_path_segments() {
        let key = project_key_from_path(Path::new(r"D:\work-dir\astrcode"));

        assert_eq!(key, "D-work%2Ddir-astrcode");
    }
}
