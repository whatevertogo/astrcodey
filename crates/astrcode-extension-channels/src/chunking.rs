//! Markdown- and code-fence-aware reply splitting.

const MIN_FENCE_AWARE_CHARS: usize = 32;
const CLOSING_FENCE_CHARS: usize = 4; // "\n```"

/// Split `text` into chunks each containing at most `max_chars` Unicode scalar values.
///
/// When `max_chars >= 32`, splits prefer paragraph/line boundaries and automatically close and
/// reopen triple-backtick Markdown code blocks across chunk boundaries.
pub(crate) fn split_reply(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }
    if limit < MIN_FENCE_AWARE_CHARS {
        return split_by_char_limit(text, limit);
    }

    let mut chunks = Vec::new();
    let mut remaining = text;
    let mut open_fence: Option<String> = None;

    while !remaining.is_empty() {
        let prefix = opening_prefix(open_fence.as_deref());
        let prefix_chars = prefix.chars().count();
        if prefix_chars + remaining.chars().count() <= limit {
            chunks.push(format!("{prefix}{remaining}"));
            break;
        }

        if let Some(split) = find_line_split(remaining, prefix_chars, limit, open_fence.clone()) {
            let raw_body = remaining[..split.byte_end].trim_end_matches(['\r', '\n']);
            if !raw_body.is_empty() {
                let mut chunk = format!("{prefix}{raw_body}");
                if split.fence_after.is_some() {
                    chunk.push_str("\n```");
                }
                chunks.push(chunk);
            }
            open_fence = split.fence_after;
            remaining = remaining[split.byte_end..].trim_start_matches(['\r', '\n']);
            continue;
        }

        let closing_reserve = if open_fence.is_some() {
            CLOSING_FENCE_CHARS
        } else {
            0
        };
        let avail_chars = limit.saturating_sub(prefix_chars + closing_reserve).max(1);
        let mut split_byte = find_inline_split(remaining, avail_chars);
        let mut fence_after = scan_fence_state(open_fence.as_deref(), &remaining[..split_byte]);
        if open_fence.is_none() && fence_after.is_some() {
            let avail_with_closing = limit
                .saturating_sub(prefix_chars + CLOSING_FENCE_CHARS)
                .max(1);
            split_byte = find_inline_split(remaining, avail_with_closing);
            fence_after = scan_fence_state(open_fence.as_deref(), &remaining[..split_byte]);
        }
        let raw_body = &remaining[..split_byte];
        let mut chunk = format!("{prefix}{raw_body}");
        if fence_after.is_some() {
            chunk.push_str("\n```");
        }
        chunks.push(chunk);
        open_fence = fence_after;
        remaining = remaining[split_byte..].trim_start_matches(' ');
    }

    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

struct LineSplit {
    byte_end: usize,
    fence_after: Option<String>,
}

fn opening_prefix(open_fence: Option<&str>) -> String {
    match open_fence {
        Some(fence) => format!("{fence}\n"),
        None => String::new(),
    }
}

fn find_line_split(
    text: &str,
    prefix_chars: usize,
    limit: usize,
    initial_fence: Option<String>,
) -> Option<LineSplit> {
    let mut fence = initial_fence;
    let mut consumed_bytes = 0usize;
    let mut consumed_chars = 0usize;
    let mut last_line_break: Option<LineSplit> = None;
    let mut last_blank_break: Option<LineSplit> = None;

    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        let line_chars = line.chars().count();
        let next_chars = consumed_chars + line_chars;
        let next_fence = advance_fence_state(fence.as_deref(), line);
        let closing_chars = if next_fence.is_some() {
            CLOSING_FENCE_CHARS
        } else {
            0
        };
        if prefix_chars + next_chars + closing_chars > limit {
            break;
        }
        consumed_bytes += line.len();
        consumed_chars = next_chars;
        fence = next_fence;
        let candidate = LineSplit {
            byte_end: consumed_bytes,
            fence_after: fence.clone(),
        };
        if line.trim().is_empty() {
            last_blank_break = Some(LineSplit {
                byte_end: candidate.byte_end,
                fence_after: candidate.fence_after.clone(),
            });
        }
        last_line_break = Some(candidate);
    }

    let min_useful_chars = limit / 3;
    if let Some(blank) = last_blank_break
        && text[..blank.byte_end].chars().count() >= min_useful_chars
    {
        return Some(blank);
    }
    last_line_break.filter(|split| text[..split.byte_end].chars().count() >= min_useful_chars)
}

fn find_inline_split(text: &str, max_chars: usize) -> usize {
    let mut hard_byte = text.len();
    let mut last_space_byte = None;
    let min_space_char = max_chars / 2;

    for (char_idx, (byte_idx, ch)) in text.char_indices().enumerate() {
        if char_idx == max_chars {
            hard_byte = byte_idx;
            break;
        }
        if char_idx >= min_space_char && (ch == ' ' || ch == '\t') {
            last_space_byte = Some(byte_idx + ch.len_utf8());
        }
    }

    let min_byte = text.chars().next().map_or(text.len(), char::len_utf8);
    last_space_byte.unwrap_or(hard_byte).max(min_byte)
}

fn scan_fence_state(initial: Option<&str>, text: &str) -> Option<String> {
    let mut fence = initial.map(str::to_owned);
    for line in text.lines() {
        fence = advance_fence_state(fence.as_deref(), line);
    }
    fence
}

fn advance_fence_state(current_fence: Option<&str>, line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return current_fence.map(str::to_owned);
    }
    let after_ticks = trimmed[ticks..].trim();
    match current_fence {
        None => {
            let lang: String = after_ticks
                .split_whitespace()
                .next()
                .unwrap_or("")
                .chars()
                .take(12)
                .collect();
            Some(format!("```{lang}"))
        },
        Some(_) if after_ticks.is_empty() => None,
        Some(existing) => Some(existing.to_owned()),
    }
}

fn split_by_char_limit(text: &str, max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    for ch in text.chars() {
        if current_len >= max_chars {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current.push(ch);
        current_len += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::split_reply;

    #[test]
    fn split_reply_respects_character_limit() {
        assert_eq!(split_reply("abcdef", 2), vec!["ab", "cd", "ef"]);
        assert_eq!(split_reply("你好世界", 2), vec!["你好", "世界"]);
    }

    #[test]
    fn split_reply_preserves_markdown_code_fences_across_chunks() {
        let input = "Intro paragraph\n\n```rust\nlet alpha = 1;\nlet beta = 2;\nlet gamma = \
                     3;\n```\n\nTail";
        let chunks = split_reply(input, 45);
        assert!(chunks.len() >= 2, "expected multiple chunks: {chunks:?}");
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= 45,
                "chunk exceeded limit: {chunk:?}"
            );
            let fence_count = chunk.matches("```").count();
            assert_eq!(
                fence_count % 2,
                0,
                "unbalanced code fence in chunk: {chunk:?}"
            );
        }
    }

    #[test]
    fn split_reply_closes_fence_for_single_long_code_line() {
        let input = format!("```rust\n{}\n```", "a".repeat(120));
        let chunks = split_reply(&input, 45);
        assert!(chunks.len() >= 3, "expected >= 3 chunks: {chunks:?}");
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= 45,
                "chunk exceeded limit: {chunk:?}"
            );
            assert_eq!(
                chunk.matches("```").count() % 2,
                0,
                "unbalanced code fence in chunk: {chunk:?}"
            );
        }
    }
}
