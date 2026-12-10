//! Grok-style rounded modal overlays and composer-anchored inline popups.

use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap},
};

use crate::tui::{
    commands::filter_commands,
    markdown::{display_width, truncate_to_width, wrap_plain_text},
    state::{ActiveModal, AppState, ApprovalModal, ModelPickerState, ModelScope},
    theme::GrokPalette,
};

/// Renders any active centered modal overlay above the main layout.
pub(crate) fn render_active_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &GrokPalette,
) {
    let Some(modal) = &state.modal else {
        return;
    };

    match modal {
        ActiveModal::Approval(approval) => render_approval_modal(frame, area, approval, palette),
        ActiveModal::CommandPalette { query, selected } => {
            render_command_palette(frame, area, state, query, *selected, palette);
        },
        ActiveModal::SessionPicker {
            query,
            selected,
            show_all_projects,
        } => {
            render_session_picker(
                frame,
                area,
                state,
                query,
                *selected,
                *show_all_projects,
                palette,
            );
        },
        ActiveModal::ModelPicker(picker) => {
            render_model_picker(frame, area, state, picker, palette);
        },
        ActiveModal::Settings { selected } => {
            render_settings_modal(frame, area, state, *selected, palette);
        },
        ActiveModal::Help => render_help_modal(frame, area, palette),
    }
}

/// Renders composer-anchored `/` slash or `@file` mention popup right above `composer_area`.
pub(crate) fn render_composer_popup(
    frame: &mut Frame<'_>,
    bounds: Rect,
    composer_area: Rect,
    state: &AppState,
    palette: &GrokPalette,
) {
    if state.modal.is_some() || composer_area.y < 4 {
        return;
    }

    if state.slash_open {
        let items = filter_commands(state.slash_query(), &state.extension_commands);
        if items.is_empty() {
            return;
        }
        let max_visible = 8usize.min(composer_area.y.saturating_sub(3) as usize);
        if max_visible == 0 {
            return;
        }
        let selected = state.slash_selected.min(items.len().saturating_sub(1));
        let (start, end) = sliding_window(items.len(), selected, max_visible);
        let visible_rows = end - start;
        let popup_height = (visible_rows + 2) as u16;
        let popup_width = composer_area.width.min(76).min(bounds.width);
        let popup_rect = Rect::new(
            composer_area.x,
            composer_area.y.saturating_sub(popup_height),
            popup_width,
            popup_height,
        );

        frame.render_widget(Clear, popup_rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(palette.thinking())
            .style(palette.modal_surface())
            .title(Span::styled(
                format!(" Commands ({}) · Tab complete · Enter run ", items.len()),
                palette.accent_bold(),
            ));
        let inner = block.inner(popup_rect);
        frame.render_widget(block, popup_rect);

        let desc_budget = (inner.width as usize).saturating_sub(24);
        let mut lines = Vec::with_capacity(visible_rows);
        for (offset, cmd) in items[start..end].iter().enumerate() {
            let abs = start + offset;
            let is_sel = abs == selected;
            let marker = if is_sel { "▸ " } else { "  " };
            let name_col = format!("/{:<15}", truncate_to_width(&cmd.name, 15));
            let desc = truncate_to_width(&cmd.description, desc_budget);
            let pad = (inner.width as usize)
                .saturating_sub(2 + display_width(&name_col) + 1 + display_width(&desc));
            if is_sel {
                lines.push(Line::from(vec![Span::styled(
                    format!("{marker}{name_col} {desc}{}", " ".repeat(pad)),
                    palette.selected_row(),
                )]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(marker, palette.muted()),
                    Span::styled(name_col, palette.accent()),
                    Span::styled(format!(" {desc}"), palette.secondary()),
                ]));
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    if let Some(mention) = state.composer.active_mention() {
        let matches = state.composer.matching_mentions(&mention.query);
        if matches.is_empty() {
            return;
        }
        let max_visible = matches
            .len()
            .min(composer_area.y.saturating_sub(3) as usize);
        if max_visible == 0 {
            return;
        }
        let selected = state.composer.mention_selected.min(matches.len() - 1);
        let popup_height = (max_visible + 2) as u16;
        let popup_width = composer_area.width.min(68).min(bounds.width);
        let popup_rect = Rect::new(
            composer_area.x,
            composer_area.y.saturating_sub(popup_height),
            popup_width,
            popup_height,
        );

        frame.render_widget(Clear, popup_rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(palette.accent())
            .style(palette.modal_surface())
            .title(Span::styled(
                format!(
                    " @files · query: {} ",
                    if mention.query.is_empty() {
                        "*"
                    } else {
                        &mention.query
                    }
                ),
                palette.accent_bold(),
            ));
        let inner = block.inner(popup_rect);
        frame.render_widget(block, popup_rect);

        let lines: Vec<Line<'static>> = matches
            .iter()
            .take(max_visible)
            .enumerate()
            .map(|(i, path)| {
                let is_sel = i == selected;
                let clipped = truncate_to_width(path, (inner.width as usize).saturating_sub(4));
                if is_sel {
                    let pad = (inner.width as usize).saturating_sub(2 + display_width(&clipped));
                    Line::from(Span::styled(
                        format!("▸ {clipped}{}", " ".repeat(pad)),
                        palette.selected_row(),
                    ))
                } else {
                    Line::from(vec![
                        Span::styled("  ", palette.muted()),
                        Span::styled(clipped, palette.primary()),
                    ])
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn render_modal_frame(
    frame: &mut Frame<'_>,
    area: Rect,
    width: u16,
    height: u16,
    border_style: ratatui::style::Style,
    title: Span<'_>,
    palette: &GrokPalette,
) -> Rect {
    let rect = centered_rect(area, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .style(palette.modal_surface())
        .padding(Padding::horizontal(1))
        .title(title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    inner
}

fn render_approval_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    approval: &ApprovalModal,
    palette: &GrokPalette,
) {
    let inner = render_modal_frame(
        frame,
        area,
        76,
        18,
        palette.warning(),
        Span::styled(
            format!(" ⚠ Tool Approval Required · {} ", approval.tool_name),
            palette.warning().add_modifier(Modifier::BOLD),
        ),
        palette,
    );

    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.extend(wrap_plain_text(
        &approval.prompt,
        width,
        palette.primary().add_modifier(Modifier::BOLD),
        Vec::new(),
        Vec::new(),
    ));

    if let Some(rule) = &approval.rule_key {
        lines.push(Line::from(vec![
            Span::styled("Rule: ", palette.muted()),
            Span::styled(
                truncate_to_width(rule, width.saturating_sub(6)),
                palette.accent(),
            ),
        ]));
    }

    if !approval.arguments_preview.trim().is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Arguments:", palette.muted())));
        for raw in approval.arguments_preview.lines().take(5) {
            let clipped = truncate_to_width(raw, width.saturating_sub(2));
            lines.push(Line::from(Span::styled(
                format!(" {clipped}"),
                palette.code_block_line(),
            )));
        }
    }

    lines.push(Line::default());
    let choices = [
        ("y", "Allow once"),
        ("a", "Always allow"),
        ("n", "Deny once"),
        ("d", "Always deny"),
    ];
    for (idx, (key, label)) in choices.iter().enumerate() {
        let is_sel = idx == approval.selected;
        let marker = if is_sel { "▸" } else { " " };
        let style = if is_sel {
            palette.selected_row()
        } else if idx < 2 {
            palette.success()
        } else {
            palette.error()
        };
        lines.push(Line::from(vec![Span::styled(
            format!(" {marker} [{key}] {label} "),
            style,
        )]));
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "↑↓ select · Enter confirm · y/a/n/d instant · Esc deny",
        palette.muted(),
    )));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

struct PickerModalSpec<'a> {
    width: u16,
    height: u16,
    title: String,
    prompt_label: (&'a str, ratatui::style::Style),
    placeholder: (&'a str, ratatui::style::Style),
    empty_label: &'a str,
    footer: &'a str,
    query: &'a str,
    selected: usize,
}

fn render_picker_modal<T>(
    frame: &mut Frame<'_>,
    area: Rect,
    spec: PickerModalSpec<'_>,
    items: &[T],
    palette: &GrokPalette,
    render_row: impl Fn(&T, bool, usize) -> Line<'static>,
) {
    let inner = render_modal_frame(
        frame,
        area,
        spec.width,
        spec.height,
        palette.accent(),
        Span::styled(spec.title, palette.accent_bold()),
        palette,
    );

    let max_rows = (inner.height as usize).saturating_sub(4).max(1);
    let sel = spec.selected.min(items.len().saturating_sub(1));
    let (start, end) = sliding_window(items.len(), sel, max_rows);

    let mut lines = vec![
        Line::from(vec![
            Span::styled(spec.prompt_label.0.to_string(), spec.prompt_label.1),
            if spec.query.is_empty() {
                Span::styled(spec.placeholder.0.to_string(), spec.placeholder.1)
            } else {
                Span::styled(spec.query.to_string(), palette.primary())
            },
        ]),
        Line::from(Span::styled(
            "─".repeat(inner.width as usize),
            palette.subtle(),
        )),
    ];

    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            spec.empty_label.to_string(),
            palette.muted(),
        )));
    } else {
        let width = inner.width as usize;
        for (offset, item) in items[start..end].iter().enumerate() {
            lines.push(render_row(item, start + offset == sel, width));
        }
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        spec.footer.to_string(),
        palette.muted(),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_command_palette(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    query: &str,
    selected: usize,
    palette: &GrokPalette,
) {
    let items = filter_commands(query, &state.extension_commands);
    render_picker_modal(
        frame,
        area,
        PickerModalSpec {
            width: 74,
            height: 18,
            title: " ⌘ Command Palette ".to_string(),
            prompt_label: ("› ", palette.accent_bold()),
            placeholder: ("Type to filter commands…", palette.muted()),
            empty_label: "  No matching commands",
            footer: "↑↓ navigate · Enter run · Esc close",
            query,
            selected,
        },
        &items,
        palette,
        |cmd, is_sel, width| {
            let name = format!("/{:<14}", truncate_to_width(&cmd.name, 14));
            let cat = format!("{:<10}", cmd.category);
            let desc = truncate_to_width(&cmd.description, width.saturating_sub(30));
            if is_sel {
                let row = format!("▸ {name} {desc} {cat}");
                let pad = width.saturating_sub(display_width(&row));
                Line::from(Span::styled(
                    format!("{row}{}", " ".repeat(pad)),
                    palette.selected_row(),
                ))
            } else {
                Line::from(vec![
                    Span::styled("  ", palette.muted()),
                    Span::styled(name, palette.accent()),
                    Span::styled(format!(" {desc} "), palette.primary()),
                    Span::styled(cat, palette.muted()),
                ])
            }
        },
    );
}

fn render_session_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    query: &str,
    selected: usize,
    show_all_projects: bool,
    palette: &GrokPalette,
) {
    let scope_badge = if show_all_projects {
        "All Projects"
    } else {
        "Current Project"
    };
    let sessions = state.filtered_sessions(query, show_all_projects);
    render_picker_modal(
        frame,
        area,
        PickerModalSpec {
            width: 82,
            height: 19,
            title: format!(" ↺ Resume Session · {scope_badge} "),
            prompt_label: ("Search: ", palette.muted()),
            placeholder: ("filter by title or ID…", palette.subtle()),
            empty_label: "  No sessions match (press Tab to toggle project scope)",
            footer: "↑↓ select · Enter resume · Tab toggle all projects · Esc close",
            query,
            selected,
        },
        &sessions,
        palette,
        |entry, is_sel, width| {
            let short = entry.session_id.get(..8).unwrap_or(&entry.session_id);
            let title = truncate_to_width(&entry.title, width.saturating_sub(28));
            let ts = entry
                .last_active_at
                .as_deref()
                .and_then(|s| s.get(..16))
                .unwrap_or("");
            let active_mark =
                if state.active_session_id.as_deref() == Some(entry.session_id.as_str()) {
                    "● "
                } else {
                    "  "
                };
            if is_sel {
                let row = format!("▸ {active_mark}{short}  {title}  {ts}");
                let pad = width.saturating_sub(display_width(&row));
                Line::from(Span::styled(
                    format!("{row}{}", " ".repeat(pad)),
                    palette.selected_row(),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!("  {active_mark}"), palette.accent()),
                    Span::styled(format!("{short}  "), palette.muted()),
                    Span::styled(format!("{title}  "), palette.primary()),
                    Span::styled(ts.to_string(), palette.subtle()),
                ])
            }
        },
    );
}

fn render_model_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    picker: &ModelPickerState,
    palette: &GrokPalette,
) {
    let title = match picker {
        ModelPickerState::SelectScope { .. } => " ◈ Model Configuration · Select Scope ",
        ModelPickerState::SelectModel {
            scope: ModelScope::CurrentSession,
            ..
        } => " ◈ Select Model · Current Session ",
        ModelPickerState::SelectModel {
            scope: ModelScope::GlobalDefault,
            ..
        } => " ◈ Select Model · Global Default ",
    };

    let inner = render_modal_frame(
        frame,
        area,
        72,
        17,
        palette.accent(),
        Span::styled(title, palette.accent_bold()),
        palette,
    );

    let mut lines = vec![Line::from(vec![
        Span::styled("Active model: ", palette.muted()),
        Span::styled(
            if state.model_name.is_empty() {
                "default"
            } else {
                &state.model_name
            },
            palette.accent_bold(),
        ),
    ])];
    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        palette.subtle(),
    )));

    match picker {
        ModelPickerState::SelectScope { selected } => {
            let scopes = [
                ("Current session", "Override model for this session only"),
                (
                    "Global default",
                    "Persist default model across future sessions",
                ),
            ];
            for (idx, (name, desc)) in scopes.iter().enumerate() {
                let is_sel = idx == *selected;
                if is_sel {
                    let row = format!("▸ {name:<18} {desc}");
                    let pad = (inner.width as usize).saturating_sub(display_width(&row));
                    lines.push(Line::from(Span::styled(
                        format!("{row}{}", " ".repeat(pad)),
                        palette.selected_row(),
                    )));
                } else {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {name:<18} "), palette.primary()),
                        Span::styled(*desc, palette.muted()),
                    ]));
                }
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "↑↓ select · Enter continue · Esc close",
                palette.muted(),
            )));
        },
        ModelPickerState::SelectModel {
            options,
            query,
            selected,
            ..
        } => {
            lines.push(Line::from(vec![
                Span::styled("Filter: ", palette.muted()),
                if query.is_empty() {
                    Span::styled("type to narrow models…", palette.subtle())
                } else {
                    Span::styled(query.clone(), palette.primary())
                },
            ]));
            let needle = query.trim().to_ascii_lowercase();
            let filtered: Vec<&String> = options
                .iter()
                .filter(|opt| needle.is_empty() || opt.to_ascii_lowercase().contains(&needle))
                .collect();
            let max_rows = (inner.height as usize).saturating_sub(5).max(1);
            let sel = (*selected).min(filtered.len().saturating_sub(1));
            let (start, end) = sliding_window(filtered.len(), sel, max_rows);

            if filtered.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No matching models",
                    palette.muted(),
                )));
            } else {
                for (offset, opt) in filtered[start..end].iter().enumerate() {
                    let abs = start + offset;
                    let clipped = truncate_to_width(opt, (inner.width as usize).saturating_sub(4));
                    if abs == sel {
                        let pad =
                            (inner.width as usize).saturating_sub(2 + display_width(&clipped));
                        lines.push(Line::from(Span::styled(
                            format!("▸ {clipped}{}", " ".repeat(pad)),
                            palette.selected_row(),
                        )));
                    } else {
                        lines.push(Line::from(Span::styled(
                            format!("  {clipped}"),
                            palette.primary(),
                        )));
                    }
                }
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "↑↓ select · Enter apply · Esc close",
                palette.muted(),
            )));
        },
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_settings_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    selected: usize,
    palette: &GrokPalette,
) {
    let inner = render_modal_frame(
        frame,
        area,
        64,
        12,
        palette.accent(),
        Span::styled(
            " ⚙ View & Interaction Settings (F2) ",
            palette.accent_bold(),
        ),
        palette,
    );

    let rows = [
        ("Theme", state.theme.label()),
        ("Tool card density", state.tool_density.label()),
        ("Thinking blocks", state.thinking_visibility.label()),
        (
            "Mouse capture",
            if state.mouse_capture {
                "On (wheel scroll & click fold)"
            } else {
                "Off (native text copy)"
            },
        ),
    ];

    let mut lines = Vec::new();
    for (idx, (label, value)) in rows.iter().enumerate() {
        let is_sel = idx == selected;
        if is_sel {
            let text = format!("▸ {label:<20} {value}");
            let pad = (inner.width as usize).saturating_sub(display_width(&text));
            lines.push(Line::from(Span::styled(
                format!("{text}{}", " ".repeat(pad)),
                palette.selected_row(),
            )));
        } else {
            lines.push(Line::from(vec![
                Span::styled(format!("  {label:<20} "), palette.secondary()),
                Span::styled(*value, palette.accent()),
            ]));
        }
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "↑↓ choose · Space/Enter toggle · Esc/F2 close",
        palette.muted(),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help_modal(frame: &mut Frame<'_>, area: Rect, palette: &GrokPalette) {
    let inner = render_modal_frame(
        frame,
        area,
        74,
        21,
        palette.accent(),
        Span::styled(" ? Keyboard Shortcuts & Commands ", palette.accent_bold()),
        palette,
    );

    let shortcuts = [
        ("Enter / Shift+Enter", "Send prompt / insert newline"),
        ("Ctrl+P", "Open Command Palette"),
        ("Ctrl+R / /resume", "Search and resume previous sessions"),
        (
            "Ctrl+O / Click card",
            "Expand or collapse tool cards & thinking",
        ),
        ("Ctrl+T", "Cycle Thinking visibility"),
        ("F2 / /settings", "Toggle Theme, Density, Thinking, Mouse"),
        (
            "PageUp / PageDown",
            "Scroll transcript (or use mouse wheel)",
        ),
        ("Ctrl+Home / Ctrl+End", "Jump to top / latest message"),
        ("Ctrl+V / Alt+V", "Paste clipboard image as attachment"),
        ("@path", "Autocomplete workspace file mention"),
        ("Shift+Tab", "Trigger extension mode toggle"),
        (
            "Esc / Ctrl+C",
            "Abort active turn / close modal / quit (2x)",
        ),
        ("/new /fork /model", "Session & model commands"),
        (
            "/copy /clear /theme",
            "Copy last answer / clear view / theme",
        ),
    ];

    let mut lines: Vec<Line<'static>> = shortcuts
        .into_iter()
        .map(|(keys, desc)| {
            Line::from(vec![
                Span::styled(format!("{keys:<22} "), palette.accent_bold()),
                Span::styled(desc, palette.primary()),
            ])
        })
        .collect();

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "Press Esc, Enter, or q to close",
        palette.muted(),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn centered_rect(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let width = area
        .width
        .saturating_sub(4)
        .min(max_width)
        .max(20)
        .min(area.width);
    let height = area
        .height
        .saturating_sub(2)
        .min(max_height)
        .max(7)
        .min(area.height);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

fn sliding_window(total: usize, selected: usize, max_visible: usize) -> (usize, usize) {
    if total <= max_visible {
        return (0, total);
    }
    let half = max_visible / 2;
    let start = selected
        .saturating_sub(half)
        .min(total.saturating_sub(max_visible));
    (start, (start + max_visible).min(total))
}
