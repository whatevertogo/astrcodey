//! Grok-inspired full-screen TUI frame renderer.
//!
//! Layout hierarchy (explicit named slots, zero fragile conditional indexing):
//! 1. Top Header Bar (1 row): Braille brand + workspace + git branch + model + context meter
//! 2. Scrollable Transcript Pager (fill): Welcome banner or rich structured cards + scrollbar
//! 3. Optional Attachment Bar (0 or 1 row): clickable image attachment chips
//! 4. Mode-accented Rounded Composer (`3..=8` rows): auto-sizing 1..=6 lines + hardware cursor
//! 5. Bottom Footer Bar (1 row): live status + extension items + keycap hints / toast
//! 6. Floating overlays: `↓ Jump to latest` pill, `/` & `@` inline popups, centered modals

use std::borrow::Cow;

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
        display_width, render_diff_lines, render_markdown, render_markdown_incremental,
        truncate_to_width, wrap_plain_text,
    },
    overlays::{render_active_modal, render_composer_popup},
    state::{AppState, FoldHitRegion, format_tokens},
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
    state.hit_regions.jump_to_latest_pill = None;
    state.hit_regions.fold_targets.clear();
    state.hit_regions.attachment_chips.clear();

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
    has_spinner: bool,
}

impl EntryRenderKey {
    fn layout_matches(&self, other: &Self) -> bool {
        self.width == other.width
            && self.theme == other.theme
            && self.tool_density == other.tool_density
            && self.thinking_visibility == other.thinking_visibility
            && self.has_spinner == other.has_spinner
    }
}

#[derive(Clone, Copy)]
enum SpinnerSlot {
    AssistantHeader { span_idx: usize },
    ToolHeader { span_idx: usize },
}

struct CachedAssistantStream {
    message_id: String,
    prefix_lines_len: usize,
    reasoning_len: usize,
    reasoning_revision: u64,
    reasoning_expanded: bool,
    text_replace_epoch: u64,
    committed_text_bytes: usize,
    committed_md_lines_len: usize,
    committed_has_non_blank_line: bool,
}

struct CachedEntryLines {
    key: EntryRenderKey,
    lines: Vec<RenderedTranscriptLine>,
    spinner_slot: Option<SpinnerSlot>,
    rendered_spinner_idx: Option<usize>,
    assistant_stream: Option<CachedAssistantStream>,
}

impl CachedEntryLines {
    fn patch_spinner(&mut self, tick: u64, palette: &GrokPalette) {
        let Some(slot) = self.spinner_slot else {
            return;
        };
        let spinner_idx = palette.spinner_index(tick);
        if self.rendered_spinner_idx == Some(spinner_idx) {
            return;
        }
        let (span_idx, label) = match slot {
            SpinnerSlot::AssistantHeader { span_idx } => {
                (span_idx, palette.assistant_streaming_label(tick))
            },
            SpinnerSlot::ToolHeader { span_idx } => (span_idx, palette.tool_spinner_label(tick)),
        };
        if let Some(first_row) = self.lines.first_mut()
            && let Some(span) = first_row.line.spans.get_mut(span_idx)
        {
            span.content = Cow::Borrowed(label);
            self.rendered_spinner_idx = Some(spinner_idx);
        }
    }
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
        let has_spinner = match entry {
            TranscriptEntry::Assistant(a) => a.streaming,
            TranscriptEntry::Tool(c) => {
                matches!(c.status, ToolStatus::Preparing | ToolStatus::Running)
            },
            _ => false,
        };
        let key = EntryRenderKey {
            revision,
            width: text_width,
            theme: state.theme,
            tool_density: opts.tool_density,
            thinking_visibility: opts.thinking_visibility,
            has_spinner,
        };
        if let Some(cached) = state.render_cache.entries.get_mut(idx) {
            if cached.key == key {
                cached.patch_spinner(opts.tick, palette);
            } else if !try_update_assistant_incremental(
                cached, &key, entry, text_width, opts, palette,
            ) {
                let mut lines = Vec::new();
                let (spinner_slot, assistant_stream) =
                    render_transcript_entry(idx, entry, text_width, opts, palette, &mut lines);
                *cached = CachedEntryLines {
                    key,
                    lines,
                    spinner_slot,
                    rendered_spinner_idx: spinner_slot.map(|_| palette.spinner_index(opts.tick)),
                    assistant_stream,
                };
            }
        } else {
            let mut lines = Vec::new();
            let (spinner_slot, assistant_stream) =
                render_transcript_entry(idx, entry, text_width, opts, palette, &mut lines);
            state.render_cache.entries.push(CachedEntryLines {
                key,
                lines,
                spinner_slot,
                rendered_spinner_idx: spinner_slot.map(|_| palette.spinner_index(opts.tick)),
                assistant_stream,
            });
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

    let mut visible_lines: Vec<Line<'_>> = Vec::with_capacity(end_line.saturating_sub(top_line));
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
                let borrowed_spans: Vec<Span<'_>> = item
                    .line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect();
                visible_lines.push(Line::from(borrowed_spans).style(item.line.style));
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

fn try_update_assistant_incremental(
    cached: &mut CachedEntryLines,
    key: &EntryRenderKey,
    entry: &TranscriptEntry,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
) -> bool {
    let TranscriptEntry::Assistant(assistant) = entry else {
        return false;
    };
    if !cached.key.layout_matches(key) {
        return false;
    }
    let Some(stream) = cached.assistant_stream.as_mut() else {
        return false;
    };
    if assistant.message_id != stream.message_id
        || assistant.text_replace_epoch != stream.text_replace_epoch
        || assistant.reasoning_revision != stream.reasoning_revision
        || assistant.reasoning.len() != stream.reasoning_len
        || assistant.is_reasoning_expanded(opts.thinking_visibility) != stream.reasoning_expanded
        || assistant.text.len() < stream.committed_text_bytes
        || !assistant.text.is_char_boundary(stream.committed_text_bytes)
    {
        return false;
    }

    cached
        .lines
        .truncate(stream.prefix_lines_len + stream.committed_md_lines_len);
    if !assistant.text.trim().is_empty() {
        let chunk = render_markdown_incremental(
            &assistant.text,
            stream.committed_text_bytes,
            stream.committed_has_non_blank_line,
            width.saturating_sub(3),
            palette,
            palette.primary(),
        );
        if chunk.committed_end_byte > stream.committed_text_bytes {
            stream.committed_text_bytes = chunk.committed_end_byte;
            stream.committed_md_lines_len += chunk.committed_line_count;
            stream.committed_has_non_blank_line = chunk.committed_has_non_blank_line;
        }
        for mut line in chunk.lines {
            line.spans.insert(0, Span::styled("   ", palette.primary()));
            cached.lines.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
    }
    cached.key.revision = key.revision;
    cached.patch_spinner(opts.tick, palette);
    true
}

fn render_transcript_entry(
    entry_idx: usize,
    entry: &TranscriptEntry,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
    out: &mut Vec<RenderedTranscriptLine>,
) -> (Option<SpinnerSlot>, Option<CachedAssistantStream>) {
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
            (None, None)
        },
        TranscriptEntry::Assistant(assistant) => {
            render_assistant_entry(entry_idx, assistant, width, opts, palette, out)
        },
        TranscriptEntry::Tool(card) => {
            let slot = render_tool_card(entry_idx, card, width, opts, palette, out);
            (slot, None)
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
            (None, None)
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
) -> (Option<SpinnerSlot>, Option<CachedAssistantStream>) {
    let mut header = vec![
        Span::styled(format!(" {BRAND_EMBLEM} "), palette.accent_bold()),
        Span::styled("Astrcode", palette.primary().add_modifier(Modifier::BOLD)),
    ];
    let spinner_slot = if entry.streaming {
        let span_idx = header.len();
        header.push(Span::styled(
            palette.assistant_streaming_label(opts.tick),
            palette.warning(),
        ));
        Some(SpinnerSlot::AssistantHeader { span_idx })
    } else {
        None
    };
    out.push(RenderedTranscriptLine {
        line: Line::from(header),
        fold_entry: None,
    });

    // Collapsible Thinking / Reasoning block.
    let reasoning_expanded = entry.is_reasoning_expanded(opts.thinking_visibility);
    if !entry.reasoning.trim().is_empty() && opts.thinking_visibility != ThinkingVisibility::Hidden
    {
        let arrow = if reasoning_expanded { "▾" } else { "▸" };
        let preview = if reasoning_expanded {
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

        if reasoning_expanded {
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

    let prefix_lines_len = out.len();
    let mut committed_text_bytes = 0usize;
    let mut committed_md_lines_len = 0usize;
    let mut committed_has_non_blank_line = false;

    // Markdown body.
    if !entry.text.trim().is_empty() {
        let chunk = render_markdown_incremental(
            &entry.text,
            0,
            false,
            width.saturating_sub(3),
            palette,
            palette.primary(),
        );
        committed_text_bytes = chunk.committed_end_byte;
        committed_md_lines_len = chunk.committed_line_count;
        committed_has_non_blank_line = chunk.committed_has_non_blank_line;
        for mut line in chunk.lines {
            line.spans.insert(0, Span::styled("   ", palette.primary()));
            out.push(RenderedTranscriptLine {
                line,
                fold_entry: None,
            });
        }
    }

    let stream = entry.streaming.then(|| CachedAssistantStream {
        message_id: entry.message_id.clone(),
        prefix_lines_len,
        reasoning_len: entry.reasoning.len(),
        reasoning_revision: entry.reasoning_revision,
        reasoning_expanded,
        text_replace_epoch: entry.text_replace_epoch,
        committed_text_bytes,
        committed_md_lines_len,
        committed_has_non_blank_line,
    });
    (spinner_slot, stream)
}

fn render_tool_card(
    entry_idx: usize,
    card: &ToolCardState,
    width: usize,
    opts: RenderEntryOptions,
    palette: &GrokPalette,
    out: &mut Vec<RenderedTranscriptLine>,
) -> Option<SpinnerSlot> {
    let expanded = card.is_expanded(opts.tool_density);
    let arrow = if expanded { "▾" } else { "▸" };

    let (status_label, status_style, has_spinner) = match card.status {
        ToolStatus::Preparing | ToolStatus::Running => (
            palette.tool_spinner_label(opts.tick),
            palette.warning(),
            true,
        ),
        ToolStatus::PendingApproval => ("⚠ ", palette.warning(), false),
        ToolStatus::Completed => ("✓ ", palette.success(), false),
        ToolStatus::Failed => ("✗ ", palette.error(), false),
        ToolStatus::Cancelled => ("○ ", palette.muted(), false),
    };

    let mut header_spans = vec![
        Span::styled(format!("  {arrow} "), palette.subtle()),
        Span::styled(status_label, status_style),
        Span::styled(
            card.display_name.clone(),
            palette.primary().add_modifier(Modifier::BOLD),
        ),
    ];
    let spinner_slot = has_spinner.then_some(SpinnerSlot::ToolHeader { span_idx: 1 });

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
        return spinner_slot;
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
        return spinner_slot;
    }

    if card.diff.is_some() {
        return spinner_slot;
    }

    // Streaming or settled output tail without materializing the full line vector.
    let body = if !card.final_content.trim().is_empty() {
        card.final_content.as_str()
    } else {
        card.live_output.as_str()
    };
    if !body.trim().is_empty() {
        let preview_limit = if card.expanded == Some(true) { 40 } else { 8 };
        let mut iter = body.lines();
        for raw in iter.by_ref().take(preview_limit) {
            let clipped = truncate_to_width(raw, inner_width);
            out.push(RenderedTranscriptLine {
                line: Line::from(vec![
                    rail.clone(),
                    Span::styled(clipped, palette.code_block_line()),
                ]),
                fold_entry: None,
            });
        }
        let remaining = iter.count();
        if remaining > 0 {
            out.push(RenderedTranscriptLine {
                line: Line::from(vec![
                    rail,
                    Span::styled(
                        format!("… {remaining} more lines (click header to expand)"),
                        palette.muted(),
                    ),
                ]),
                fold_entry: None,
            });
        }
    }
    spinner_slot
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

#[cfg(test)]
mod bench_tests {
    use std::{hint::black_box, time::Instant};

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::tui::transcript::DiffData;

    fn sample_markdown_20k() -> String {
        let mut md = String::with_capacity(22 * 1024);
        for sec in 0..24 {
            md.push_str(&format!("## Section {sec}: Streaming Architecture\n\n"));
            md.push_str(
                "Here is a realistic paragraph with **bold emphasis**, `inline_code()`, \
                 *italic prose*, ~~deprecated~~, and [documentation](https://example.com/docs) \
                 plus 中文宽字符对齐测试内容 that wraps across terminal columns.\n\n",
            );
            md.push_str("- First bullet item explaining `render_transcript_pager` behavior\n");
            md.push_str("- Second bullet item with **nested `code` inside bold**\n\n");
            md.push_str("> Blockquote noting invariants and exact frame-level semantics.\n\n");
            md.push_str("---\n\n");
            md.push_str("```rust\n");
            for line in 0..8 {
                md.push_str(&format!(
                    "// comment line {line}\nlet value_{line} = compute({sec}, {line});\n"
                ));
            }
            md.push_str("```\n\n");
            md.push_str("| Metric | Before | After |\n");
            md.push_str("| ------ | ------ | ----- |\n");
            md.push_str(&format!("| section_{sec} | 10.0 ms | 0.1 ms |\n\n"));
        }
        md
    }

    fn median_us(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    #[test]
    fn spinner_in_place_patch_and_incremental_streaming_match_cold_frames() {
        let mut live_state = AppState::new();
        live_state.is_streaming = true;
        live_state
            .transcript
            .push_user("Check diff".into(), Vec::new());
        {
            let card =
                live_state
                    .transcript
                    .ensure_tool_mut("c1", "workspace.read", "src/lib.rs".into());
            card.status = ToolStatus::Running;
        }

        let chunks = [
            "# Summary\n\nParagraph with **bold**",
            " and `code`.\n\n| A | B |\n",
            "| - | - |\n| 1 | 2 |\n",
            "\n```rust\nlet x = 1;\n```\n\nDone.",
        ];
        let mut live_term = Terminal::new(TestBackend::new(100, 32)).expect("live terminal");
        let mut cold_term = Terminal::new(TestBackend::new(100, 32)).expect("cold terminal");

        for (step, chunk) in chunks.iter().enumerate() {
            let assistant = live_state.transcript.ensure_assistant_mut("m1");
            assistant.text.push_str(chunk);

            // Render across two consecutive spinner ticks per chunk to exercise both
            // incremental markdown append AND in-place spinner patching.
            for sub in 0..2 {
                live_state.tick = (step * 2 + sub) as u64;
                live_term
                    .draw(|f| render_frame(f, &mut live_state))
                    .expect("live draw");

                let mut cold_state = AppState::new();
                cold_state.is_streaming = live_state.is_streaming;
                cold_state.tick = live_state.tick;
                cold_state
                    .transcript
                    .push_user("Check diff".into(), Vec::new());
                {
                    let card = cold_state.transcript.ensure_tool_mut(
                        "c1",
                        "workspace.read",
                        "src/lib.rs".into(),
                    );
                    card.status = ToolStatus::Running;
                }
                {
                    let assistant = cold_state.transcript.ensure_assistant_mut("m1");
                    assistant.text = live_state
                        .transcript
                        .last_assistant_text()
                        .unwrap_or("")
                        .to_string();
                }
                cold_term
                    .draw(|f| render_frame(f, &mut cold_state))
                    .expect("cold draw");

                assert_eq!(
                    live_term.backend().buffer(),
                    cold_term.backend().buffer(),
                    "frame diverged at step={step}, sub={sub}"
                );
            }
        }

        // Finalize assistant (removes spinner and replaces text cleanly).
        live_state.is_streaming = false;
        live_state
            .transcript
            .finalize_assistant("m1", "Replaced final text", None);
        live_term
            .draw(|f| render_frame(f, &mut live_state))
            .expect("final draw");
        assert!(
            live_state.render_cache.entries[2]
                .assistant_stream
                .is_none()
        );
        assert!(
            live_state.render_cache.entries[2]
                .lines
                .iter()
                .any(|row| row.line.to_string().contains("Replaced final text"))
        );
    }

    #[test]
    #[ignore = "release performance benchmark; run with --release -- --ignored --nocapture"]
    fn bench_tui_hot_paths() {
        let md_20k = sample_markdown_20k();
        let palette = ThemeKind::GrokNight.palette();

        // 1. Cold full markdown render of ~20 KiB rich markdown.
        {
            for _ in 0..3 {
                black_box(render_markdown(&md_20k, 96, &palette, palette.primary()));
            }
            let mut samples = Vec::with_capacity(15);
            for _ in 0..15 {
                let start = Instant::now();
                black_box(render_markdown(&md_20k, 96, &palette, palette.primary()));
                samples.push(start.elapsed().as_secs_f64() * 1e6);
            }
            println!(
                "BENCH tui/markdown_render_20k_cold: median={:.1} us",
                median_us(&mut samples)
            );
        }

        // 2. 100 spinner ticks (12.5 Hz = 8 s) while streaming 20 KiB assistant + 3 running tools.
        {
            let mut state = AppState::new();
            state.is_streaming = true;
            state
                .transcript
                .push_user("Investigate performance".into(), Vec::new());
            {
                let assistant = state.transcript.ensure_assistant_mut("msg-1");
                assistant.text = md_20k.clone();
                assistant.streaming = true;
            }
            for t in 0..3 {
                let card = state.transcript.ensure_tool_mut(
                    &format!("call-{t}"),
                    "workspace.read",
                    format!("crates/mod_{t}/src/lib.rs"),
                );
                card.status = ToolStatus::Running;
                card.diff = Some(DiffData {
                    text: "--- a/f.rs\n+++ b/f.rs\n@@ -1,4 +1,4 @@\n-old\n+new\n".repeat(40),
                    insertions: 40,
                    deletions: 40,
                });
            }
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
            // Prime cache once.
            terminal
                .draw(|frame| render_frame(frame, &mut state))
                .expect("prime");

            let mut samples = Vec::with_capacity(15);
            for _ in 0..15 {
                let start = Instant::now();
                for _ in 0..100 {
                    state.tick = state.tick.wrapping_add(1);
                    terminal
                        .draw(|frame| render_frame(frame, &mut state))
                        .expect("draw");
                }
                samples.push(start.elapsed().as_secs_f64() * 1e3);
            }
            println!(
                "BENCH tui/spinner_100_ticks_populated: median={:.2} ms",
                median_us(&mut samples)
            );
        }

        // 3. Streaming a 20 KiB assistant message in ~200 chunks, drawing each frame.
        {
            let chunks: Vec<&str> = {
                let mut out = Vec::new();
                let mut pos = 0;
                while pos < md_20k.len() {
                    let mut end = (pos + 100).min(md_20k.len());
                    while end < md_20k.len() && !md_20k.is_char_boundary(end) {
                        end += 1;
                    }
                    out.push(&md_20k[pos..end]);
                    pos = end;
                }
                out
            };
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
            let mut samples = Vec::with_capacity(7);
            for _ in 0..7 {
                let mut state = AppState::new();
                state.is_streaming = true;
                let start = Instant::now();
                for (i, chunk) in chunks.iter().enumerate() {
                    let assistant = state.transcript.ensure_assistant_mut("stream-1");
                    assistant.text.push_str(chunk);
                    state.tick = i as u64;
                    terminal
                        .draw(|frame| render_frame(frame, &mut state))
                        .expect("draw");
                }
                samples.push(start.elapsed().as_secs_f64() * 1e3);
            }
            println!(
                "BENCH tui/streaming_20k_in_200_chunks: median={:.2} ms",
                median_us(&mut samples)
            );
        }

        // 4. Expanded tool card preview over 10,000 lines of output.
        {
            let mut big_out = String::with_capacity(400 * 1024);
            for i in 0..10_000 {
                big_out.push_str(&format!("output line {i:05}: status ok payload text\n"));
            }
            let mut card =
                ToolCardState::new("c1".into(), "process.run".into(), "cargo test".into());
            card.status = ToolStatus::Completed;
            card.final_content = big_out;
            card.expanded = Some(true);
            let opts = RenderEntryOptions {
                tool_density: ToolDensity::Detailed,
                thinking_visibility: ThinkingVisibility::Collapsed,
                tick: 0,
            };
            let mut out = Vec::new();
            for _ in 0..3 {
                out.clear();
                render_tool_card(0, &card, 100, opts, &palette, &mut out);
                black_box(&out);
            }
            let mut samples = Vec::with_capacity(15);
            for _ in 0..15 {
                let start = Instant::now();
                out.clear();
                render_tool_card(0, &card, 100, opts, &palette, &mut out);
                black_box(&out);
                samples.push(start.elapsed().as_secs_f64() * 1e6);
            }
            println!(
                "BENCH tui/tool_card_preview_10k_lines: median={:.1} us",
                median_us(&mut samples)
            );
        }
    }
}
