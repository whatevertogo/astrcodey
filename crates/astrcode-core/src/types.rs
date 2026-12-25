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

/// 判断扩展 ID 是否符合平台命名规范。
///
/// 规则：以 ASCII 字母或数字开头，其余字符仅允许 ASCII 字母、数字、`.`、`-` 或 `_`。
pub fn is_valid_extension_id(id: &str) -> bool {
    let mut characters = id.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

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
    serialized_json_len(value, json_string_char_len)
}

/// 零分配统计 `serde_json::Value` 紧凑 JSON 序列化后的 UTF-8 字节数。
pub fn serialized_json_byte_len(value: &serde_json::Value) -> usize {
    serialized_json_len(value, json_string_byte_len)
}

fn serialized_json_len(value: &serde_json::Value, string_len: fn(&str) -> usize) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(true) => 4,
        serde_json::Value::Bool(false) => 5,
        serde_json::Value::Number(number) => json_number_char_len(number),
        serde_json::Value::String(text) => string_len(text),
        serde_json::Value::Array(items) => {
            let mut total = 2usize; // '[' and ']'
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    total += 1; // ','
                }
                total += serialized_json_len(item, string_len);
            }
            total
        },
        serde_json::Value::Object(map) => {
            let mut total = 2usize; // '{' and '}'
            for (index, (key, val)) in map.iter().enumerate() {
                if index > 0 {
                    total += 1; // ','
                }
                total += string_len(key) + 1 + serialized_json_len(val, string_len);
            }
            total
        },
    }
}

fn json_number_char_len(number: &serde_json::Number) -> usize {
    if let Some(u) = number.as_u64() {
        return if u == 0 { 1 } else { u.ilog10() as usize + 1 };
    }
    if let Some(i) = number.as_i64() {
        let abs = i.unsigned_abs();
        let digits = if abs == 0 {
            1
        } else {
            abs.ilog10() as usize + 1
        };
        return digits + usize::from(i < 0);
    }
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            self.0 += buf.len();
            Ok(())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, number);
    counter.0
}

fn json_string_char_len(text: &str) -> usize {
    // Matches `serde_json` string escaping: `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t` expand to 2
    // chars; remaining ASCII control chars (< 0x20) expand to `\u00XX` (6 chars); non-ASCII UTF-8
    // passes through unescaped (1 scalar per non-continuation byte).
    let mut chars = 2usize; // enclosing quotes
    for &byte in text.as_bytes() {
        if (byte & 0xC0) != 0x80 {
            chars += 1;
        }
        match byte {
            b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => chars += 1,
            0x00..=0x1F => chars += 5,
            _ => {},
        }
    }
    chars
}

fn json_string_byte_len(text: &str) -> usize {
    let mut bytes = text.len() + 2; // enclosing quotes
    for &byte in text.as_bytes() {
        match byte {
            b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => bytes += 1,
            0x00..=0x1F => bytes += 5,
            _ => {},
        }
    }
    bytes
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

    #[test]
    fn serialized_json_char_len_matches_serde_json_output_exactly() {
        let sample = serde_json::json!({
            "null": null,
            "bools": [true, false],
            "ints": [0, 1, -1, 42, -999999999999_i64, u64::MAX, i64::MIN],
            "floats": [0.0, -12.345, 1e20],
            "empty": "",
            "ascii": "hello world",
            "escapes": "quote\"slash\\nl\ncr\rtab\tbs\u{0008}ff\u{000c}ctrl\u{0000}\u{001f}",
            "unicode": "中文🚀Ωé",
            "nested": { "k\"1": [{}, []], "empty_arr": [] }
        });
        let serialized = serde_json::to_string(&sample).unwrap();
        assert_eq!(
            serialized_json_char_len(&sample),
            serialized.chars().count()
        );
        assert_eq!(serialized_json_byte_len(&sample), serialized.len());
    }
}
