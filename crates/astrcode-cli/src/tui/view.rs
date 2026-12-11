//! Grok-inspired full-screen TUI frame renderer.
//!
//! Layout hierarchy (explicit named slots, zero fragile conditional indexing):
//! 1. Top Header Bar (1 row): Braille brand + workspace + git branch + model + context meter
//! 2. Scrollable Transcript Pager (fill): Welcome banner or rich structured cards + scrollbar
//! 3. Optional Attachment Bar (0 or 1 row): clickable image attachment chips
//! 4. Mode-accented Rounded Composer (`3..=8` rows): auto-sizing 1..=6 lines + hardware cursor
//! 5. Bottom Footer Bar (1 row): live status + extension items + keycap hints / toast
//! 6. Floating overlays: `↓ Jump to latest` pill, `/` & `@` inline popups, centered modals

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    },
};

use crate::tui::{
    markdown::{
        display_width, render_diff_lines, render_markdown, truncate_to_width, wrap_plain_text,
    },
    overlays::{render_active_modal, render_composer_popup},
    state::{AppState, FoldHitRegion, FrameHitRegions, format_tokens},
    theme::{BRAND_EMBLEM, GrokPalette, ThemeKind},
    transcript::{
        AssistantEntry, NoticeTone, ThinkingVisibility, ToolCardState, ToolDensity, ToolStatus,
        TranscriptEntry, format_duration,
    },
};

const MAX_COMPOSER_VISIBLE_LINES: usize = 6;
const MIN_RENDER_WIDTH: u16 = 24;
const MIN_RENDER_HEIGHT: u16 = 7;

/// Renders a complete frame and updates `state.hit_regions` and scroll metrics.
pub(crate) fn render_frame(frame: &mut Frame<'_>, state: &mut AppState) {
    let area = frame.area();
    let palette = state.theme.palette();
    state.hit_regions = FrameHitRegions::default();

    if area.width < MIN_RENDER_WIDTH || area.height < MIN_RENDER_HEIGHT {
        let msg = Line::from(Span::styled(
            format!(
                "Resize terminal ({}x{} min)",
                MIN_RENDER_WIDTH, MIN_RENDER_HEIGHT
            ),
            palette.warning(),
        ));
        frame.render_widget(Paragraph::new(msg), area);
        return;
    }

    // Compute auto-sizing composer height (1..=6 text rows + 2 border rows).
    let composer_inner_width = (area.width as usize).saturating_sub(6).max(8);
    let composer_layout = state.composer.visual_layout(composer_inner_width);
    let text_rows = composer_layout
        .lines
        .len()
        .clamp(1, MAX_COMPOSER_VISIBLE_LINES);
    let composer_height = (text_rows + 2) as u16;
    let attachments_height: u16 = if state.composer.attachments().is_empty() {
        0
    } else {
        1
    };

    let [
        header_area,
        transcript_area,
        attachments_area,
        composer_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(attachments_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(frame, header_area, state, &palette);
    render_transcript_pager(frame, transcript_area, state, &palette);
    if attachments_height > 0 {
        render_attachments_bar(frame, attachments_area, state, &palette);
    }
    render_composer(
        frame,
        composer_area,
        state,
        &palette,
        &composer_layout,
        text_rows,
    );
    render_footer(frame, footer_area, state, &palette);

    // Floating popups & centered modals sit on top of the main chrome.
    render_composer_popup(frame, area, composer_area, state, &palette);
    render_active_modal(frame, area, state, &palette);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &GrokPalette) {
    let mut left_spans = vec![
        Span::styled(
            format!(" {BRAND_EMBLEM} "),
            palette.accent_bold().bg(palette.surface_bg),
        ),
        Span::styled(
            "astrcode ",
            palette
                .primary()
                .bg(palette.surface_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", palette.subtle().bg(palette.surface_bg)),
        Span::styled(
            state.short_working_dir(),
            palette.secondary().bg(palette.surface_bg),
        ),
    ];

    if let Some(branch) = &state.git_branch {
        left_spans.push(Span::styled(" ⎇ ", palette.accent().bg(palette.surface_bg)));
        left_spans.push(Span::styled(
            truncate_to_width(branch, 22),
            palette.muted().bg(palette.surface_bg),
        ));
    }

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    if state.is_streaming {
        right_spans.push(Span::styled(
            format!("{} ", palette.spinner_frame(state.tick)),
            palette.warning().bg(palette.surface_bg),
        ));
    }

    let model_label = if state.model_name.is_empty() {
        "default".to_string()
    } else {
        truncate_to_width(&state.model_name, 26)
    };
    right_spans.push(Span::styled(
        format!("◈ {model_label} "),
        palette.accent().bg(palette.surface_bg),
    ));

    if let Some(pct) = state.context_usage_percent() {
        let filled = usize::from(pct / 16).min(6);
        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(6 - filled));
        let meter_style = palette.context_meter_style(pct).bg(palette.surface_bg);
        right_spans.push(Span::styled("│ ", palette.subtle().bg(palette.surface_bg)));
        right_spans.push(Span::styled(format!("{bar} "), meter_style));
        right_spans.push(Span::styled(
            format!(
                "{}/{} ({pct}%) ",
                format_tokens(state.context_used_tokens),
                format_tokens(state.context_window_tokens),
            ),
            palette.muted().bg(palette.surface_bg),
        ));
    }

    let left_w: usize = left_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let right_w: usize = right_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let total_w = area.width as usize;

    let mut spans = left_spans;
    if total_w > left_w + right_w {
        spans.push(Span::styled(
            " ".repeat(total_w - left_w - right_w),
            palette.header_bar(),
        ));
        spans.extend(right_spans);
    } else if total_w > left_w {
        spans.push(Span::styled(
            " ".repeat(total_w - left_w),
            palette.header_bar(),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(palette.header_bar()),
        area,
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryRenderKey {
    revision: u64,
    width: usize,
    theme: ThemeKind,
    tool_density: ToolDensity,
    thinking_visibility: ThinkingVisibility,
    spinner_frame: Option<&'static str>,
}

struct CachedEntryLines {
    key: EntryRenderKey,
    lines: Vec<RenderedTranscriptLine>,
}

/// Per-entry rendered line cache avoiding full-transcript Markdown/diff reparsing on every tick.
#[derive(Default)]
pub(crate) struct TranscriptRenderCache {
    entries: Vec<CachedEntryLines>,
}

struct RenderedTranscriptLine {
    line: Line<'static>,
    /// If `Some(entry_idx)`, clicking this rendered row toggles fold on that transcript entry.
    fold_entry: Option<usize>,
}

#[derive(Clone, Copy)]
struct RenderEntryOptions {
    tool_density: ToolDensity,
    thinking_visibility: ThinkingVisibility,
    tick: u64,
}

fn render_transcript_pager(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    palette: &GrokPalette,
) {
    state.viewport_height = area.height as usize;

    if state.transcript.is_empty() {
        state.render_cache.entries.clear();
        state.total_rendered_lines = 0;
        state.scroll_offset_from_bottom = 0;
        render_welcome_banner(frame, area, state, palette);
        return;
    }

    let has_scrollbar = area.width >= 30;
    let content_area = if has_scrollbar {
        Rect::new(area.x, area.y, area.width.saturating_sub(1), area.height)
    } else {
        area
    };
    let text_width = (content_area.width as usize).saturating_sub(2).max(12);
    let opts = RenderEntryOptions {
        tool_density: state.tool_density,
        thinking_visibility: state.thinking_visibility,
        tick: state.tick,
    };

    let entry_count = state.transcript.entries().len();
    state.render_cache.entries.truncate(entry_count);

    let mut total_lines = 0usize;
    for idx in 0..entry_count {
        let entry = &state.transcript.entries()[idx];
        let revision = state.transcript.entry_revision(idx);
        let spinner_frame = match entry {
            TranscriptEntry::Assistant(a) if a.streaming => Some(palette.spinner_frame(opts.tick)),
            TranscriptEntry::Tool(c)
                if matches!(c.status, ToolStatus::Preparing | ToolStatus::Running) =>
            {
                Some(palette.spinner_frame(opts.tick))
            },
            _ => None,
        };
        let key = EntryRenderKey {
            revision,
            width: text_width,
            theme: state.theme,
            tool_density: opts.tool_density,
            thinking_visibility: opts.thinking_visibility,
            spinner_frame,
        };
        let needs_rebuild = state
            .render_cache
            .entries
            .get(idx)
            .is_none_or(|cached| cached.key != key);
        if needs_rebuild {
            let mut lines = Vec::new();
            render_transcript_entry(idx, entry, text_width, opts, palette, &mut lines);
            if idx < state.render_cache.entries.len() {
                state.render_cache.entries[idx] = CachedEntryLines { key, lines };
            } else {
                state
                    .render_cache
                    .entries
                    .push(CachedEntryLines { key, lines });
            }
        }
        if total_lines > 0 {
            total_lines += 1;
        }
        total_lines += state.render_cache.entries[idx].lines.len();
    }

    state.total_rendered_lines = total_lines;
    let viewport_h = content_area.height as usize;
    let max_scroll = total_lines.saturating_sub(viewport_h);
    if state.scroll_offset_from_bottom > max_scroll {
        state.scroll_offset_from_bottom = max_scroll;
    }

    let top_line = max_scroll.saturating_sub(state.scroll_offset_from_bottom);
    let end_line = (top_line + viewport_h).min(total_lines);

    let mut visible_lines: Vec<Line<'static>> =
        Vec::with_capacity(end_line.saturating_sub(top_line));
    let mut cursor = 0usize;
    for cached in &state.render_cache.entries {
        if cursor >= end_line {
            break;
        }
        if cursor > 0 {
            if cursor >= top_line {
                visible_lines.push(Line::default());
            }
            cursor += 1;
            if cursor >= end_line {
                break;
            }
        }
        let entry_end = cursor + cached.lines.len();
        if entry_end > top_line {
            let slice_start = top_line.saturating_sub(cursor);
            let slice_end = end_line.min(entry_end) - cursor;
            for (rel_idx, item) in cached.lines[slice_start..slice_end].iter().enumerate() {
                let row_offset = cursor + slice_start + rel_idx - top_line;
                visible_lines.push(item.line.clone());
                if let Some(entry_index) = item.fold_entry {
                    state.hit_regions.fold_targets.push(FoldHitRegion {
                        rect: Rect::new(
                            content_area.x,
                            content_area.y + row_offset as u16,
                            content_area.width,
                            1,
                        ),
                        entry_index,
                    });
                }
            }
        }
        cursor = entry_end;
    }

    frame.render_widget(Paragraph::new(visible_lines), content_area);

    // Subtle right-edge scrollbar when content exceeds viewport.
    if has_scrollbar && total_lines > viewport_h {
        let scrollbar_area = Rect::new(
            area.x + area.width.saturating_sub(1),
            area.y,
            1,
            area.height,
        );
        let mut sb_state = ScrollbarState::new(max_scroll + 1).position(top_line);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(palette.subtle())
            .thumb_style(palette.accent());
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut sb_state);
    }

    // Floating clickable "Jump to latest" pill when user scrolled up.
    if state.is_scrolled_up() && content_area.width >= 24 && content_area.height >= 3 {
        let label = format!(" ↓ Jump to latest ({}) ", state.scroll_offset_from_bottom);
        let pill_w = (display_width(&label) as u16).min(content_area.width.saturating_sub(2));
        let pill_x = content_area.x + content_area.width.saturating_sub(pill_w + 2);
        let pill_y = content_area.y + content_area.height.saturating_sub(1);
        let pill_rect = Rect::new(pill_x, pill_y, pill_w, 1);
        state.hit_regions.jump_to_latest_pill = Some(pill_rect);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(label, palette.pill_accent()))),
            pill_rect,
        );
    }
}

fn render_welcome_banner(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &GrokPalette,
) {
    let width = (area.width as usize).saturating_sub(4);
    let version = env!("ASTRCODE_VERSION_DISPLAY");
    let model = if state.model_name.is_empty() {
        "auto"
    } else {
        state.model_name.as_str()
    };
    let branch_info = state
        .git_branch
        .as_deref()
        .map(|b| format!(" · ⎇ {b}"))
        .unwrap_or_default();

    let lines = vec![
        Line::from(vec![
            Span::styled(format!("  {BRAND_EMBLEM} "), palette.accent_bold()),
            Span::styled("astrcode", palette.primary().add_modifier(Modifier::BOLD)),
            Span::styled(format!("  v{version}"), palette.muted()),
        ]),
        Line::from(Span::styled(
            format!(
                "  {}",
                truncate_to_width(&format!("{}{}", state.working_dir, branch_info), width)
            ),
            palette.secondary(),
        )),
        Line::from(vec![
            Span::styled("  Model: ", palette.muted()),
            Span::styled(model.to_string(), palette.accent()),
            Span::styled("   Theme: ", palette.muted()),
            Span::styled(state.theme.label(), palette.secondary()),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled("  ", palette.muted()),
            Span::styled(" Ctrl+P ", palette.keycap()),
            Span::styled(" commands   ", palette.muted()),
            Span::styled(" Ctrl+R ", palette.keycap()),
            Span::styled(" resume   ", palette.muted()),
            Span::styled(" F2 ", palette.keycap()),
            Span::styled(" view   ", palette.muted()),
            Span::styled(" @file ", palette.keycap()),
            Span::styled(" mention   ", palette.muted()),
            Span::styled(" ? ", palette.keycap()),
            Span::styled(" shortcuts", palette.muted()),
        ]),
    ];

    let top_pad = area.height.saturating_sub(lines.len() as u16) / 3;
    let banner_area = Rect::new(
        area.x,
        area.y + top_pad,
        area.width,
        area.height.saturating_sub(top_pad),
    );
    frame.render_widget(Paragraph::new(lines), banner_area);
}

fn render_transcript_entry(
    entry_idx: usize,
    entry: &TranscriptEntry,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
    out: &mut Vec<RenderedTranscriptLine>,
) {
    match entry {
        TranscriptEntry::User { text, attachments } => {
            let mut header = vec![
                Span::styled(" ┃ ", Style::default().fg(palette.user_tint)),
                Span::styled(
                    "You",
                    Style::default()
                        .fg(palette.user_tint)
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            for att in attachments {
                header.push(Span::styled(format!("  ▣ {att}"), palette.muted()));
            }
            out.push(RenderedTranscriptLine {
                line: Line::from(header),
                fold_entry: None,
            });
            for line in wrap_plain_text(
                text,
                width,
                palette.primary(),
                vec![Span::styled(" ┃ ", Style::default().fg(palette.user_tint))],
                vec![Span::styled(" ┃ ", Style::default().fg(palette.user_tint))],
            ) {
                out.push(RenderedTranscriptLine {
                    line,
                    fold_entry: None,
                });
            }
        },
        TranscriptEntry::Assistant(assistant) => {
            render_assistant_entry(entry_idx, assistant, width, opts, palette, out);
        },
        TranscriptEntry::Tool(card) => {
            render_tool_card(entry_idx, card, width, opts, palette, out);
        },
        TranscriptEntry::Notice { title, body, tone } => {
            let (icon, style) = match tone {
                NoticeTone::Info => ("ℹ", palette.accent()),
                NoticeTone::Success => ("✓", palette.success()),
                NoticeTone::Warning => ("⚠", palette.warning()),
                NoticeTone::Error => ("✗", palette.error()),
            };
            out.push(RenderedTranscriptLine {
                line: Line::from(vec![Span::styled(
                    format!(" {icon} {title}"),
                    style.add_modifier(Modifier::BOLD),
                )]),
                fold_entry: None,
            });
            for line in wrap_plain_text(
                body,
                width,
                if *tone == NoticeTone::Error {
                    palette.error()
                } else {
                    palette.secondary()
                },
                vec![Span::styled("   ", palette.muted())],
                vec![Span::styled("   ", palette.muted())],
            ) {
                out.push(RenderedTranscriptLine {
                    line,
                    fold_entry: None,
                });
            }
        },
    }
}

fn render_assistant_entry(
    entry_idx: usize,
    entry: &AssistantEntry,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
    out: &mut Vec<RenderedTranscriptLine>,
) {
    let mut header = vec![
        Span::styled(format!(" {BRAND_EMBLEM} "), palette.accent_bold()),
        Span::styled("Astrcode", palette.primary().add_modifier(Modifier::BOLD)),
    ];
    if entry.streaming {
        header.push(Span::styled(
            format!("  {} streaming", palette.spinner_frame(opts.tick)),
            palette.warning(),
        ));
    }
    out.push(RenderedTranscriptLine {
        line: Line::from(header),
        fold_entry: None,
    });

    // Collapsible Thinking / Reasoning block.
    if !entry.reasoning.trim().is_empty() && opts.thinking_visibility != ThinkingVisibility::Hidden
    {
        let expanded = entry.is_reasoning_expanded(opts.thinking_visibility);
        let arrow = if expanded { "▾" } else { "▸" };
        let preview = if expanded {
            String::new()
        } else {
            let first = entry.reasoning.lines().next().unwrap_or("").trim();
            format!(" · {}", truncate_to_width(first, width.saturating_sub(24)))
        };
        out.push(RenderedTranscriptLine {
            line: Line::from(vec![
                Span::styled(
                    format!("   {arrow} Thinking"),
                    palette.thinking().add_modifier(Modifier::BOLD),
                ),
                Span::styled(preview, palette.muted()),
            ]),
            fold_entry: Some(entry_idx),
        });

        if expanded {
            let reasoning_style = palette.muted().add_modifier(Modifier::ITALIC);
            for line in wrap_plain_text(
                &entry.reasoning,
                width.saturating_sub(4),
                reasoning_style,
                vec![Span::styled("   │ ", palette.thinking())],
                vec![Span::styled("   │ ", palette.thinking())],
            ) {
                out.push(RenderedTranscriptLine {
                    line,
                    fold_entry: None,
                });
            }
        }
    }

    // Markdown body.
    if !entry.text.trim().is_empty() {
        let md_lines = render_markdown(
            &entry.text,
            width.saturating_sub(3),
            palette,
            palette.primary(),
        );
        for mut line in md_lines {
            line.spans.insert(0, Span::styled("   ", palette.primary()));
            out.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
    }
}

fn render_tool_card(
    entry_idx: usize,
    card: &ToolCardState,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
    out: &mut Vec<RenderedTranscriptLine>,
) {
    let expanded = card.is_expanded(opts.tool_density);
    let arrow = if expanded { "▾" } else { "▸" };

    let (status_glyph, status_style) = match card.status {
        ToolStatus::Preparing | ToolStatus::Running => {
            (palette.spinner_frame(opts.tick), palette.warning())
        },
        ToolStatus::PendingApproval => ("⚠", palette.warning()),
        ToolStatus::Completed => ("✓", palette.success()),
        ToolStatus::Failed => ("✗", palette.error()),
        ToolStatus::Cancelled => ("○", palette.muted()),
    };

    let mut header_spans = vec![
        Span::styled(format!("  {arrow} "), palette.subtle()),
        Span::styled(format!("{status_glyph} "), status_style),
        Span::styled(
            card.display_name.clone(),
            palette.primary().add_modifier(Modifier::BOLD),
        ),
    ];

    if !card.summary.is_empty() {
        let summary_budget = width.saturating_sub(28);
        header_spans.push(Span::styled(
            format!("  {}", truncate_to_width(&card.summary, summary_budget)),
            palette.secondary(),
        ));
    }

    if let Some(diff) = &card.diff {
        header_spans.push(Span::styled(
            format!("  +{}", diff.insertions),
            palette.success(),
        ));
        header_spans.push(Span::styled(
            format!(" -{}", diff.deletions),
            palette.error(),
        ));
    }

    if let Some(ms) = card.duration_ms {
        header_spans.push(Span::styled(
            format!("  {}", format_duration(ms)),
            palette.subtle(),
        ));
    }

    // Header row is clickable to fold/unfold the card!
    out.push(RenderedTranscriptLine {
        line: Line::from(header_spans),
        fold_entry: Some(entry_idx),
    });

    if !expanded {
        return;
    }

    let inner_width = width.saturating_sub(6).max(10);
    let rail = Span::styled("    │ ", palette.subtle());

    // Nested child-agent progress steps.
    for step in &card.child_steps {
        let (icon, style) = if step.failed {
            ("✗", palette.error())
        } else {
            ("✓", palette.success())
        };
        let text = truncate_to_width(
            &format!("{}: {}", step.tool_name, step.summary),
            inner_width.saturating_sub(4),
        );
        out.push(RenderedTranscriptLine {
            line: Line::from(vec![
                rail.clone(),
                Span::styled(format!("{icon} "), style),
                Span::styled(text, palette.secondary()),
            ]),
            fold_entry: None,
        });
    }

    // Inline plan preview (upsertSessionPlan).
    if let Some(plan) = &card.plan_content {
        for mut line in render_markdown(plan, inner_width, palette, palette.secondary()) {
            line.spans.insert(0, rail.clone());
            out.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
    }

    // Unified diff block (Write / Edit / Patch).
    if let Some(diff) = &card.diff {
        let diff_limit = if card.expanded == Some(true) {
            None
        } else {
            Some(14)
        };
        for mut line in render_diff_lines(&diff.text, inner_width, palette, diff_limit) {
            line.spans.insert(0, rail.clone());
            out.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
    }

    // Error details (shown even when a diff is also present).
    if let Some(err) = &card.error {
        for line in wrap_plain_text(
            err,
            inner_width,
            palette.error(),
            vec![rail.clone()],
            vec![rail.clone()],
        ) {
            out.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
        return;
    }

    if card.diff.is_some() {
        return;
    }

    // Streaming or settled output tail.
    let body = if !card.final_content.trim().is_empty() {
        card.final_content.as_str()
    } else {
        card.live_output.as_str()
    };
    if !body.trim().is_empty() {
        let preview_limit = if card.expanded == Some(true) { 40 } else { 8 };
        let body_lines: Vec<&str> = body.lines().collect();
        let shown = body_lines.len().min(preview_limit);
        for raw in body_lines.iter().take(shown) {
            let clipped = truncate_to_width(raw, inner_width);
            out.push(RenderedTranscriptLine {
                line: Line::from(vec![
                    rail.clone(),
                    Span::styled(clipped, palette.code_block_line()),
                ]),
                fold_entry: None,
            });
        }
        if body_lines.len() > shown {
            out.push(RenderedTranscriptLine {
                line: Line::from(vec![
                    rail,
                    Span::styled(
                        format!(
                            "… {} more lines (click header to expand)",
                            body_lines.len() - shown
                        ),
                        palette.muted(),
                    ),
                ]),
                fold_entry: None,
            });
        }
    }
}

fn render_attachments_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &mut AppState,
    palette: &GrokPalette,
) {
    let mut spans = vec![Span::styled(" ", palette.muted())];
    let mut cursor_x = area.x + 1;

    for (idx, att) in state.composer.attachments().iter().enumerate() {
        let name = if att.filename.is_empty() {
            format!("Image {}", idx + 1)
        } else {
            truncate_to_width(&att.filename, 24)
        };
        let chip = format!(" ▣ {name} × ");
        let chip_w = display_width(&chip) as u16;
        if cursor_x + chip_w <= area.x + area.width {
            state
                .hit_regions
                .attachment_chips
                .push((Rect::new(cursor_x, area.y, chip_w, 1), idx));
            spans.push(Span::styled(chip, palette.keycap()));
            spans.push(Span::styled(" ", palette.muted()));
            cursor_x += chip_w + 1;
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_composer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &GrokPalette,
    layout: &crate::tui::composer::ComposerVisualLayout,
    visible_rows: usize,
) {
    let mode = state.composer_visual_mode();
    let border_style = palette.composer_border_style(mode);
    let title = if state.is_streaming {
        " › Inject follow-up · Esc abort "
    } else if state.slash_open {
        " / Command "
    } else {
        " › Prompt "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(Span::styled(title, border_style));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height == 0 {
        return;
    }

    let is_placeholder = state.composer.text().is_empty();
    let scroll_row = layout
        .cursor_row
        .saturating_sub(visible_rows.saturating_sub(1));

    let lines: Vec<Line<'static>> = if is_placeholder {
        let placeholder = if state.is_streaming {
            "Type to steer the running turn, or press Esc to stop…"
        } else {
            "Ask astrcode to inspect, edit, or run tests… (/ commands, @ files)"
        };
        vec![Line::from(vec![
            Span::styled(" › ", palette.accent_bold()),
            Span::styled(
                truncate_to_width(placeholder, (inner.width as usize).saturating_sub(4)),
                palette.muted(),
            ),
        ])]
    } else {
        layout
            .lines
            .iter()
            .enumerate()
            .skip(scroll_row)
            .take(visible_rows)
            .map(|(row_idx, row_text)| {
                let prefix = if row_idx == 0 { " › " } else { "   " };
                Line::from(vec![
                    Span::styled(prefix, palette.accent_bold()),
                    Span::styled(row_text.clone(), palette.primary()),
                ])
            })
            .collect()
    };

    frame.render_widget(Paragraph::new(lines), inner);

    // Show hardware terminal cursor inside composer when no modal captures focus.
    if state.modal.is_none() {
        let rel_row = layout.cursor_row.saturating_sub(scroll_row) as u16;
        let cursor_x =
            (inner.x + 3 + layout.cursor_col as u16).min(inner.x + inner.width.saturating_sub(1));
        let cursor_y = (inner.y + rel_row).min(inner.y + inner.height.saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
    }
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &GrokPalette) {
    // Ephemeral toast overrides the left status slot cleanly for 3 seconds.
    let left_spans = if let Some(toast) = &state.toast {
        let (icon, style) = match toast.tone {
            NoticeTone::Info => ("●", palette.accent().bg(palette.surface_bg)),
            NoticeTone::Success => ("✓", palette.success().bg(palette.surface_bg)),
            NoticeTone::Warning => ("⚠", palette.warning().bg(palette.surface_bg)),
            NoticeTone::Error => ("✗", palette.error().bg(palette.surface_bg)),
        };
        vec![
            Span::styled(format!(" {icon} "), style),
            Span::styled(
                truncate_to_width(&toast.text, (area.width as usize).saturating_sub(28)),
                style,
            ),
        ]
    } else {
        let mut spans = Vec::new();
        if state.is_streaming {
            spans.push(Span::styled(
                format!(" {} ", palette.spinner_frame(state.tick)),
                palette.warning().bg(palette.surface_bg),
            ));
        } else {
            spans.push(Span::styled(
                " ● ",
                palette.success().bg(palette.surface_bg),
            ));
        }
        spans.push(Span::styled(
            state.status_text.clone(),
            palette.secondary().bg(palette.surface_bg),
        ));

        let active_tools = state.transcript.active_tool_count();
        if active_tools > 0 {
            spans.push(Span::styled(
                format!(" · {active_tools} running"),
                palette.warning().bg(palette.surface_bg),
            ));
        }

        spans
    };

    let right_spans = vec![
        Span::styled("Ctrl+P", palette.accent().bg(palette.surface_bg)),
        Span::styled(" palette · ", palette.muted().bg(palette.surface_bg)),
        Span::styled("Ctrl+O", palette.accent().bg(palette.surface_bg)),
        Span::styled(" tool · ", palette.muted().bg(palette.surface_bg)),
        Span::styled("F2", palette.accent().bg(palette.surface_bg)),
        Span::styled(" view · ", palette.muted().bg(palette.surface_bg)),
        Span::styled("?", palette.accent().bg(palette.surface_bg)),
        Span::styled(" help ", palette.muted().bg(palette.surface_bg)),
    ];

    let left_w: usize = left_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let right_w: usize = right_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let total_w = area.width as usize;

    let mut spans = left_spans;
    if total_w > left_w + right_w {
        spans.push(Span::styled(
            " ".repeat(total_w - left_w - right_w),
            palette.footer_bar(),
        ));
        spans.extend(right_spans);
    } else if total_w > left_w {
        spans.push(Span::styled(
            " ".repeat(total_w - left_w),
            palette.footer_bar(),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(palette.footer_bar()),
        area,
    );
}
