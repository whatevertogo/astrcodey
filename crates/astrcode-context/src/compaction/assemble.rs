//! Compact summary 的上下文消息封装。
//!
//! Parser 负责校验模型输出；assembler 负责把摘要变成后续 provider request
//! 能稳定识别的 synthetic user message。

use astrcode_core::compaction::COMPACT_SUMMARY_MARKER;

use super::{COMPACT_SUMMARY_END, parse::extract_summary_for_context};
use crate::CompactSummaryRenderOptions;

const COMPACT_CONTINUATION_PREAMBLE: &str = "This session is being continued from a previous \
                                             conversation that ran out of context. The summary \
                                             below covers the earlier portion of the conversation.";
const COMPACT_CONTINUATION_INSTRUCTIONS: &str =
    "Continue the conversation from where it left off without asking the user any further \
     questions. Resume directly: do not acknowledge this summary, do not recap it, and do not \
     preface your response with \"I'll continue\" or similar. Pick up the last task as if the \
     context break never happened.";
const COMPACT_TRANSCRIPT_HINT_PREFIX: &str = "If you need specific details from before compaction \
                                              (like exact code snippets, error messages, or \
                                              content you generated), read the full transcript at ";
const COMPACT_EXTENSION_INSTRUCTIONS_HEADER: &str = "Extension instructions to preserve:";
const COMPACT_EXTENSION_INSTRUCTIONS_MARKER: &str = "\n\nExtension instructions to preserve:\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompactSummaryEnvelope {
    /// 已去掉 `<compact_summary>` 包装和 `Summary:` 前缀的正文。
    pub(super) summary: String,
}

/// 将任意摘要文本标准化为 `Summary:\n...` 形态。
pub(super) fn format_compact_summary(summary: &str) -> String {
    let summary = extract_summary_for_context(summary);
    if summary
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("summary:")
    {
        summary.trim().to_string()
    } else {
        format!("Summary:\n{}", summary.trim())
    }
}

/// 构造压缩后重新注入 provider history 的 synthetic user message 文本。
pub(super) fn compact_summary_message_text(
    summary: &str,
    options: &CompactSummaryRenderOptions,
) -> String {
    let mut body = vec![
        COMPACT_CONTINUATION_PREAMBLE.to_string(),
        COMPACT_CONTINUATION_INSTRUCTIONS.to_string(),
        String::new(),
        format_compact_summary(summary),
    ];

    if let Some(path) = options
        .transcript_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        body.extend([
            String::new(),
            format!("{COMPACT_TRANSCRIPT_HINT_PREFIX}{path}"),
        ]);
    }

    if !options.custom_instructions.is_empty() {
        body.push(String::new());
        body.push(COMPACT_EXTENSION_INSTRUCTIONS_HEADER.to_string());
        for instruction in &options.custom_instructions {
            body.push(format!("- {instruction}"));
        }
    }

    format!(
        "{COMPACT_SUMMARY_MARKER}\n{}\n{COMPACT_SUMMARY_END}",
        body.join("\n")
    )
}

/// 从 synthetic compact message 中取回摘要正文。
pub(super) fn parse_compact_summary_message(content: &str) -> Option<CompactSummaryEnvelope> {
    let trimmed = content.trim();
    let body = trimmed
        .strip_prefix(COMPACT_SUMMARY_MARKER)?
        .trim()
        .strip_suffix(COMPACT_SUMMARY_END)?
        .trim();
    let body = strip_compact_preamble(body);
    let body = strip_compact_extension_instructions(body);
    let body = strip_compact_transcript_hint(body);
    let summary = body
        .trim_start()
        .strip_prefix("Summary:")
        .unwrap_or(body)
        .trim();
    (!summary.is_empty()).then(|| CompactSummaryEnvelope {
        summary: summary.to_string(),
    })
}

fn strip_compact_preamble(body: &str) -> &str {
    let stripped = body
        .trim_start()
        .strip_prefix(COMPACT_CONTINUATION_PREAMBLE)
        .map(str::trim)
        .unwrap_or(body);
    stripped
        .strip_prefix(COMPACT_CONTINUATION_INSTRUCTIONS)
        .map(str::trim)
        .unwrap_or(stripped)
}

fn strip_compact_extension_instructions(body: &str) -> &str {
    let trimmed = body.trim_end();
    let Some((prefix, suffix)) = trimmed.rsplit_once(COMPACT_EXTENSION_INSTRUCTIONS_MARKER) else {
        return trimmed;
    };
    if suffix.trim_start().starts_with('-') {
        prefix.trim_end()
    } else {
        trimmed
    }
}

fn strip_compact_transcript_hint(body: &str) -> &str {
    let trimmed = body.trim_end();
    let Some((prefix, last_line)) = trimmed.rsplit_once('\n') else {
        return trimmed;
    };
    if last_line
        .trim_start()
        .starts_with(COMPACT_TRANSCRIPT_HINT_PREFIX)
    {
        prefix.trim_end()
    } else {
        trimmed
    }
}

/// 摘要进入长期上下文前的最后清理。
pub(super) fn sanitize_compact_summary(summary: &str) -> String {
    let collapsed = collapse_compaction_whitespace(summary);
    redact_route_sensitive_tokens(&collapsed)
}

/// 合并多余空行和行尾空白，避免 compact summary 自身继续膨胀。
pub(super) fn collapse_compaction_whitespace(content: &str) -> String {
    let mut output = String::new();
    let mut blank_seen = false;
    for line in content.lines().map(str::trim_end) {
        if line.trim().is_empty() {
            if !blank_seen && !output.trim().is_empty() {
                output.push('\n');
                output.push('\n');
            }
            blank_seen = true;
        } else {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(line);
            blank_seen = false;
        }
    }
    output.trim().to_string()
}

/// 避免把运行时路由 ID 写进长期摘要后继续传播。
fn redact_route_sensitive_tokens(content: &str) -> String {
    let mut redacted = String::with_capacity(content.len());
    let mut token = String::new();
    for ch in content.chars() {
        if ch.is_whitespace() {
            if !token.is_empty() {
                redacted.push_str(&redact_route_token(&token));
                token.clear();
            }
            redacted.push(ch);
        } else {
            token.push(ch);
        }
    }
    if !token.is_empty() {
        redacted.push_str(&redact_route_token(&token));
    }
    redacted
}

fn redact_route_token(token: &str) -> String {
    let lead_trimmed = token.trim_start_matches(['(', '[', '{', '\'', '"', '`']);
    let prefix_len = token.len() - lead_trimmed.len();
    let core = lead_trimmed.trim_end_matches([')', ']', '}', '\'', '"', '`', ',', ';', '.', ':']);
    let suffix_start = prefix_len + core.len();

    let replacement = if let Some(rest) = core.strip_prefix("root-agent:") {
        (!rest.is_empty()).then_some("<agent-id>")
    } else if let Some(rest) = core.strip_prefix("agent-") {
        looks_like_runtime_id(rest).then_some("<agent-id>")
    } else if let Some(rest) = core.strip_prefix("subrun-") {
        looks_like_runtime_id(rest).then_some("<subrun-id>")
    } else if let Some(rest) = core.strip_prefix("session-") {
        looks_like_runtime_id(rest).then_some("<session-id>")
    } else {
        None
    };

    match replacement {
        Some(placeholder) => format!(
            "{}{}{}",
            &token[..prefix_len],
            placeholder,
            &token[suffix_start..]
        ),
        None => token.to_string(),
    }
}

/// 仅将带数字或足够长十六进制/UUID 形态的后缀视作运行时路由 ID，避免误伤 `agent-based` /
/// `session-level` 等普通英文复合词。
fn looks_like_runtime_id(suffix: &str) -> bool {
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':'))
    {
        return false;
    }
    if suffix.bytes().any(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let hex_chars = suffix
        .bytes()
        .filter(|byte| byte.is_ascii_hexdigit())
        .count();
    hex_chars >= 8
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_compact_summary_message_requires_explicit_tags() {
        assert_eq!(parse_compact_summary_message("ordinary user message"), None);
        assert_eq!(
            parse_compact_summary_message("Summary:\nnot wrapped in compact tags"),
            None
        );
        assert_eq!(
            parse_compact_summary_message("<compact_summary>\nunclosed body"),
            None
        );
        assert_eq!(
            parse_compact_summary_message("<compact_summary>\n   \n</compact_summary>"),
            None
        );

        let wrapped = compact_summary_message_text(
            "1. Primary Request and Intent:\n   keep context",
            &CompactSummaryRenderOptions::default(),
        );
        assert_eq!(
            parse_compact_summary_message(&wrapped)
                .expect("valid compact summary")
                .summary,
            "1. Primary Request and Intent:\n   keep context"
        );
    }

    #[test]
    fn redact_route_token_preserves_delimiters_and_english_compounds() {
        assert_eq!(redact_route_token("(agent-42)"), "(<agent-id>)");
        assert_eq!(
            redact_route_token("[\"session-123\","),
            "[\"<session-id>\","
        );
        assert_eq!(redact_route_token("`subrun-9a`"), "`<subrun-id>`");
        assert_eq!(redact_route_token("{session-deadbeef}"), "{<session-id>}");
        assert_eq!(redact_route_token("(root-agent:main)."), "(<agent-id>).");
        // Only the exact trimmed span is replaced, never globally via `.replace()`.
        assert_eq!(redact_route_token("(\"agent-123\")"), "(\"<agent-id>\")");

        // Normal English compounds must not be corrupted.
        for word in [
            "agent-based",
            "(agent-based)",
            "session-level",
            "session-wide,",
            "session-cafe",
            "subrun-mode",
            "root-agent:",
        ] {
            assert_eq!(redact_route_token(word), word, "must not redact {word:?}");
        }
    }
}
