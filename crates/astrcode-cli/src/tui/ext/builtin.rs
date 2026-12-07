//! Built-in tool result renderers with static dispatch.
//!
//! 每个内置工具从 `ToolResult.metadata` 提取结构化数据，产出语义化 `RenderSpec`。
//! TUI render 层负责将 `RenderSpec` 映射为终端着色行。

use astrcode_core::tool::{ToolPresentation, ToolResult};

use super::fallback::render_default_result;
use crate::tui::render::{RenderKeyValue, RenderSpec, RenderTone};

/// 按工具名静态分发内置渲染；未命中时再按结果声明的 presentation intent 复用内置渲染。
pub(crate) fn render_tool_result(tool_name: &str, result: &ToolResult) -> Option<RenderSpec> {
    render_builtin_by_name(tool_name, result).or_else(|| {
        intent_renderer_name(result).and_then(|name| render_builtin_by_name(name, result))
    })
}

fn render_builtin_by_name(tool_name: &str, result: &ToolResult) -> Option<RenderSpec> {
    match tool_name {
        "read" => render_read_result(result),
        "write" => render_write_result(result),
        "edit" => render_edit_result(result),
        "glob" => render_glob_result(result),
        "grep" => render_grep_result(result),
        "shell" | "shell_poll" => render_shell_result(result),
        "patch" => render_patch_result(result),
        "agent" => render_agent_result(result),
        "switchMode" => render_switch_mode_result(result),
        "upsertSessionPlan" => render_upsert_session_plan_result(result),
        _ => None,
    }
}

// ─── Read ─────────────────────────────────────────────────────────────────

fn render_read_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    let path = result
        .metadata
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("file");
    let file_type = result
        .metadata
        .get("fileType")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = if file_type == "image" {
        let bytes = result
            .metadata
            .get("bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let size = if bytes >= 1024 {
            format!("{}KB", bytes / 1024)
        } else {
            format!("{bytes}B")
        };
        format!("Read image ({size}) — {path}")
    } else {
        let lines = result.content.lines().count().max(1);
        let suffix = if file_type.is_empty() {
            String::new()
        } else {
            format!(", {file_type}")
        };
        format!("{path} ({lines} lines{suffix})")
    };
    Some(RenderSpec::Text {
        text,
        tone: RenderTone::Success,
    })
}

// ─── Write / Edit / Patch ─────────────────────────────────────────────────

fn render_diff_box(result: &ToolResult) -> Option<RenderSpec> {
    let diff = result.metadata.get("diff").and_then(|v| v.as_str())?;
    let ins = result
        .metadata
        .get("insertions")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let del = result
        .metadata
        .get("deletions")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    Some(RenderSpec::Box {
        title: None,
        tone: RenderTone::Default,
        children: vec![
            RenderSpec::Diff {
                text: diff.to_string(),
                tone: RenderTone::Default,
            },
            RenderSpec::Text {
                text: format!("+{ins} -{del}"),
                tone: RenderTone::Muted,
            },
        ],
    })
}

fn render_write_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    if let Some(spec) = render_diff_box(result) {
        return Some(spec);
    }

    let created = result
        .metadata
        .get("created")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if created {
        let bytes = result
            .metadata
            .get("newBytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        Some(RenderSpec::Text {
            text: format!("created ({bytes} bytes)"),
            tone: RenderTone::Success,
        })
    } else {
        Some(RenderSpec::Text {
            text: result.content.clone(),
            tone: RenderTone::Success,
        })
    }
}

fn render_edit_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    if let Some(spec) = render_diff_box(result) {
        return Some(spec);
    }
    let ops = result
        .metadata
        .get("operationCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    Some(RenderSpec::Text {
        text: format!("{ops} edit(s) applied"),
        tone: RenderTone::Success,
    })
}

fn render_patch_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    if let Some(spec) = render_diff_box(result) {
        return Some(spec);
    }
    Some(render_default_result("patch", result))
}

// ─── Shell ────────────────────────────────────────────────────────────────

/// 构建「预览前 max_preview 行 → … more → summary → Box」的渲染;
/// content 无有效行时回退为单行 summary 文本。
fn preview_summary_box(
    content: &str,
    max_preview: usize,
    more_suffix: &str,
    summary: String,
    tone: RenderTone,
) -> RenderSpec {
    let mut preview = String::new();
    let mut total_lines = 0usize;
    for line in content.lines() {
        if total_lines < max_preview {
            if total_lines > 0 {
                preview.push('\n');
            }
            preview.push_str(line);
        }
        total_lines += 1;
    }
    if total_lines == 0 {
        return RenderSpec::Text {
            text: summary,
            tone,
        };
    }

    let mut children = vec![RenderSpec::Code {
        language: None,
        text: preview,
        tone: RenderTone::Default,
    }];
    if total_lines > max_preview {
        children.push(RenderSpec::Text {
            text: format!("… {} more{}", total_lines - max_preview, more_suffix),
            tone: RenderTone::Muted,
        });
    }
    children.push(RenderSpec::Text {
        text: summary,
        tone,
    });
    RenderSpec::Box {
        title: None,
        tone: RenderTone::Default,
        children,
    }
}

fn render_shell_result(result: &ToolResult) -> Option<RenderSpec> {
    let exit_code = result
        .metadata
        .get("exitCode")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    let duration = result.duration_ms.unwrap_or(0);
    let timed_out = result
        .metadata
        .get("timedOut")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let status = if timed_out {
        "timed out".to_string()
    } else if exit_code == 0 {
        format_duration(duration)
    } else {
        format!("exit {} · {}", exit_code, format_duration(duration))
    };

    let tone = if result.is_error {
        RenderTone::Error
    } else {
        RenderTone::Success
    };

    let content = result.content.trim();
    Some(preview_summary_box(content, 8, " lines", status, tone))
}

// ─── Grep / Glob ──────────────────────────────────────────────────────────

fn render_grep_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    let returned = result
        .metadata
        .get("returned")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let has_more = result
        .metadata
        .get("hasMore")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let summary = if has_more {
        format!("{returned}+ matches")
    } else {
        format!("{returned} match(es)")
    };

    let content = result.content.trim();
    Some(preview_summary_box(
        content,
        6,
        "",
        summary,
        RenderTone::Success,
    ))
}

fn render_glob_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    let count = result
        .metadata
        .get("count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total = result
        .metadata
        .get("totalMatches")
        .and_then(|v| v.as_u64())
        .unwrap_or(count);
    let has_more = result
        .metadata
        .get("hasMore")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let summary = if has_more {
        format!("{count} of {total} files")
    } else {
        format!("{total} file(s)")
    };

    let content = result.content.trim();
    Some(preview_summary_box(
        content,
        8,
        "",
        summary,
        RenderTone::Success,
    ))
}

// ─── Agent ────────────────────────────────────────────────────────────────

fn render_agent_result(result: &ToolResult) -> Option<RenderSpec> {
    let mut children = Vec::new();
    if let Some(sid) = result
        .metadata
        .get("child_session_id")
        .and_then(|v| v.as_str())
    {
        children.push(RenderSpec::KeyValue {
            entries: vec![RenderKeyValue {
                key: "session".into(),
                value: sid.into(),
                tone: RenderTone::Muted,
            }],
            tone: RenderTone::Default,
        });
    }
    if !result.content.trim().is_empty() {
        children.push(RenderSpec::Markdown {
            text: result.content.clone(),
            tone: if result.is_error {
                RenderTone::Error
            } else {
                RenderTone::Default
            },
        });
    }
    Some(RenderSpec::Box {
        title: Some(if result.is_error {
            "Failed".into()
        } else {
            "Done".into()
        }),
        tone: if result.is_error {
            RenderTone::Error
        } else {
            RenderTone::Success
        },
        children,
    })
}

// ─── SwitchMode / UpsertSessionPlan ───────────────────────────────────────

fn render_switch_mode_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    let gate_status = result.metadata.get("gateStatus").and_then(|v| v.as_str());
    if gate_status != Some("review_pending") {
        return None;
    }
    let plan = result
        .metadata
        .get("planContent")
        .and_then(|v| v.as_str())?;
    let review_pass = result
        .metadata
        .get("reviewPass")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let required = result
        .metadata
        .get("requiredPasses")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);

    let subtitle = format!(
        "Review the plan below. Call switchMode again to approve (pass {review_pass}/{required})."
    );

    Some(RenderSpec::Box {
        title: Some("Plan review".into()),
        tone: RenderTone::Accent,
        children: vec![
            RenderSpec::Text {
                text: subtitle,
                tone: RenderTone::Default,
            },
            RenderSpec::Markdown {
                text: plan.to_string(),
                tone: RenderTone::Default,
            },
        ],
    })
}

fn render_upsert_session_plan_result(result: &ToolResult) -> Option<RenderSpec> {
    if result.is_error {
        return None;
    }
    let plan = result
        .metadata
        .get("planContent")
        .and_then(|v| v.as_str())?;
    let operation = result
        .metadata
        .get("operation")
        .and_then(|v| v.as_str())
        .unwrap_or("updated");
    Some(RenderSpec::Box {
        title: Some(format!("Plan {operation}")),
        tone: RenderTone::Success,
        children: vec![RenderSpec::Markdown {
            text: plan.to_string(),
            tone: RenderTone::Default,
        }],
    })
}

// ─── Helpers & Presentation Intent ────────────────────────────────────────

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// presentation intent 对应的内置工具名。
///
/// 工具名未命中内置列表时（如扩展工具），按结果声明的 intent 复用内置渲染；
/// `Generic` 或未声明返回 `None`，由调用方回退默认摘要。
pub(crate) fn intent_renderer_name(result: &ToolResult) -> Option<&'static str> {
    match result.presentation() {
        Some(ToolPresentation::Terminal) => Some("shell"),
        Some(ToolPresentation::Diff) => Some("write"),
        Some(ToolPresentation::Search) => Some("grep"),
        Some(ToolPresentation::Read) => Some("read"),
        Some(ToolPresentation::Generic) | None => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn intent_renderer_name_maps_presentation_to_builtin_renderers() {
        let cases = [
            (ToolPresentation::Terminal, Some("shell")),
            (ToolPresentation::Diff, Some("write")),
            (ToolPresentation::Search, Some("grep")),
            (ToolPresentation::Read, Some("read")),
            (ToolPresentation::Generic, None),
        ];
        for (presentation, expected) in cases {
            let result = ToolResult::success("ok").with_presentation(presentation);
            assert_eq!(intent_renderer_name(&result), expected, "{presentation:?}");
        }

        assert_eq!(intent_renderer_name(&ToolResult::success("ok")), None);
    }

    #[test]
    fn diff_tools_share_diff_box_and_intent_fallback_renders_extension_diffs() {
        let metadata = BTreeMap::from([
            ("diff".to_string(), json!("@@ -1 +1 @@\n-old\n+new")),
            ("insertions".to_string(), json!(1)),
            ("deletions".to_string(), json!(2)),
        ]);

        for tool_name in ["write", "edit", "patch"] {
            let result = ToolResult::success("ok").with_metadata(metadata.clone());
            let spec = render_tool_result(tool_name, &result).unwrap();
            assert!(matches!(
                spec,
                RenderSpec::Box { ref children, .. }
                    if matches!(children.as_slice(), [
                        RenderSpec::Diff { text, .. },
                        RenderSpec::Text { text: stats, .. }
                    ] if text.contains("+new") && stats == "+1 -2")
            ));
        }

        let ext_result = ToolResult::success("ok")
            .with_metadata(metadata)
            .with_presentation(ToolPresentation::Diff);
        assert!(matches!(
            render_tool_result("custom_ext_tool", &ext_result),
            Some(RenderSpec::Box { .. })
        ));
        assert!(render_tool_result("custom_ext_tool", &ToolResult::success("plain")).is_none());
    }
}
