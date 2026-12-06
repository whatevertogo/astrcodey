//! LSP JSON-RPC 2.0 `Content-Length` stdio framing encoder and streaming decoder.

use serde_json::Value;

/// Encodes one JSON-RPC 2.0 message with strict byte-length `Content-Length` header.
pub(crate) fn encode_frame(payload: &Value) -> Result<String, serde_json::Error> {
    let body = serde_json::to_string(payload)?;
    Ok(format!("Content-Length: {}\r\n\r\n{body}", body.len()))
}

/// Incremental UTF-8/byte buffer that extracts complete LSP JSON-RPC messages across chunk reads.
#[derive(Default)]
pub(crate) struct LspFrameBuffer {
    bytes: Vec<u8>,
}

impl LspFrameBuffer {
    pub(crate) fn push_str(&mut self, chunk: &str) {
        self.bytes.extend_from_slice(chunk.as_bytes());
    }

    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
    }

    /// Pops the next complete JSON-RPC message if buffered; returns `Ok(None)` when more bytes
    /// are needed.
    pub(crate) fn pop_message(&mut self) -> Result<Option<Value>, String> {
        let Some(header_end) = find_header_end(&self.bytes) else {
            return Ok(None);
        };
        let header_bytes = &self.bytes[..header_end];
        let header_str = std::str::from_utf8(header_bytes)
            .map_err(|error| format!("invalid UTF-8 in LSP header: {error}"))?;
        let content_length = parse_content_length(header_str)?;
        let body_start = header_end + 4;
        let Some(body_end) = body_start.checked_add(content_length) else {
            self.bytes.clear();
            return Err("LSP Content-Length overflow".into());
        };
        if self.bytes.len() < body_end {
            return Ok(None);
        }
        let body_bytes = self.bytes[body_start..body_end].to_vec();
        self.bytes.drain(..body_end);
        let value: Value = serde_json::from_slice(&body_bytes)
            .map_err(|error| format!("invalid JSON in LSP frame: {error}"))?;
        Ok(Some(value))
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_content_length(header_block: &str) -> Result<usize, String> {
    for line in header_block.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("Content-Length") {
            return value
                .trim()
                .parse::<usize>()
                .map_err(|error| format!("invalid Content-Length header `{value}`: {error}"));
        }
    }
    Err(format!(
        "missing Content-Length header in LSP frame header block: {:?}",
        header_block.chars().take(120).collect::<String>()
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn encodes_and_decodes_multibyte_and_split_frames() {
        let first = json!({ "jsonrpc": "2.0", "id": 1, "result": { "note": "中文签名" } });
        let second =
            json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {} });
        let wire = format!(
            "{}{}",
            encode_frame(&first).unwrap(),
            encode_frame(&second).unwrap()
        );

        let mut buf = LspFrameBuffer::default();
        // Feed byte-by-byte / split mid-header and mid-body.
        let split_at = wire.len() / 3;
        let split_at = (0..=split_at)
            .rev()
            .find(|&i| wire.is_char_boundary(i))
            .unwrap_or(0);
        buf.push_str(&wire[..split_at]);
        let maybe_one = buf.pop_message().unwrap();
        buf.push_str(&wire[split_at..]);

        let mut decoded = Vec::new();
        if let Some(msg) = maybe_one {
            decoded.push(msg);
        }
        while let Some(msg) = buf.pop_message().unwrap() {
            decoded.push(msg);
        }
        assert_eq!(decoded, vec![first, second]);
    }
}
