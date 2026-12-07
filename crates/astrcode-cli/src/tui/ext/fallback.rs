//! Default fallback tool renderer — generic tool summary.

use astrcode_core::{tool::ToolResult, types::inline_preview};

use crate::tui::render::{RenderSpec, RenderTone};

/// Default renderer used when no specific built-in tool renderer matches.
pub(crate) fn render_default_result(tool_name: &str, result: &ToolResult) -> RenderSpec {
    let body = result_body(tool_name, result);
    RenderSpec::Text {
        text: body,
        tone: if result.is_error {
            RenderTone::Error
        } else {
            Default::default()
        },
    }
}

fn result_body(tool_name: &str, result: &ToolResult) -> String {
    if result.is_error {
        let error = result
            .error
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or(&result.content);
        return prefixed_lines("error", error, 8);
    }
    let content = result.content.trim();
    if content.is_empty() {
        return "⎿ done".into();
    }
    match tool_name {
        "read" => format!("⎿ read {} line(s)", content.lines().count().max(1)),
        "glob" => prefixed_lines("matched files", content, 8),
        "grep" => prefixed_lines("matches", content, 10),
        "write" | "edit" | "patch" => prefixed_lines("result", content, 12),
        _ => prefixed_lines("output", content, 16),
    }
}

fn prefixed_lines(label: &str, text: &str, max_lines: usize) -> String {
    use std::fmt::Write;

    let mut preview = Vec::with_capacity(max_lines);
    let mut total_lines = 0usize;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if preview.len() < max_lines {
            preview.push(inline_preview(line, 180));
        }
        total_lines += 1;
    }
    if total_lines == 0 {
        return "⎿ done".into();
    }

    let mut out = String::new();
    let _ = write!(out, "⎿ {label}: {total_lines}");
    for line in preview {
        let _ = write!(out, "\n⎿ {line}");
    }
    if total_lines > max_lines {
        let _ = write!(out, "\n⎿ … {} more", total_lines - max_lines);
    }
    out
}
