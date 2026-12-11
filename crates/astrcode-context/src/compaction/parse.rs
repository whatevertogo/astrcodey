//! Compact 输出解析与 contract 校验。
//!
//! 模型必须返回一个 `<summary>...</summary>` 块，并包含固定九段标题。
//! 这里不理解每段内容的语义，只守住结构 contract；摘要质量由 prompt 约束。

pub(super) const REQUIRED_SUMMARY_SECTIONS: [&str; 9] = [
    "1. Primary Request and Intent:",
    "2. Key Technical Concepts:",
    "3. Files and Code Sections:",
    "4. Errors and fixes:",
    "5. Problem Solving:",
    "6. All user messages:",
    "7. Pending Tasks:",
    "8. Current Work:",
    "9. Optional Next Step:",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedCompactOutput {
    /// 已去掉外层 `<summary>` 标签的摘要正文。
    pub(super) summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompactParseError {
    detail: String,
}

impl CompactParseError {
    pub(super) fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for CompactParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for CompactParseError {}

/// 解析 provider/runner 返回的 compact 文本。
///
/// 为了容忍模型偶尔包一层 markdown fence，这里会先剥掉最外层 fence，
/// 但不会接受缺失 `<summary>` 或缺少九段标题的输出。
pub(super) fn parse_compact_output(
    content: &str,
) -> Result<ParsedCompactOutput, CompactParseError> {
    let normalized = strip_outer_markdown_code_fence(content);
    let summary = extract_xml_block(&normalized, "summary")?
        .ok_or_else(|| CompactParseError::new("compact response missing <summary> block"))?;

    if summary.trim().is_empty() {
        return Err(CompactParseError::new("compact summary response was empty"));
    }
    if let Some(missing_section) = REQUIRED_SUMMARY_SECTIONS
        .iter()
        .find(|section| !summary.contains(**section))
    {
        return Err(CompactParseError::new(format!(
            "compact summary missing required section title: {missing_section}"
        )));
    }

    Ok(ParsedCompactOutput { summary })
}

/// 从任意 compact-ish 文本里提取可放回上下文的摘要。
///
/// 这是 assembler 的宽容路径：用于格式化已有 summary 或 deterministic fallback，
/// 不用于 provider-backed compact 的严格 contract 判断。
pub(super) fn extract_summary_for_context(content: &str) -> String {
    let normalized = strip_outer_markdown_code_fence(content);
    if let Ok(Some(summary)) = extract_xml_block(&normalized, "summary") {
        return summary;
    }
    let without_analysis = match strip_xml_block(&normalized, "analysis") {
        Ok(stripped) => stripped,
        Err(_) => normalized,
    };
    clean_compact_fallback_text(&without_analysis)
}

/// 提取指定 XML-ish 标签内容。
///
/// 这里只实现 compact contract 所需的轻量解析：大小写不敏感，允许 opening tag
/// 带空白/属性，但不尝试成为通用 XML parser。
fn extract_xml_block(content: &str, tag: &str) -> Result<Option<String>, CompactParseError> {
    let Some((_, open_end)) = find_opening_tag(content, tag) else {
        return Ok(None);
    };
    let Some((close_start, _close_end)) = find_closing_tag(&content[open_end..], tag) else {
        return Err(CompactParseError::new(format!(
            "compact response missing closing </{tag}> tag"
        )));
    };
    let close_start = open_end + close_start;
    Ok(Some(content[open_end..close_start].trim().to_string()))
}

/// 删除指定 XML-ish 块，用于 fallback 清理 `<analysis>` 等临时内容。
fn strip_xml_block(content: &str, tag: &str) -> Result<String, CompactParseError> {
    let Some((open_start, open_end)) = find_opening_tag(content, tag) else {
        return Ok(content.trim().to_string());
    };
    let Some((_close_start, close_end)) = find_closing_tag(&content[open_end..], tag) else {
        return Err(CompactParseError::new(format!(
            "compact response missing closing </{tag}> tag"
        )));
    };
    let close_end = open_end + close_end;
    let mut stripped = String::with_capacity(content.len().saturating_sub(close_end - open_start));
    stripped.push_str(&content[..open_start]);
    stripped.push_str(&content[close_end..]);
    Ok(stripped.trim().to_string())
}

fn find_opening_tag(content: &str, tag: &str) -> Option<(usize, usize)> {
    let lower = content.to_ascii_lowercase();
    let needle = format!("<{tag}");
    let mut start = 0;
    while let Some(relative) = lower[start..].find(&needle) {
        let tag_start = start + relative;
        let after = lower[tag_start + needle.len()..].chars().next();
        if after.is_some_and(|ch| ch != '>' && !ch.is_ascii_whitespace()) {
            start = tag_start + needle.len();
            continue;
        }
        let tag_end = lower[tag_start..].find('>')? + tag_start + 1;
        return Some((tag_start, tag_end));
    }
    None
}

fn find_closing_tag(content: &str, tag: &str) -> Option<(usize, usize)> {
    let lower = content.to_ascii_lowercase();
    let needle = format!("</{}", tag.to_ascii_lowercase());
    let mut search_end = lower.len();
    while let Some(tag_start) = lower[..search_end].rfind(&needle) {
        let after_name = tag_start + needle.len();
        let rest = &lower[after_name..];
        if let Some(rel_end) = rest.find('>') {
            let between = &rest[..rel_end];
            if between.bytes().all(|byte| byte.is_ascii_whitespace()) {
                return Some((tag_start, after_name + rel_end + 1));
            }
        }
        search_end = tag_start;
    }
    None
}

fn strip_markdown_code_fence(content: &str) -> String {
    let trimmed = content.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_string();
    }

    let body = trimmed.lines().skip(1).collect::<Vec<_>>().join("\n");
    let body = body.trim_end();
    body.strip_suffix("```").unwrap_or(body).trim().to_string()
}

/// 反复剥掉外层 markdown fence，容忍模型输出 ```xml ``` 再嵌一层 fence。
fn strip_outer_markdown_code_fence(content: &str) -> String {
    let mut current = content.trim().to_string();
    loop {
        let stripped = strip_markdown_code_fence(&current);
        if stripped == current {
            return current;
        }
        current = stripped;
    }
}

/// fallback 清理：保留文本主体，去掉常见“Here is the summary”式前缀。
fn clean_compact_fallback_text(content: &str) -> String {
    let lines = content.lines().map(str::trim_end).collect::<Vec<_>>();
    let first_meaningful = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    let cleaned = lines
        .into_iter()
        .skip(first_meaningful)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    strip_leading_summary_preamble(&cleaned)
}

fn strip_leading_summary_preamble(content: &str) -> String {
    let mut lines = content.lines();
    let Some(first_line) = lines.next() else {
        return String::new();
    };
    if is_summary_preamble_line(first_line.trim()) {
        return lines.collect::<Vec<_>>().join("\n").trim().to_string();
    }
    content.trim().to_string()
}

fn is_summary_preamble_line(line: &str) -> bool {
    let normalized = line
        .trim_matches(|ch: char| matches!(ch, '*' | '#' | '-' | ':' | ' '))
        .trim();
    normalized.eq_ignore_ascii_case("summary")
        || normalized.eq_ignore_ascii_case("here is the summary")
        || normalized.eq_ignore_ascii_case("compact summary")
        || normalized.eq_ignore_ascii_case("here's the summary")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_summary_body(extra_detail: &str) -> String {
        format!(
            "1. Primary Request and Intent:\n   {extra_detail}\n\n2. Key Technical Concepts:\n   \
             - XML tags\n\n3. Files and Code Sections:\n   - parse.rs\n\n4. Errors and fixes:\n   \
             - fixed parser\n\n5. Problem Solving:\n   - verified edge cases\n\n6. All user \
             messages:\n   - fix parser\n\n7. Pending Tasks:\n   - (none)\n\n8. Current Work:\n   \
             - testing\n\n9. Optional Next Step:\n   - (none)"
        )
    }

    #[test]
    fn find_closing_tag_skips_false_prefix_matches_and_quoted_closing_tags() {
        let with_false_prefix = format!(
            "<summary>\n{}\n</summary_old>\n</summary>",
            full_summary_body("handle </summary_old> tag")
        );
        let parsed = parse_compact_output(&with_false_prefix).expect("should skip </summary_old>");
        assert!(parsed.summary.contains("handle </summary_old> tag"));
        assert!(parsed.summary.contains("9. Optional Next Step:"));

        let with_trailing_false_prefix = format!(
            "<summary>\n{}\n</summary>\n</summary_old>",
            full_summary_body("trailing false prefix")
        );
        let parsed = parse_compact_output(&with_trailing_false_prefix)
            .expect("should scan past trailing </summary_old>");
        assert!(parsed.summary.contains("trailing false prefix"));
        assert!(parsed.summary.contains("9. Optional Next Step:"));

        let with_quoted_close = format!(
            "<summary>\n{}\n</summary>",
            full_summary_body("in parse.rs, locate the outer `</summary>` tag reliably")
        );
        let parsed = parse_compact_output(&with_quoted_close)
            .expect("quoted </summary> inside prose must not truncate");
        assert!(
            parsed
                .summary
                .contains("in parse.rs, locate the outer `</summary>` tag reliably")
        );
        assert!(parsed.summary.contains("9. Optional Next Step:"));
    }
}
