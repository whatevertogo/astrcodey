//! Streaming-safe Markdown, code block, table, and unified diff renderer.
//!
//! All wrapping is performed using Unicode terminal display width (`unicode-width`)
//! so CJK glyphs, emojis, and wide punctuation stay aligned inside cards and modals.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthChar;

use crate::tui::theme::GrokPalette;

/// Renders Markdown content (including incomplete streaming blocks) into styled lines
/// constrained to `width` terminal columns.
pub(crate) fn render_markdown(
    text: &str,
    width: usize,
    palette: &GrokPalette,
    base_style: Style,
) -> Vec<Line<'static>> {
    let width = width.max(8);
    let raw_lines: Vec<&str> = text.lines().collect();
    if raw_lines.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut idx = 0usize;

    while idx < raw_lines.len() {
        let line = raw_lines[idx];
        let trimmed = line.trim();

        // Fenced code block (handles unclosed fences safely during streaming).
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim();
            idx += 1;
            let mut code_lines = Vec::new();
            while idx < raw_lines.len() {
                if raw_lines[idx].trim().starts_with("```") {
                    idx += 1;
                    break;
                }
                code_lines.push(raw_lines[idx]);
                idx += 1;
            }
            render_code_block(lang, &code_lines, width, palette, &mut out);
            continue;
        }

        // Blank paragraph separator (avoid stacking multiple blank rows).
        if trimmed.is_empty() {
            if out.last().is_some_and(|l| !is_line_blank(l)) {
                out.push(Line::default());
            }
            idx += 1;
            continue;
        }

        // Horizontal rule.
        if is_horizontal_rule(trimmed) {
            let rule = "─".repeat(width.min(64));
            out.push(Line::from(Span::styled(rule, palette.subtle())));
            idx += 1;
            continue;
        }

        // Markdown pipe table (header + separator row).
        if looks_like_table_row(trimmed)
            && idx + 1 < raw_lines.len()
            && is_table_separator(raw_lines[idx + 1].trim())
        {
            let mut table_rows = vec![raw_lines[idx]];
            idx += 2; // skip header + separator
            while idx < raw_lines.len() && looks_like_table_row(raw_lines[idx].trim()) {
                table_rows.push(raw_lines[idx]);
                idx += 1;
            }
            render_table(&table_rows, width, palette, &mut out);
            continue;
        }

        // Headings.
        if let Some((level, heading_text)) = parse_heading(trimmed) {
            let style = match level {
                1 => palette.accent_bold().add_modifier(Modifier::UNDERLINED),
                2 => palette.accent_bold(),
                _ => palette.primary().add_modifier(Modifier::BOLD),
            };
            let prefix = match level {
                1 => "▌ ",
                2 => "▍ ",
                _ => "▎ ",
            };
            let spans = parse_inline_spans(heading_text, style, palette);
            out.extend(wrap_styled_spans(
                spans,
                width,
                vec![Span::styled(prefix, palette.accent())],
                vec![Span::styled("  ", palette.muted())],
            ));
            idx += 1;
            continue;
        }

        // Blockquote.
        if let Some(quote) = trimmed
            .strip_prefix("> ")
            .or_else(|| trimmed.strip_prefix('>'))
        {
            let quote_style = palette.secondary().add_modifier(Modifier::ITALIC);
            let spans = parse_inline_spans(quote.trim_start(), quote_style, palette);
            out.extend(wrap_styled_spans(
                spans,
                width,
                vec![Span::styled("│ ", palette.accent())],
                vec![Span::styled("│ ", palette.accent())],
            ));
            idx += 1;
            continue;
        }

        // Unordered bullet list.
        if let Some((indent, content)) = parse_bullet_item(line) {
            let pad = " ".repeat(indent.min(6));
            let bullet_first = vec![
                Span::styled(pad.clone(), base_style),
                Span::styled("• ", palette.accent()),
            ];
            let bullet_cont = vec![Span::styled(format!("{pad}  "), base_style)];
            let spans = parse_inline_spans(content, base_style, palette);
            out.extend(wrap_styled_spans(spans, width, bullet_first, bullet_cont));
            idx += 1;
            continue;
        }

        // Ordered list.
        if let Some((indent, number, content)) = parse_ordered_item(line) {
            let pad = " ".repeat(indent.min(6));
            let marker = format!("{pad}{number}. ");
            let cont = " ".repeat(display_width(&marker));
            let spans = parse_inline_spans(content, base_style, palette);
            out.extend(wrap_styled_spans(
                spans,
                width,
                vec![Span::styled(marker, palette.accent())],
                vec![Span::styled(cont, base_style)],
            ));
            idx += 1;
            continue;
        }

        // Plain paragraph line.
        let spans = parse_inline_spans(line, base_style, palette);
        out.extend(wrap_styled_spans(spans, width, Vec::new(), Vec::new()));
        idx += 1;
    }

    out
}

/// Renders a unified diff string with Grok green/red highlighting and hunk headers.
pub(crate) fn render_diff_lines(
    diff: &str,
    width: usize,
    palette: &GrokPalette,
    max_lines: Option<usize>,
) -> Vec<Line<'static>> {
    let width = width.max(12);
    let mut lines = Vec::new();
    let total_raw = diff.lines().count();
    let limit = max_lines.unwrap_or(usize::MAX);

    for raw in diff.lines().take(limit) {
        let style = if raw.starts_with("+++") || raw.starts_with("---") {
            palette.muted().add_modifier(Modifier::BOLD)
        } else if raw.starts_with("@@") {
            palette.diff_hunk()
        } else if raw.starts_with('+') {
            palette.diff_add()
        } else if raw.starts_with('-') {
            palette.diff_del()
        } else {
            palette.code_block_line()
        };

        let expanded = raw.replace('\t', "    ");
        let clipped = truncate_to_width(&expanded, width.saturating_sub(2));
        let pad_len = width.saturating_sub(display_width(&clipped) + 1);
        let padded = format!(" {clipped}{}", " ".repeat(pad_len));
        lines.push(Line::from(Span::styled(padded, style)));
    }

    if total_raw > limit {
        lines.push(Line::from(Span::styled(
            format!(
                " … {} more diff lines (click card to expand)",
                total_raw - limit
            ),
            palette.muted(),
        )));
    }

    lines
}

/// Wraps plain text into styled `Line`s using display width.
pub(crate) fn wrap_plain_text(
    text: &str,
    width: usize,
    style: Style,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut is_first_para_line = true;
    for raw in text.lines() {
        let fp = if is_first_para_line {
            is_first_para_line = false;
            first_prefix.clone()
        } else {
            cont_prefix.clone()
        };
        if raw.is_empty() {
            out.push(Line::from(fp));
            continue;
        }
        out.extend(wrap_styled_spans(
            vec![Span::styled(raw.to_string(), style)],
            width,
            fp,
            cont_prefix.clone(),
        ));
    }
    if out.is_empty() && !first_prefix.is_empty() {
        out.push(Line::from(first_prefix));
    }
    out
}

/// Wraps styled spans across terminal rows while honoring Unicode display widths.
pub(crate) fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    width: usize,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let max_width = width.max(6);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans = first_prefix;
    let mut current_width = spans_display_width(&current_spans);

    // Flatten into styled tokens split by whitespace boundaries for natural word wrap.
    let mut tokens: Vec<(String, Style)> = Vec::new();
    for span in spans {
        let style = span.style;
        let content = span.content.as_ref();
        let mut buf = String::new();
        let mut last_ws: Option<bool> = None;
        for ch in content.chars() {
            let is_ws = ch.is_whitespace();
            if let Some(prev) = last_ws
                && prev != is_ws
                && !buf.is_empty()
            {
                tokens.push((std::mem::take(&mut buf), style));
            }
            buf.push(ch);
            last_ws = Some(is_ws);
        }
        if !buf.is_empty() {
            tokens.push((buf, style));
        }
    }

    let cont_prefix_width = spans_display_width(&cont_prefix);

    for (token, style) in tokens {
        let token_w = display_width(&token);
        let is_ws = token.chars().all(char::is_whitespace);

        if current_width + token_w <= max_width {
            push_styled_text(&mut current_spans, &token, style);
            current_width += token_w;
            continue;
        }

        // Skip leading spaces right at a soft wrap break.
        if is_ws {
            if current_width > cont_prefix_width {
                lines.push(Line::from(current_spans));
                current_spans = cont_prefix.clone();
                current_width = cont_prefix_width;
            }
            continue;
        }

        // If the token fits on a fresh line, move to the next line cleanly.
        if cont_prefix_width + token_w <= max_width && current_width > cont_prefix_width {
            lines.push(Line::from(current_spans));
            current_spans = cont_prefix.clone();
            current_width = cont_prefix_width;
            push_styled_text(&mut current_spans, &token, style);
            current_width += token_w;
            continue;
        }

        // Otherwise break the long token character-by-character respecting display width.
        let mut chunk = String::new();
        for ch in token.chars() {
            let cw = char_width(ch);
            if current_width + cw > max_width && current_width > cont_prefix_width {
                if !chunk.is_empty() {
                    push_styled_text(&mut current_spans, &chunk, style);
                    chunk.clear();
                }
                lines.push(Line::from(current_spans));
                current_spans = cont_prefix.clone();
                current_width = cont_prefix_width;
            }
            chunk.push(ch);
            current_width += cw;
        }
        if !chunk.is_empty() {
            push_styled_text(&mut current_spans, &chunk, style);
        }
    }

    if !current_spans.is_empty() || lines.is_empty() {
        lines.push(Line::from(current_spans));
    }

    lines
}

/// Computes terminal display width of a string.
pub(crate) fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Truncates a string to fit within `max_width` columns, appending `…` if truncated.
pub(crate) fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let target = max_width.saturating_sub(1);
    for ch in text.chars() {
        let cw = char_width(ch);
        if used + cw > target {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

fn char_width(ch: char) -> usize {
    ch.width().unwrap_or(0)
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum()
}

fn push_styled_text(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_string(), style));
}

fn is_line_blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|s| s.content.trim().is_empty())
}

fn render_code_block(
    lang: &str,
    code_lines: &[&str],
    width: usize,
    palette: &GrokPalette,
    out: &mut Vec<Line<'static>>,
) {
    let label = if lang.is_empty() { "code" } else { lang };
    let header_left = format!(" ▸ {label} ");
    let fill_len = width.saturating_sub(display_width(&header_left));
    let header = format!("{header_left}{}", "─".repeat(fill_len));
    out.push(Line::from(Span::styled(
        header,
        palette.code_block_header(),
    )));

    if code_lines.is_empty() {
        let empty_row = " ".repeat(width);
        out.push(Line::from(Span::styled(
            empty_row,
            palette.code_block_line(),
        )));
        return;
    }

    let gutter_digits = code_lines.len().to_string().len().max(2);
    let inner_width = width.saturating_sub(gutter_digits + 3).max(8);

    for (idx, raw) in code_lines.iter().enumerate() {
        let expanded = raw.replace('\t', "    ");
        let line_style = style_code_line(lang, &expanded, palette);
        let chunks = split_to_width(&expanded, inner_width);
        for (chunk_idx, chunk) in chunks.into_iter().enumerate() {
            let gutter = if chunk_idx == 0 {
                format!("{:>width$} │ ", idx + 1, width = gutter_digits)
            } else {
                format!("{:>width$} · ", "", width = gutter_digits)
            };
            let pad_len = width.saturating_sub(display_width(&gutter) + display_width(&chunk));
            out.push(Line::from(vec![
                Span::styled(gutter, palette.subtle().bg(palette.code_bg)),
                Span::styled(chunk, line_style),
                Span::styled(" ".repeat(pad_len), palette.code_block_line()),
            ]));
        }
    }
}

fn is_hash_comment(lang: &str, trimmed: &str) -> bool {
    if !trimmed.starts_with('#') {
        return false;
    }
    let normalized = lang.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "rust" | "rs" | "c" | "cpp" | "c++" | "cc" | "cxx" | "h" | "hpp" | "csharp" | "cs"
        | "objc" | "objective-c" | "css" | "scss" | "less" | "html" | "xml" | "markdown" | "md" => {
            false
        },
        "python" | "py" | "sh" | "bash" | "zsh" | "shell" | "yaml" | "yml" | "toml" | "ruby"
        | "rb" | "perl" | "r" | "dockerfile" | "makefile" | "make" | "nix" | "cmake" | "ini"
        | "conf" | "powershell" | "ps1" | "pwsh" | "fish" | "awk" => true,
        _ => {
            // Avoid mistaking Rust attributes (`#[...]`, `#![...]`) or C/C++ preprocessor
            // directives (`#include`, `#define`, ...) for comments when the fence omits a language.
            if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
                return false;
            }
            const DIRECTIVES: [&str; 10] = [
                "#include", "#define", "#undef", "#ifdef", "#ifndef", "#if", "#elif", "#else",
                "#endif", "#pragma",
            ];
            !DIRECTIVES.iter().any(|dir| {
                trimmed.strip_prefix(dir).is_some_and(|rest| {
                    rest.is_empty()
                        || !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                })
            })
        },
    }
}

fn style_code_line(lang: &str, line: &str, palette: &GrokPalette) -> Style {
    let trimmed = line.trim_start();
    let is_diff = matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch");
    if is_diff {
        if line.starts_with('+') && !line.starts_with("+++") {
            return palette.diff_add();
        }
        if line.starts_with('-') && !line.starts_with("---") {
            return palette.diff_del();
        }
        return palette.code_block_line();
    }
    if trimmed.starts_with("//") || is_hash_comment(lang, trimmed) || trimmed.starts_with("-- ") {
        palette.muted().bg(palette.code_bg)
    } else {
        palette.code_block_line()
    }
}

fn split_to_width(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let max_width = max_width.max(4);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let cw = char_width(ch);
        if used + cw > max_width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(ch);
        used += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn render_table(
    raw_rows: &[&str],
    width: usize,
    palette: &GrokPalette,
    out: &mut Vec<Line<'static>>,
) {
    let parsed: Vec<Vec<String>> = raw_rows.iter().map(|r| parse_table_cells(r)).collect();
    let col_count = parsed.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return;
    }

    let mut col_widths = vec![3usize; col_count];
    for row in &parsed {
        for (i, cell) in row.iter().enumerate() {
            col_widths[i] = col_widths[i].max(display_width(cell));
        }
    }

    // Clamp total table width to available columns.
    let chrome = col_count * 3 + 1;
    let budget = width.saturating_sub(chrome).max(col_count * 3);
    let sum: usize = col_widths.iter().sum();
    if sum > budget {
        for w in &mut col_widths {
            *w = ((*w * budget) / sum).max(3);
        }
    }

    let border_top = build_table_border(&col_widths, '┌', '┬', '┐');
    let border_mid = build_table_border(&col_widths, '├', '┼', '┤');
    let border_bot = build_table_border(&col_widths, '└', '┴', '┘');

    out.push(Line::from(Span::styled(border_top, palette.subtle())));
    for (row_idx, row) in parsed.iter().enumerate() {
        let mut spans = vec![Span::styled("│", palette.subtle())];
        let cell_style = if row_idx == 0 {
            palette.accent_bold()
        } else {
            palette.primary()
        };
        for (col_idx, &col_w) in col_widths.iter().enumerate() {
            let cell = row.get(col_idx).map(String::as_str).unwrap_or("");
            let clipped = truncate_to_width(cell, col_w);
            let pad = col_w.saturating_sub(display_width(&clipped));
            spans.push(Span::styled(
                format!(" {clipped}{} ", " ".repeat(pad)),
                cell_style,
            ));
            spans.push(Span::styled("│", palette.subtle()));
        }
        out.push(Line::from(spans));
        if row_idx == 0 && parsed.len() > 1 {
            out.push(Line::from(Span::styled(
                border_mid.clone(),
                palette.subtle(),
            )));
        }
    }
    out.push(Line::from(Span::styled(border_bot, palette.subtle())));
}

fn build_table_border(col_widths: &[usize], left: char, mid: char, right: char) -> String {
    let mut s = String::new();
    s.push(left);
    for (i, &w) in col_widths.iter().enumerate() {
        if i > 0 {
            s.push(mid);
        }
        for _ in 0..(w + 2) {
            s.push('─');
        }
    }
    s.push(right);
    s
}

fn parse_table_cells(row: &str) -> Vec<String> {
    let trimmed = row.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed.split('|').map(|c| c.trim().to_string()).collect()
}

fn looks_like_table_row(trimmed: &str) -> bool {
    trimmed.contains('|') && trimmed.split('|').count() >= 3
}

fn is_table_separator(trimmed: &str) -> bool {
    let cells = parse_table_cells(trimmed);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':') && c.contains('-')
        })
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = trimmed.get(hashes..)?;
        if let Some(after_space) = rest.strip_prefix(' ') {
            return Some((hashes, after_space.trim()));
        }
    }
    None
}

fn parse_bullet_item(line: &str) -> Option<(usize, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let rest = line.get(indent..)?;
    let content = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))?;
    Some((indent, content))
}

fn parse_ordered_item(line: &str) -> Option<(usize, &str, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let rest = line.get(indent..)?;
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let number = rest.get(..digits)?;
    let after = rest.get(digits..)?;
    let content = after.strip_prefix(". ")?;
    Some((indent, number, content))
}

/// Parses inline Markdown markers (`**bold**`, `*italic*`, `` `code` ``, `~~strike~~`,
/// `[text](url)`).
fn parse_inline_spans(text: &str, base: Style, palette: &GrokPalette) -> Vec<Span<'static>> {
    parse_inline_spans_depth(text, base, palette, 0)
}

const MAX_INLINE_NESTING_DEPTH: u8 = 4;

fn parse_inline_spans_depth(
    text: &str,
    base: Style,
    palette: &GrokPalette,
    depth: u8,
) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let mut rest = text;

    while !rest.is_empty() {
        // Inline code: `...`
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(end) = after_tick.find('`')
            && end > 0
        {
            flush_plain(&mut spans, &mut plain, base);
            spans.push(Span::styled(
                format!(" {} ", &after_tick[..end]),
                palette.inline_code(),
            ));
            rest = &after_tick[end + 1..];
            continue;
        }

        // Bold: **...**
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            flush_plain(&mut spans, &mut plain, base);
            let inner = &after[..end];
            let bold_style = base.add_modifier(Modifier::BOLD);
            if depth < MAX_INLINE_NESTING_DEPTH {
                spans.extend(parse_inline_spans_depth(
                    inner,
                    bold_style,
                    palette,
                    depth + 1,
                ));
            } else {
                spans.push(Span::styled(inner.to_string(), bold_style));
            }
            rest = &after[end + 2..];
            continue;
        }

        // Strikethrough: ~~...~~
        if let Some(after) = rest.strip_prefix("~~")
            && let Some(end) = after.find("~~")
            && end > 0
        {
            flush_plain(&mut spans, &mut plain, base);
            let inner = &after[..end];
            let strike_style = palette.muted().add_modifier(Modifier::CROSSED_OUT);
            if depth < MAX_INLINE_NESTING_DEPTH {
                spans.extend(parse_inline_spans_depth(
                    inner,
                    strike_style,
                    palette,
                    depth + 1,
                ));
            } else {
                spans.push(Span::styled(inner.to_string(), strike_style));
            }
            rest = &after[end + 2..];
            continue;
        }

        // Markdown link: [label](url) — stop at the nearest `]` so `[a] text [b](url)` does
        // not greedily swallow `[a] text [b` as a single broken link label.
        if let Some(after_bracket) = rest.strip_prefix('[')
            && let Some(close_bracket) = after_bracket.find(']')
            && let Some(after_paren) = after_bracket[close_bracket + 1..].strip_prefix('(')
            && let Some(close_rel) = after_paren.find(')')
        {
            let label = &after_bracket[..close_bracket];
            let url = &after_paren[..close_rel];
            if !label.is_empty()
                && !label.contains(['[', '\n'])
                && !url.is_empty()
                && !url.chars().any(char::is_whitespace)
            {
                flush_plain(&mut spans, &mut plain, base);
                spans.push(Span::styled(
                    label.to_string(),
                    palette.accent().add_modifier(Modifier::UNDERLINED),
                ));
                spans.push(Span::styled(format!(" ({url})"), palette.muted()));
                rest = &after_paren[close_rel + 1..];
                continue;
            }
        }

        // Italic: *...* (avoid breaking mid-word asterisks)
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && !after.starts_with(' ')
            && let Some(end) = after.find('*')
            && end > 0
        {
            flush_plain(&mut spans, &mut plain, base);
            let inner = &after[..end];
            let italic_style = base.add_modifier(Modifier::ITALIC);
            if depth < MAX_INLINE_NESTING_DEPTH {
                spans.extend(parse_inline_spans_depth(
                    inner,
                    italic_style,
                    palette,
                    depth + 1,
                ));
            } else {
                spans.push(Span::styled(inner.to_string(), italic_style));
            }
            rest = &after[end + 1..];
            continue;
        }

        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            plain.push(ch);
            rest = chars.as_str();
        } else {
            break;
        }
    }

    flush_plain(&mut spans, &mut plain, base);
    spans
}

fn flush_plain(spans: &mut Vec<Span<'static>>, plain: &mut String, style: Style) {
    if !plain.is_empty() {
        spans.push(Span::styled(std::mem::take(plain), style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::ThemeKind;

    #[test]
    fn renders_headings_code_blocks_and_tables() {
        let palette = ThemeKind::GrokNight.palette();
        let md = "\
# Overview

Here is **bold** and `inline_fn()` and [docs](https://example.com).

```rust
fn main() {
    println!(\"hi\");
}
```

| File | Status |
| ---- | ------ |
| mod.rs | done |
";
        let lines = render_markdown(md, 60, &palette, palette.primary());
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Overview"));
        assert!(joined.contains("inline_fn()"));
        assert!(joined.contains("▸ rust"));
        assert!(joined.contains("println!"));
        assert!(joined.contains("mod.rs"));
        assert!(joined.contains('┌'));
    }

    #[test]
    fn handles_unclosed_streaming_fence_without_panicking() {
        let palette = ThemeKind::GrokNight.palette();
        let lines = render_markdown("```python\nprint(1)", 40, &palette, palette.primary());
        assert!(lines.len() >= 2);
    }

    #[test]
    fn wraps_cjk_text_within_column_budget() {
        let palette = ThemeKind::GrokNight.palette();
        let text = "这是一段用于测试终端宽字符换行能力的中文长句内容";
        let lines = render_markdown(text, 16, &palette, palette.primary());
        assert!(lines.len() >= 3);
        for line in lines {
            let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                display_width(&rendered) <= 16,
                "line exceeded budget: {rendered:?} (w={})",
                display_width(&rendered)
            );
        }
    }

    #[test]
    fn renders_unified_diff_with_truncation_notice() {
        let palette = ThemeKind::GrokNight.palette();
        let diff = "--- a/foo.rs\n+++ b/foo.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n";
        let lines = render_diff_lines(diff, 40, &palette, Some(3));
        assert_eq!(lines.len(), 4);
        assert!(lines[3].to_string().contains("more diff lines"));
    }

    #[test]
    fn code_line_styling_distinguishes_comments_attributes_and_diffs() {
        let palette = ThemeKind::GrokNight.palette();
        let comment = palette.muted().bg(palette.code_bg);
        let normal = palette.code_block_line();

        assert_eq!(
            style_code_line("rust", "#[derive(Debug)]", &palette),
            normal
        );
        assert_eq!(style_code_line("c", "#include <stdio.h>", &palette), normal);
        assert_eq!(style_code_line("", "#[test]", &palette), normal);
        assert_eq!(style_code_line("", "#include <stdint.h>", &palette), normal);
        assert_eq!(
            style_code_line("python", "# real comment", &palette),
            comment
        );
        assert_eq!(style_code_line("rust", "+1", &palette), normal);
        assert_eq!(
            style_code_line("diff", "+added", &palette),
            palette.diff_add()
        );
        assert_eq!(
            style_code_line("patch", "-removed", &palette),
            palette.diff_del()
        );
    }

    #[test]
    fn inline_parser_handles_preceding_brackets_and_nested_code_in_bold() {
        let palette = ThemeKind::GrokNight.palette();
        let link_style = palette.accent().add_modifier(Modifier::UNDERLINED);

        let spans = parse_inline_spans(
            "[a] text [b](https://example.com)",
            palette.primary(),
            &palette,
        );
        assert!(spans.iter().any(|s| s.content.as_ref() == "[a] text "));
        assert!(
            spans
                .iter()
                .any(|s| s.content.as_ref() == "b" && s.style == link_style)
        );

        let nested = parse_inline_spans("**bold `code`**", palette.primary(), &palette);
        assert!(nested.iter().any(|s| {
            s.content.as_ref() == "bold " && s.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert!(
            nested
                .iter()
                .any(|s| s.content.as_ref() == " code " && s.style == palette.inline_code())
        );
    }
}
