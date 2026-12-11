//! SSE 行缓冲器与 UTF-8 流式解码器。
//!
//! 这两个组件是所有 HTTP 流式 LLM provider 的基础设施：
//! - [`SseLineReader`]：跨 TCP chunk 拼接完整的 SSE 行。
//! - [`Utf8StreamDecoder`]：跨 chunk 处理多字节 UTF-8 边界和坏字节。

use std::{borrow::Cow, fmt::Write as _};

/// 流解码器内部缓冲上限（16 MiB）。
const MAX_STREAM_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// 流解码器错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamDecoderError {
    BufferOverflow,
}

impl std::fmt::Display for StreamDecoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BufferOverflow => {
                write!(
                    f,
                    "stream buffer exceeded limit ({MAX_STREAM_BUFFER_BYTES} bytes)"
                )
            },
        }
    }
}

impl std::error::Error for StreamDecoderError {}

// ─── SseLineReader ───────────────────────────────────────────────────────

/// SSE 行缓冲器。
///
/// TCP 是字节流协议，一个完整的 SSE 行可能被分成多个 chunk。
/// 本结构在内部拼接不完整的行，每遇到换行符时产出一条完整行。
pub(crate) struct SseLineReader {
    buffer: String,
}

impl SseLineReader {
    pub(crate) fn new() -> Self {
        Self {
            buffer: String::new(),
        }
    }

    /// 追加一个文本 chunk，向回调逐行派发完整行（返回 `false` 表示回调主动停止）。
    ///
    /// 当内部无残留前缀时直接从 `text` 零拷贝切分完整行，仅把尾部未闭合行拷入 `self.buffer`。
    pub(crate) fn push_chunk(
        &mut self,
        text: &str,
        mut on_line: impl FnMut(&str) -> bool,
    ) -> Result<bool, StreamDecoderError> {
        if self.buffer.len().saturating_add(text.len()) > MAX_STREAM_BUFFER_BYTES {
            return Err(StreamDecoderError::BufferOverflow);
        }

        let mut rest = if self.buffer.is_empty() {
            text
        } else {
            let Some(first_nl) = text.find('\n') else {
                self.buffer.push_str(text);
                return Ok(true);
            };
            self.buffer.push_str(&text[..first_nl]);
            let keep_going = on_line(self.buffer.trim_end_matches('\r'));
            self.buffer.clear();
            if !keep_going {
                return Ok(false);
            }
            &text[first_nl + 1..]
        };

        while let Some(pos) = rest.find('\n') {
            let line = rest[..pos].trim_end_matches('\r');
            if !on_line(line) {
                return Ok(false);
            }
            rest = &rest[pos + 1..];
        }
        if !rest.is_empty() {
            self.buffer.push_str(rest);
        }
        Ok(true)
    }

    /// 流结束后刷新缓冲区，返回残留的最后一行（如果有）。
    pub(crate) fn flush(&mut self) -> Option<String> {
        let remaining = std::mem::take(&mut self.buffer);
        let trimmed = remaining.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == remaining.len() {
            Some(remaining)
        } else {
            Some(trimmed.to_owned())
        }
    }
}

// ─── Utf8StreamDecoder ──────────────────────────────────────────────────

/// 流式 UTF-8 解码器，处理分块字节流中的多字节字符边界和坏字节。
///
/// - `push()` 追加新字节块并返回已确认完整的 UTF-8 文本
/// - `finish()` 在流结束时刷新尾部缓冲，对坏字节做容错恢复（替换为 U+FFFD）
pub(crate) struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// 追加一个新的字节块，并返回当前已经确认完整的 UTF-8 文本。
    pub(crate) fn push<'a>(
        &mut self,
        chunk: &'a [u8],
    ) -> Result<Option<Cow<'a, str>>, StreamDecoderError> {
        if chunk.is_empty() {
            return Ok(None);
        }
        if self.pending.len().saturating_add(chunk.len()) > MAX_STREAM_BUFFER_BYTES {
            return Err(StreamDecoderError::BufferOverflow);
        }
        if self.pending.is_empty()
            && let Ok(valid) = std::str::from_utf8(chunk)
        {
            return Ok(Some(Cow::Borrowed(valid)));
        }
        self.pending.extend_from_slice(chunk);
        Ok(self.decode(false).map(Cow::Owned))
    }

    /// 在流结束时刷新尾部缓冲。
    ///
    /// 如果尾部是损坏/不完整 UTF-8，替换为 U+FFFD 并继续。
    pub(crate) fn finish(&mut self) -> Option<String> {
        self.decode(true)
    }

    fn decode(&mut self, flush_incomplete: bool) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }

        let mut decoded = String::new();

        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    decoded.push_str(text);
                    self.pending.clear();
                    break;
                },
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        decoded.push_str(valid_utf8_prefix(&self.pending[..valid_up_to]));
                    }

                    if let Some(invalid_len) = error.error_len() {
                        tracing::warn!(
                            "stream decoder recovered invalid utf-8 sequence: valid_up_to={}, \
                             invalid_len={}, flush_incomplete={}, bytes={}",
                            valid_up_to,
                            invalid_len,
                            flush_incomplete,
                            debug_utf8_bytes(&self.pending, valid_up_to, Some(invalid_len))
                        );
                        decoded.push(char::REPLACEMENT_CHARACTER);
                        self.pending.drain(..valid_up_to + invalid_len);
                        if self.pending.is_empty() {
                            break;
                        }
                    } else if flush_incomplete {
                        tracing::warn!(
                            "stream decoder recovered incomplete utf-8 tail at stream end: \
                             valid_up_to={}, bytes={}",
                            valid_up_to,
                            debug_utf8_bytes(&self.pending, valid_up_to, None)
                        );
                        decoded.push(char::REPLACEMENT_CHARACTER);
                        self.pending.clear();
                        break;
                    } else {
                        if valid_up_to > 0 {
                            self.pending.drain(..valid_up_to);
                        }
                        break;
                    }
                },
            }
        }

        (!decoded.is_empty()).then_some(decoded)
    }
}

// ─── Helpers ────────────────────────────────────────────────────────────

fn valid_utf8_prefix(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(prefix) => prefix,
        Err(error) => {
            tracing::error!(%error, "Utf8Error::valid_up_to returned an invalid prefix");
            ""
        },
    }
}

/// 格式化 UTF-8 字节片段用于日志输出。
fn debug_utf8_bytes(bytes: &[u8], valid_up_to: usize, invalid_len: Option<usize>) -> String {
    let start = valid_up_to.saturating_sub(8);
    let end = invalid_len
        .map(|len| (valid_up_to + len + 8).min(bytes.len()))
        .unwrap_or(bytes.len().min(valid_up_to + 8));

    let slice = &bytes[start..end];
    let mut out = String::with_capacity(slice.len() * 3 + 2);
    for (i, b) in slice.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let pos = start + i;
        if pos == valid_up_to {
            out.push('[');
        }
        let _ = write!(out, "{b:02x}");
        if invalid_len.is_some_and(|len| len > 0 && pos == valid_up_to + len - 1) {
            out.push(']');
        }
    }
    out
}

/// 清理 JSON 片段，去除控制字符但保留所有可打印字符（包括 Unicode）。
///
/// 无控制字符时零分配返回借用切片。
pub(crate) fn clean_json_fragment(fragment: &str) -> Cow<'_, str> {
    if !has_disallowed_control_chars(fragment) {
        return Cow::Borrowed(fragment);
    }
    Cow::Owned(strip_disallowed_control_chars(fragment))
}

/// 清理 `Cow<str>` 形式的 JSON 片段：无控制字符时原样返回（`Cow::Owned` 零拷贝透传）。
pub(crate) fn clean_json_fragment_cow(fragment: Cow<'_, str>) -> Cow<'_, str> {
    if !has_disallowed_control_chars(&fragment) {
        return fragment;
    }
    Cow::Owned(strip_disallowed_control_chars(&fragment))
}

fn has_disallowed_control_chars(fragment: &str) -> bool {
    fragment
        .chars()
        .any(|c| c.is_control() && !c.is_whitespace())
}

fn strip_disallowed_control_chars(fragment: &str) -> String {
    fragment
        .chars()
        .filter(|&c| !c.is_control() || c.is_whitespace())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_lines(
        reader: &mut SseLineReader,
        text: &str,
    ) -> Result<Vec<String>, StreamDecoderError> {
        let mut lines = Vec::new();
        reader.push_chunk(text, |line| {
            lines.push(line.to_owned());
            true
        })?;
        Ok(lines)
    }

    #[test]
    fn sse_line_reader_splits_on_newline() {
        let mut reader = SseLineReader::new();
        let lines = collect_lines(&mut reader, "data: hello\ndata: world\n").unwrap();
        assert_eq!(lines, vec!["data: hello", "data: world"]);
    }

    #[test]
    fn sse_line_reader_buffers_partial_line() {
        let mut reader = SseLineReader::new();
        let lines = collect_lines(&mut reader, "data: hel").unwrap();
        assert!(lines.is_empty());
        let lines = collect_lines(&mut reader, "lo\n").unwrap();
        assert_eq!(lines, vec!["data: hello"]);
    }

    #[test]
    fn sse_line_reader_flush_returns_remaining() {
        let mut reader = SseLineReader::new();
        collect_lines(&mut reader, "data: last").unwrap();
        assert_eq!(reader.flush(), Some("data: last".to_string()));
    }

    #[test]
    fn sse_line_reader_flush_returns_none_when_empty() {
        let mut reader = SseLineReader::new();
        collect_lines(&mut reader, "data: done\n").unwrap();
        assert_eq!(reader.flush(), None);
    }

    #[test]
    fn sse_line_reader_handles_crlf() {
        let mut reader = SseLineReader::new();
        let lines = collect_lines(&mut reader, "data: hello\r\ndata: world\r\n").unwrap();
        assert_eq!(lines, vec!["data: hello", "data: world"]);
    }

    #[test]
    fn utf8_decoder_handles_multibyte_boundary() {
        let mut decoder = Utf8StreamDecoder::new();
        // "你好" = e4 bd a0 e5 a5 bd
        let first = decoder.push(&[0xe4, 0xbd]).unwrap();
        assert!(first.is_none());
        let second = decoder.push(&[0xa0, 0xe5, 0xa5, 0xbd]).unwrap();
        assert_eq!(second.as_deref(), Some("你好"));
    }

    #[test]
    fn utf8_decoder_finish_replaces_incomplete_tail() {
        let mut decoder = Utf8StreamDecoder::new();
        decoder.push(&[0xe4, 0xbd]).unwrap();
        let result = decoder.finish();
        assert!(result.is_some());
        assert!(result.unwrap().contains('\u{FFFD}'));
    }

    #[test]
    fn sse_line_reader_rejects_oversized_buffer() {
        let mut reader = SseLineReader::new();
        let chunk = "x".repeat(MAX_STREAM_BUFFER_BYTES + 1);
        assert_eq!(
            collect_lines(&mut reader, &chunk),
            Err(StreamDecoderError::BufferOverflow)
        );
    }

    #[test]
    fn utf8_decoder_rejects_oversized_buffer() {
        let mut decoder = Utf8StreamDecoder::new();
        let chunk = vec![0x41; MAX_STREAM_BUFFER_BYTES + 1];
        assert_eq!(
            decoder.push(&chunk),
            Err(StreamDecoderError::BufferOverflow)
        );
    }

    #[test]
    fn debug_utf8_bytes_closes_bracket_for_single_and_multi_byte_invalid_runs() {
        assert_eq!(
            debug_utf8_bytes(&[0x41, 0xff, 0x42], 1, Some(1)),
            "41 [ff] 42"
        );
        assert_eq!(
            debug_utf8_bytes(&[0x41, 0xe4, 0xbd, 0x42], 1, Some(2)),
            "41 [e4 bd] 42"
        );
        assert_eq!(debug_utf8_bytes(&[0x41, 0xe4, 0xbd], 1, None), "41 [e4 bd");
    }
}
