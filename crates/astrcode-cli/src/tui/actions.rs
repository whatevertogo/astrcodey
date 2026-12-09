//! Keyboard, mouse, paste, modal, and slash-command action dispatcher.

use std::time::{Duration, Instant};

use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    permission::ApprovalDecision,
    types::SessionId,
    user_input::UserInput,
};
use astrcode_runtime::{
    SessionCommandService,
    session_command_contract::{CommandInvocation, ParsedSlashCommand},
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

use crate::tui::{
    clipboard,
    commands::{SlashCommand, completion_line, filter_commands, find_keybinding, parse_slash},
    events::{apply_command_surface, apply_session_list},
    state::{ActiveModal, AppState, ModelPickerState, ModelScope},
    transcript::NoticeTone,
};

const QUIT_CONFIRM_WINDOW: Duration = Duration::from_millis(1500);
const FOLLOW_GLOBAL_DEFAULT_OPTION: &str = "Follow global default";

/// Side effects requested by an input action for the terminal runner to apply.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ActionOutcome {
    pub(crate) reset_recap_timer: bool,
    pub(crate) mouse_capture_changed: Option<bool>,
}

/// Refreshes the interactive command surface (host + extensions) into `AppState`.
pub(crate) async fn refresh_command_surface(
    state: &mut AppState,
    commands: &SessionCommandService,
) {
    let surface = commands
        .interactive_command_surface(&state.working_dir)
        .await;
    apply_command_surface(state, surface);
    state.needs_extension_refresh = false;
}

/// Handles a terminal keyboard event.
pub(crate) async fn handle_key_event(
    key: KeyEvent,
    state: &mut AppState,
    commands: &SessionCommandService,
    composer_inner_width: usize,
) -> ActionOutcome {
    // Ignore key release events on terminals with Kitty keyboard protocol enabled.
    if key.kind == KeyEventKind::Release {
        return ActionOutcome::default();
    }

    // Clear double-Ctrl+C quit confirmation on any other key.
    if !(key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) {
        state.quit_armed_at = None;
    }

    // 1. Active modal captures keyboard focus first.
    if state.modal.is_some() {
        return handle_modal_key(key, state, commands).await;
    }

    // 2. Global shortcuts (work anywhere when no modal is open).
    if key.code == KeyCode::F(2) {
        state.modal = Some(ActiveModal::Settings { selected: 0 });
        return ActionOutcome::default();
    }

    if key.modifiers.contains(KeyModifiers::CONTROL)
        && let KeyCode::Char(ch) = key.code
    {
        match ch.to_ascii_lowercase() {
            'p' => {
                state.modal = Some(ActiveModal::CommandPalette {
                    query: String::new(),
                    selected: 0,
                });
                return ActionOutcome::default();
            },
            'r' => {
                open_session_picker(state, commands).await;
                return ActionOutcome::default();
            },
            'o' => {
                if state.transcript.toggle_latest_tool(state.tool_density) {
                    state.show_toast("Toggled latest tool card", NoticeTone::Info);
                } else {
                    state.show_toast("No tool cards to toggle", NoticeTone::Info);
                }
                return ActionOutcome::default();
            },
            't' => {
                state.thinking_visibility = state.thinking_visibility.cycle();
                state.show_toast(
                    format!("Thinking: {}", state.thinking_visibility.label()),
                    NoticeTone::Info,
                );
                return ActionOutcome::default();
            },
            'l' => {
                state.transcript.clear();
                state.jump_to_latest();
                state.show_toast("Cleared local transcript view", NoticeTone::Info);
                return ActionOutcome::default();
            },
            'v' => {
                try_paste_clipboard(state);
                return ActionOutcome::default();
            },
            '.' => {
                state.modal = Some(ActiveModal::Help);
                return ActionOutcome::default();
            },
            'c' => {
                return handle_ctrl_c(state, commands).await;
            },
            'a' => {
                state.composer.move_home();
                return ActionOutcome::default();
            },
            'e' => {
                state.composer.move_end();
                return ActionOutcome::default();
            },
            'u' => {
                state.composer.delete_before_cursor();
                state.sync_slash_popup();
                return ActionOutcome::default();
            },
            'k' => {
                state.composer.delete_after_cursor();
                state.sync_slash_popup();
                return ActionOutcome::default();
            },
            'w' => {
                state.composer.delete_previous_word();
                state.sync_slash_popup();
                return ActionOutcome::default();
            },
            _ => {},
        }
    }

    // Alt+V also pastes clipboard image/text (helpful on terminals that intercept Ctrl+V).
    if key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
    {
        try_paste_clipboard(state);
        return ActionOutcome::default();
    }

    // 3. Inline `@file` mention popup interception.
    if let Some(mention) = state.composer.active_mention() {
        let matches: Vec<String> = state
            .composer
            .matching_mentions(&mention.query)
            .into_iter()
            .map(ToString::to_string)
            .collect();
        if !matches.is_empty() {
            match key.code {
                KeyCode::Up => {
                    state.composer.mention_selected =
                        state.composer.mention_selected.saturating_sub(1);
                    return ActionOutcome::default();
                },
                KeyCode::Down => {
                    state.composer.mention_selected =
                        (state.composer.mention_selected + 1).min(matches.len().saturating_sub(1));
                    return ActionOutcome::default();
                },
                KeyCode::Tab => {
                    let idx = state
                        .composer
                        .mention_selected
                        .min(matches.len().saturating_sub(1));
                    state.composer.accept_mention(&matches[idx]);
                    return ActionOutcome::default();
                },
                KeyCode::Enter
                    if !key.modifiers.contains(KeyModifiers::SHIFT)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    let idx = state
                        .composer
                        .mention_selected
                        .min(matches.len().saturating_sub(1));
                    state.composer.accept_mention(&matches[idx]);
                    return ActionOutcome::default();
                },
                KeyCode::Esc => {
                    state.composer.insert_char(' ');
                    return ActionOutcome::default();
                },
                _ => {},
            }
        }
    }

    // 4. Transcript scrolling & composer navigation.
    match key.code {
        KeyCode::PageUp => {
            let step = state.viewport_height.saturating_sub(2).max(4);
            state.scroll_up(step);
        },
        KeyCode::PageDown => {
            let step = state.viewport_height.saturating_sub(2).max(4);
            state.scroll_down(step);
        },
        KeyCode::Esc => {
            if state.is_streaming {
                abort_active_turn(state, commands).await;
            } else if state.slash_open {
                state.slash_open = false;
                state.slash_selected = 0;
            } else if state.is_scrolled_up() {
                state.jump_to_latest();
            }
        },
        KeyCode::Enter => {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                state.composer.insert_char('\n');
                state.sync_slash_popup();
            } else if state.slash_open {
                return accept_slash_selection(state, commands).await;
            } else {
                return submit_composer(state, commands).await;
            }
        },
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) && !state.slash_open => {
            dispatch_extension_keybinding("shift+tab", state, commands).await;
        },
        KeyCode::Tab if state.slash_open => {
            complete_slash_selection(state);
        },
        KeyCode::BackTab => {
            dispatch_extension_keybinding("shift+tab", state, commands).await;
        },
        KeyCode::Up => {
            if state.slash_open {
                state.slash_selected = state.slash_selected.saturating_sub(1);
            } else if !state.composer.move_visual_up(composer_inner_width) {
                state.composer.history_previous();
                state.sync_slash_popup();
            }
        },
        KeyCode::Down => {
            if state.slash_open {
                let total = filter_commands(state.slash_query(), &state.extension_commands).len();
                if total > 0 {
                    state.slash_selected = (state.slash_selected + 1).min(total - 1);
                }
            } else if !state.composer.move_visual_down(composer_inner_width) {
                state.composer.history_next();
                state.sync_slash_popup();
            }
        },
        KeyCode::Left => {
            if key.modifiers.contains(KeyModifiers::ALT)
                || key.modifiers.contains(KeyModifiers::CONTROL)
            {
                state.composer.move_word_left();
            } else {
                state.composer.move_left();
            }
        },
        KeyCode::Right => {
            if key.modifiers.contains(KeyModifiers::ALT)
                || key.modifiers.contains(KeyModifiers::CONTROL)
            {
                state.composer.move_word_right();
            } else {
                state.composer.move_right();
            }
        },
        KeyCode::Home => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                state.scroll_up(state.total_rendered_lines);
            } else {
                state.composer.move_home();
            }
        },
        KeyCode::End => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                state.jump_to_latest();
            } else {
                state.composer.move_end();
            }
        },
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.delete_previous_word();
            state.sync_slash_popup();
        },
        KeyCode::Backspace => {
            if state.composer.text().is_empty()
                && state.composer.cursor() == 0
                && state.composer.remove_last_attachment()
            {
                state.show_toast("Removed pasted image", NoticeTone::Info);
            } else {
                state.composer.backspace();
            }
            state.sync_slash_popup();
        },
        KeyCode::Delete => {
            state.composer.delete();
            state.sync_slash_popup();
        },
        KeyCode::Char('?')
            if state.composer.is_empty()
                && !key.modifiers.contains(KeyModifiers::ALT)
                && !key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            state.modal = Some(ActiveModal::Help);
        },
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.insert_char(ch);
            state.sync_slash_popup();
        },
        _ => {},
    }

    ActionOutcome::default()
}

/// Handles terminal paste events (bracketed paste text or clipboard image fallback).
pub(crate) fn handle_paste_event(pasted: &str, state: &mut AppState) {
    if let Some(modal) = &mut state.modal {
        match modal {
            ActiveModal::CommandPalette { query, selected }
            | ActiveModal::SessionPicker {
                query, selected, ..
            } => {
                query.push_str(pasted.trim());
                *selected = 0;
            },
            ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                query, selected, ..
            }) => {
                query.push_str(pasted.trim());
                *selected = 0;
            },
            _ => {},
        }
        return;
    }

    if pasted.is_empty() {
        try_paste_clipboard_image(state);
        return;
    }

    state.composer.insert_str(pasted);
    state.sync_slash_popup();
}

/// Handles mouse wheel scrolling and direct click hit-testing.
pub(crate) fn handle_mouse_event(mouse: MouseEvent, state: &mut AppState) -> ActionOutcome {
    let pos = Position::new(mouse.column, mouse.row);

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if state.modal.is_none() {
                state.scroll_up(3);
            }
        },
        MouseEventKind::ScrollDown => {
            if state.modal.is_none() {
                state.scroll_down(3);
            }
        },
        MouseEventKind::Down(MouseButton::Left) => {
            if state.modal.is_some() {
                return ActionOutcome::default();
            }

            // 1. Floating "Jump to latest" pill.
            if let Some(pill) = state.hit_regions.jump_to_latest_pill
                && pill.contains(pos)
            {
                state.jump_to_latest();
                return ActionOutcome::default();
            }

            // 2. Attachment chip click removes attachment.
            for &(chip_rect, idx) in &state.hit_regions.attachment_chips {
                if chip_rect.contains(pos) {
                    if state.composer.remove_attachment_at(idx) {
                        state.show_toast("Removed attachment", NoticeTone::Info);
                    }
                    return ActionOutcome::default();
                }
            }

            // 3. Foldable tool card or thinking block header click.
            for target in &state.hit_regions.fold_targets {
                if target.rect.contains(pos) {
                    state.transcript.toggle_entry_fold(
                        target.entry_index,
                        state.tool_density,
                        state.thinking_visibility,
                    );
                    return ActionOutcome::default();
                }
            }
        },
        _ => {},
    }

    ActionOutcome::default()
}

async fn handle_modal_key(
    key: KeyEvent,
    state: &mut AppState,
    commands: &SessionCommandService,
) -> ActionOutcome {
    let mut outcome = ActionOutcome::default();
    let Some(modal) = state.modal.clone() else {
        return outcome;
    };

    match modal {
        ActiveModal::Approval(mut approval) => {
            let direct_decision = match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(ApprovalDecision::AllowOnce),
                KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalDecision::AllowAlways),
                KeyCode::Char('n') | KeyCode::Char('N') => Some(ApprovalDecision::DenyOnce),
                KeyCode::Char('d') | KeyCode::Char('D') => Some(ApprovalDecision::DenyAlways),
                KeyCode::Esc => Some(ApprovalDecision::DenyOnce),
                KeyCode::Up | KeyCode::Left => {
                    approval.selected = approval.selected.saturating_sub(1);
                    state.modal = Some(ActiveModal::Approval(approval));
                    return outcome;
                },
                KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                    approval.selected = (approval.selected + 1) % 4;
                    state.modal = Some(ActiveModal::Approval(approval));
                    return outcome;
                },
                KeyCode::Enter => Some(match approval.selected {
                    0 => ApprovalDecision::AllowOnce,
                    1 => ApprovalDecision::AllowAlways,
                    2 => ApprovalDecision::DenyOnce,
                    _ => ApprovalDecision::DenyAlways,
                }),
                _ => None,
            };

            if let Some(decision) = direct_decision {
                if let Some(sid) = ensure_session(state, commands).await {
                    match commands
                        .resolve_tool_approval(&sid, &approval.call_id, decision)
                        .await
                    {
                        Ok(true) => {
                            state.status_text = format!("Approval sent for {}", approval.tool_name);
                            state.show_toast(
                                format!("{} → {:?}", approval.tool_name, decision),
                                NoticeTone::Info,
                            );
                        },
                        Ok(false) => {
                            state.show_error(format!(
                                "No pending approval for {}",
                                approval.call_id
                            ));
                        },
                        Err(err) => state.show_error(err.to_string()),
                    }
                }
                state.modal = None;
            }
        },
        ActiveModal::CommandPalette {
            mut query,
            mut selected,
        } => match key.code {
            KeyCode::Esc => {
                state.modal = None;
            },
            KeyCode::Up => {
                selected = selected.saturating_sub(1);
                state.modal = Some(ActiveModal::CommandPalette { query, selected });
            },
            KeyCode::Down => {
                let count = filter_commands(&query, &state.extension_commands).len();
                if count > 0 {
                    selected = (selected + 1).min(count - 1);
                }
                state.modal = Some(ActiveModal::CommandPalette { query, selected });
            },
            KeyCode::Backspace => {
                query.pop();
                state.modal = Some(ActiveModal::CommandPalette { query, selected: 0 });
            },
            KeyCode::Enter => {
                let items = filter_commands(&query, &state.extension_commands);
                let chosen = items
                    .get(selected.min(items.len().saturating_sub(1)))
                    .cloned();
                state.modal = None;
                if let Some(spec) = chosen {
                    if spec.needs_argument {
                        state.composer.set_text(format!("/{} ", spec.name));
                        state.sync_slash_popup();
                    } else if let Some(cmd) =
                        parse_slash(&format!("/{}", spec.name), &state.extension_command_names)
                    {
                        outcome = execute_slash_command(cmd, state, commands).await;
                    }
                }
            },
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                query.push(ch);
                state.modal = Some(ActiveModal::CommandPalette { query, selected: 0 });
            },
            _ => {},
        },
        ActiveModal::SessionPicker {
            mut query,
            mut selected,
            mut show_all_projects,
        } => match key.code {
            KeyCode::Esc => {
                state.modal = None;
            },
            KeyCode::Tab => {
                show_all_projects = !show_all_projects;
                state.modal = Some(ActiveModal::SessionPicker {
                    query,
                    selected: 0,
                    show_all_projects,
                });
            },
            KeyCode::Up => {
                selected = selected.saturating_sub(1);
                state.modal = Some(ActiveModal::SessionPicker {
                    query,
                    selected,
                    show_all_projects,
                });
            },
            KeyCode::Down => {
                let count = state.filtered_sessions(&query, show_all_projects).len();
                if count > 0 {
                    selected = (selected + 1).min(count - 1);
                }
                state.modal = Some(ActiveModal::SessionPicker {
                    query,
                    selected,
                    show_all_projects,
                });
            },
            KeyCode::Backspace => {
                query.pop();
                state.modal = Some(ActiveModal::SessionPicker {
                    query,
                    selected: 0,
                    show_all_projects,
                });
            },
            KeyCode::Enter => {
                let chosen_id = {
                    let list = state.filtered_sessions(&query, show_all_projects);
                    list.get(selected.min(list.len().saturating_sub(1)))
                        .map(|s| s.session_id.clone())
                };
                state.modal = None;
                if let Some(sid) = chosen_id {
                    if let Err(err) = commands.resume_session(&SessionId::from(sid)).await {
                        state.show_error(err.to_string());
                    } else {
                        state.status_text = "Resuming session…".to_string();
                        outcome.reset_recap_timer = true;
                    }
                }
            },
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                query.push(ch);
                state.modal = Some(ActiveModal::SessionPicker {
                    query,
                    selected: 0,
                    show_all_projects,
                });
            },
            _ => {},
        },
        ActiveModal::ModelPicker(picker) => match picker {
            ModelPickerState::SelectScope { mut selected } => match key.code {
                KeyCode::Esc => state.modal = None,
                KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                    selected = 1 - selected.min(1);
                    state.modal = Some(ActiveModal::ModelPicker(ModelPickerState::SelectScope {
                        selected,
                    }));
                },
                KeyCode::Enter => {
                    let scope = if selected == 0 {
                        ModelScope::CurrentSession
                    } else {
                        ModelScope::GlobalDefault
                    };
                    if scope == ModelScope::CurrentSession
                        && ensure_session(state, commands).await.is_none()
                    {
                        state.modal = None;
                        return outcome;
                    }
                    match commands.available_models() {
                        Ok(snapshot) => {
                            let mut options = snapshot.models;
                            if scope == ModelScope::CurrentSession {
                                options.insert(0, FOLLOW_GLOBAL_DEFAULT_OPTION.to_string());
                            }
                            state.modal =
                                Some(ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                                    scope,
                                    options,
                                    query: String::new(),
                                    selected: 0,
                                }));
                        },
                        Err(err) => {
                            state.modal = None;
                            state.show_error(err.to_string());
                        },
                    }
                },
                _ => {},
            },
            ModelPickerState::SelectModel {
                scope,
                options,
                mut query,
                mut selected,
            } => {
                let filtered: Vec<String> = {
                    let needle = query.trim().to_ascii_lowercase();
                    options
                        .iter()
                        .filter(|opt| {
                            needle.is_empty() || opt.to_ascii_lowercase().contains(&needle)
                        })
                        .cloned()
                        .collect()
                };
                match key.code {
                    KeyCode::Esc => state.modal = None,
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        state.modal =
                            Some(ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                                scope,
                                options,
                                query,
                                selected,
                            }));
                    },
                    KeyCode::Down => {
                        if !filtered.is_empty() {
                            selected = (selected + 1).min(filtered.len() - 1);
                        }
                        state.modal =
                            Some(ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                                scope,
                                options,
                                query,
                                selected,
                            }));
                    },
                    KeyCode::Backspace => {
                        query.pop();
                        state.modal =
                            Some(ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                                scope,
                                options,
                                query,
                                selected: 0,
                            }));
                    },
                    KeyCode::Enter => {
                        let chosen = filtered
                            .get(selected.min(filtered.len().saturating_sub(1)))
                            .cloned();
                        state.modal = None;
                        if let Some(choice) = chosen {
                            apply_model_selection(state, commands, scope, &choice).await;
                        }
                    },
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        query.push(ch);
                        state.modal =
                            Some(ActiveModal::ModelPicker(ModelPickerState::SelectModel {
                                scope,
                                options,
                                query,
                                selected: 0,
                            }));
                    },
                    _ => {},
                }
            },
        },
        ActiveModal::Settings { mut selected } => match key.code {
            KeyCode::Esc | KeyCode::F(2) | KeyCode::Char('q') => {
                state.modal = None;
            },
            KeyCode::Up => {
                selected = selected.saturating_sub(1);
                state.modal = Some(ActiveModal::Settings { selected });
            },
            KeyCode::Down => {
                selected = (selected + 1).min(3);
                state.modal = Some(ActiveModal::Settings { selected });
            },
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => {
                match selected {
                    0 => {
                        state.theme = state.theme.toggle();
                        state.show_toast(
                            format!("Theme: {}", state.theme.label()),
                            NoticeTone::Info,
                        );
                    },
                    1 => {
                        state.tool_density = state.tool_density.cycle();
                        state.show_toast(
                            format!("Tool cards: {}", state.tool_density.label()),
                            NoticeTone::Info,
                        );
                    },
                    2 => {
                        state.thinking_visibility = state.thinking_visibility.cycle();
                        state.show_toast(
                            format!("Thinking: {}", state.thinking_visibility.label()),
                            NoticeTone::Info,
                        );
                    },
                    _ => {
                        state.mouse_capture = !state.mouse_capture;
                        outcome.mouse_capture_changed = Some(state.mouse_capture);
                        let msg = if state.mouse_capture {
                            "Mouse capture: On (scroll & click cards)"
                        } else {
                            "Mouse capture: Off (native text selection)"
                        };
                        state.show_toast(msg, NoticeTone::Info);
                    },
                }
            },
            _ => {},
        },
        ActiveModal::Help => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('?') => {
                state.modal = None;
            },
            _ => {},
        },
    }

    outcome
}

async fn handle_ctrl_c(state: &mut AppState, commands: &SessionCommandService) -> ActionOutcome {
    if state.is_streaming {
        abort_active_turn(state, commands).await;
        return ActionOutcome::default();
    }
    if !state.composer.is_empty() {
        let _ = state.composer.take_text();
        let _ = state.composer.take_attachments();
        state.sync_slash_popup();
        state.show_toast(
            "Cleared composer · press Ctrl+C again to quit",
            NoticeTone::Info,
        );
        state.quit_armed_at = Some(Instant::now());
        return ActionOutcome::default();
    }
    if let Some(armed) = state.quit_armed_at
        && armed.elapsed() <= QUIT_CONFIRM_WINDOW
    {
        state.should_quit = true;
    } else {
        state.quit_armed_at = Some(Instant::now());
        state.show_toast("Press Ctrl+C again to exit astrcode", NoticeTone::Warning);
    }
    ActionOutcome::default()
}

async fn abort_active_turn(state: &mut AppState, commands: &SessionCommandService) {
    if let Some(sid) = state.active_session_id.as_deref() {
        if let Err(err) = commands.abort_session(&SessionId::from(sid)).await {
            state.show_error(err.to_string());
        } else {
            state.status_text = "Stopping turn…".to_string();
            state.show_toast("Interrupting active turn…", NoticeTone::Warning);
        }
    }
}

fn complete_slash_selection(state: &mut AppState) {
    let matches = filter_commands(state.slash_query(), &state.extension_commands);
    if let Some(spec) = matches.get(state.slash_selected.min(matches.len().saturating_sub(1))) {
        state.composer.set_text(completion_line(spec));
        state.sync_slash_popup();
    }
}

async fn accept_slash_selection(
    state: &mut AppState,
    commands: &SessionCommandService,
) -> ActionOutcome {
    let matches = filter_commands(state.slash_query(), &state.extension_commands);
    let Some(spec) = matches
        .get(state.slash_selected.min(matches.len().saturating_sub(1)))
        .cloned()
    else {
        state.slash_open = false;
        return ActionOutcome::default();
    };

    let existing_arg = state
        .composer
        .text()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("")
        .to_string();

    if spec.needs_argument && existing_arg.is_empty() {
        state.composer.set_text(format!("/{} ", spec.name));
        state.sync_slash_popup();
        return ActionOutcome::default();
    }

    let full = if existing_arg.is_empty() {
        format!("/{}", spec.name)
    } else {
        format!("/{} {existing_arg}", spec.name)
    };
    state.composer.set_text(full);
    state.slash_open = false;
    submit_composer(state, commands).await
}

async fn submit_composer(state: &mut AppState, commands: &SessionCommandService) -> ActionOutcome {
    if !state.composer.can_submit() {
        return ActionOutcome::default();
    }

    let raw = state.composer.text().trim_end().to_string();
    if let Some(cmd) = parse_slash(&raw, &state.extension_command_names) {
        let taken = state.composer.take_text();
        state.composer.remember_history(&taken);
        state.sync_slash_popup();
        return execute_slash_command(cmd, state, commands).await;
    }

    // While a turn is streaming, inject text into the active turn and preserve attachments.
    if state.is_streaming {
        let text = state.composer.take_text();
        state.sync_slash_popup();
        if text.trim().is_empty() {
            return ActionOutcome::default();
        }
        state.composer.remember_history(&text);
        state.transcript.push_user(text.clone(), Vec::new());
        state.jump_to_latest();

        if !state.composer.attachments().is_empty() {
            state.show_toast(
                "Injected text; attachments kept until turn finishes",
                NoticeTone::Warning,
            );
        } else {
            state.show_toast("Injected into active turn", NoticeTone::Info);
        }

        if let Some(sid) = ensure_session(state, commands).await
            && let Err(err) = commands.inject_input(sid, UserInput::text_only(text)).await
        {
            state.show_error(err.to_string());
        }
        return ActionOutcome {
            reset_recap_timer: true,
            mouse_capture_changed: None,
        };
    }

    let attachments = state.composer.take_attachments();
    let attachment_labels: Vec<String> = attachments
        .iter()
        .enumerate()
        .map(|(i, att)| {
            if att.filename.is_empty() {
                format!("Image {}", i + 1)
            } else {
                att.filename.clone()
            }
        })
        .collect();
    let text = state.composer.take_text();
    state.sync_slash_popup();
    state.composer.remember_history(&text);
    state.transcript.push_user(text.clone(), attachment_labels);
    state.jump_to_latest();

    if let Some(sid) = ensure_session(state, commands).await {
        match commands
            .submit_interactive_input(sid, UserInput { text, attachments })
            .await
        {
            Ok(invocation) => handle_command_invocation(state, invocation),
            Err(err) => state.show_error(err.to_string()),
        }
    }

    ActionOutcome {
        reset_recap_timer: true,
        mouse_capture_changed: None,
    }
}

async fn execute_slash_command(
    command: SlashCommand,
    state: &mut AppState,
    commands: &SessionCommandService,
) -> ActionOutcome {
    let mut outcome = ActionOutcome::default();
    match command {
        SlashCommand::New => {
            let working_dir = state.working_dir.clone();
            match commands.create_session(working_dir, None).await {
                Ok(sid) => {
                    state.active_session_id = Some(sid.to_string());
                    state.transcript.clear();
                    state.context_used_tokens = 0;
                    state.jump_to_latest();
                    state.status_text = "Ready".to_string();
                    state.show_toast("Started new session", NoticeTone::Success);
                    outcome.reset_recap_timer = true;
                },
                Err(err) => state.show_error(err.to_string()),
            }
        },
        SlashCommand::Resume(id) => {
            if id.trim().is_empty() {
                open_session_picker(state, commands).await;
            } else {
                let resolved = state.resolve_session_id(&id);
                if let Err(err) = commands.resume_session(&SessionId::from(resolved)).await {
                    state.show_error(err.to_string());
                } else {
                    state.status_text = "Resuming session…".to_string();
                    outcome.reset_recap_timer = true;
                }
            }
        },
        SlashCommand::Fork => {
            let Some(sid) = state.active_session_id.clone() else {
                state.show_error("No active session to fork");
                return outcome;
            };
            match commands.fork_session(SessionId::from(sid), None).await {
                Ok(_) => {
                    state.status_text = "Forking session…".to_string();
                    state.show_toast("Forked session", NoticeTone::Success);
                    outcome.reset_recap_timer = true;
                },
                Err(err) => state.show_error(err.to_string()),
            }
        },
        SlashCommand::Model => {
            state.modal = Some(ActiveModal::ModelPicker(ModelPickerState::SelectScope {
                selected: 0,
            }));
        },
        SlashCommand::Theme => {
            state.theme = state.theme.toggle();
            state.show_toast(format!("Theme: {}", state.theme.label()), NoticeTone::Info);
        },
        SlashCommand::Tools => {
            state.tool_density = state.tool_density.cycle();
            state.show_toast(
                format!("Tool cards: {}", state.tool_density.label()),
                NoticeTone::Info,
            );
        },
        SlashCommand::Thinking => {
            state.thinking_visibility = state.thinking_visibility.cycle();
            state.show_toast(
                format!("Thinking: {}", state.thinking_visibility.label()),
                NoticeTone::Info,
            );
        },
        SlashCommand::Settings => {
            state.modal = Some(ActiveModal::Settings { selected: 0 });
        },
        SlashCommand::Clear => {
            state.transcript.clear();
            state.jump_to_latest();
            state.show_toast("Cleared local transcript view", NoticeTone::Info);
        },
        SlashCommand::Copy => {
            if let Some(text) = state.transcript.last_assistant_text() {
                match clipboard::copy_text(text) {
                    Ok(()) => {
                        state.show_toast("Copied latest response to clipboard", NoticeTone::Success)
                    },
                    Err(err) => state.show_toast(err, NoticeTone::Error),
                }
            } else {
                state.show_toast("No assistant response to copy yet", NoticeTone::Info);
            }
        },
        SlashCommand::Help => {
            state.modal = Some(ActiveModal::Help);
        },
        SlashCommand::Quit => {
            state.should_quit = true;
        },
        SlashCommand::Extension { name, arguments } => {
            if let Some(sid) = ensure_session(state, commands).await {
                state.status_text = format!("Running /{name}…");
                match commands
                    .invoke_interactive_command(sid, ParsedSlashCommand { name, arguments })
                    .await
                {
                    Ok(invocation) => {
                        handle_command_invocation(state, invocation);
                        outcome.reset_recap_timer = true;
                    },
                    Err(err) => state.show_error(err.to_string()),
                }
            }
        },
    }
    outcome
}

async fn dispatch_extension_keybinding(
    key_id: &str,
    state: &mut AppState,
    commands: &SessionCommandService,
) {
    let found = find_keybinding(&state.keybindings, key_id)
        .map(|(cmd, args)| (cmd.to_string(), args.to_string()));
    if let Some((name, arguments)) = found
        && let Some(sid) = ensure_session(state, commands).await
    {
        match commands
            .invoke_interactive_command(sid, ParsedSlashCommand { name, arguments })
            .await
        {
            Ok(invocation) => handle_command_invocation(state, invocation),
            Err(err) => state.show_error(err.to_string()),
        }
    }
}

fn handle_command_invocation(state: &mut AppState, invocation: CommandInvocation) {
    match invocation {
        CommandInvocation::Display { content, is_error } => {
            if !content.trim().is_empty() || is_error {
                let tone = if is_error {
                    NoticeTone::Error
                } else {
                    NoticeTone::Info
                };
                state.transcript.push_notice("Command", content, tone);
            }
        },
        CommandInvocation::Handled { message } => {
            if !message.trim().is_empty() {
                state.show_toast(message, NoticeTone::Info);
            }
        },
        CommandInvocation::Started { .. } => {},
    }
}

async fn open_session_picker(state: &mut AppState, commands: &SessionCommandService) {
    match commands.list_sessions().await {
        Ok(sessions) => {
            apply_session_list(state, &sessions);
            state.modal = Some(ActiveModal::SessionPicker {
                query: String::new(),
                selected: 0,
                show_all_projects: false,
            });
        },
        Err(err) => state.show_error(err.to_string()),
    }
}

async fn apply_model_selection(
    state: &mut AppState,
    commands: &SessionCommandService,
    scope: ModelScope,
    selected: &str,
) {
    let outcome = match scope {
        ModelScope::CurrentSession => {
            let Some(sid) = state.active_session_id.as_deref() else {
                state.show_error("No active session for model override");
                return;
            };
            let sid = SessionId::from(sid.to_string());
            if selected == FOLLOW_GLOBAL_DEFAULT_OPTION {
                commands
                    .configure_session_model(&sid, SessionModelTarget::InheritDefault)
                    .await
                    .map(|info| {
                        state.model_name = info.model_id.clone();
                        format!(
                            "Session model follows global default ({}/{})",
                            info.profile_name, info.model_id
                        )
                    })
            } else {
                match parse_profile_model(selected) {
                    Ok((profile_name, model_id)) => commands
                        .configure_session_model(
                            &sid,
                            SessionModelTarget::Explicit(SessionModelOverride {
                                profile_name,
                                model_id,
                            }),
                        )
                        .await
                        .map(|info| {
                            state.model_name = info.model_id.clone();
                            format!(
                                "Session model set to {}/{}",
                                info.profile_name, info.model_id
                            )
                        }),
                    Err(msg) => {
                        state.show_error(msg);
                        return;
                    },
                }
            }
        },
        ModelScope::GlobalDefault => match parse_profile_model(selected) {
            Ok((profile, model)) => commands
                .set_global_default_model(&profile, &model)
                .await
                .map(|()| format!("Global default model set to {profile}/{model}")),
            Err(msg) => {
                state.show_error(msg);
                return;
            },
        },
    };

    match outcome {
        Ok(msg) => {
            state
                .transcript
                .push_notice("Model", msg.clone(), NoticeTone::Success);
            state.show_toast(msg, NoticeTone::Success);
            state.status_text = "Ready".to_string();
        },
        Err(err) => state.show_error(err.to_string()),
    }
}

fn parse_profile_model(selected: &str) -> Result<(String, String), String> {
    let Some((profile, model)) = selected.split_once('/') else {
        return Err(format!("Invalid model selection: {selected}"));
    };
    if profile.is_empty() || model.is_empty() {
        return Err(format!("Invalid model selection: {selected}"));
    }
    Ok((profile.to_string(), model.to_string()))
}

fn try_paste_clipboard(state: &mut AppState) {
    if let Some(attachment) = clipboard::read_image_attachment() {
        let name = attachment.filename.clone();
        state.composer.push_attachment(attachment);
        state.show_toast(format!("Attached {name}"), NoticeTone::Success);
    } else if let Some(text) = clipboard::read_text() {
        state.composer.insert_str(&text);
        state.sync_slash_popup();
    } else {
        state.show_toast("Clipboard is empty", NoticeTone::Info);
    }
}

fn try_paste_clipboard_image(state: &mut AppState) {
    if let Some(attachment) = clipboard::read_image_attachment() {
        let name = attachment.filename.clone();
        state.composer.push_attachment(attachment);
        state.show_toast(format!("Attached {name}"), NoticeTone::Success);
    } else {
        state.show_toast("No image found in clipboard", NoticeTone::Info);
    }
}

/// Returns the active session ID, lazily creating a new session on first interaction.
pub(crate) async fn ensure_session(
    state: &mut AppState,
    commands: &SessionCommandService,
) -> Option<SessionId> {
    if let Some(id) = state.active_session_id.as_deref() {
        return Some(SessionId::from(id));
    }
    match commands
        .create_session(state.working_dir.clone(), None)
        .await
    {
        Ok(sid) => {
            state.active_session_id = Some(sid.to_string());
            Some(sid)
        },
        Err(err) => {
            state.show_error(err.to_string());
            None
        },
    }
}
