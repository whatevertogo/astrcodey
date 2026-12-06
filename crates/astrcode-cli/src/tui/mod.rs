//! TUI — interactive terminal mode.
//!
//! Inline viewport design (same as codex-rs):
//! - History is written to terminal native scrollback via insert_history_lines
//! - Bottom panel (composer + status + footer) lives in a fixed inline viewport
//! - User can scroll up with mouse/keyboard to see history
//! - Resize: pending_viewport_area heuristic adjusts viewport position
//! - ToolRenderer / MessageRenderer registries (pi-mono design)
//! - AdaptiveChunkingPolicy for streaming (codex design)

pub(crate) mod app;
pub(crate) mod clipboard_image;
pub(crate) mod command;
mod composer;
pub(crate) mod custom_terminal;
pub(crate) mod ext;
pub(crate) mod frame;
pub(crate) mod insert_history;
pub(crate) mod keybinding;
mod modifier_diff;
pub(crate) mod render;
pub(crate) mod store;
pub(crate) mod streaming;
pub(crate) mod terminal;
pub(crate) mod terminal_probe;
pub(crate) mod theme;
pub(crate) mod tool_vocab;
pub(crate) mod viewport;

use std::{io, time::Duration};

use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    permission::ApprovalDecision,
    types::SessionId,
    user_input::UserInput,
};
use astrcode_runtime::{
    BootstrapOptions, SessionCommandService, session_command_contract::ParsedSlashCommand,
};
use crossterm::event::{KeyCode, KeyModifiers};
use futures_util::StreamExt;

use self::{
    app::{App, ModelPickerStep, ModelPickerTarget},
    command::slash::{self, SlashCommand},
    frame::event_stream::{EventBroker, EventStream, TuiEvent},
    store::transcript::MessageRole,
    streaming::{chunking::AdaptiveChunkingPolicy, commit_tick::run_commit_tick},
    terminal::TerminalSession,
    theme::Theme,
};
use crate::transport::{InProcessRuntime, NotificationStream};

const IDLE_RECAP_DELAY: Duration = Duration::from_secs(300);
const CURRENT_SESSION_OPTION: &str = "Current session";
const GLOBAL_DEFAULT_OPTION: &str = "Global default";
const FOLLOW_GLOBAL_DEFAULT_OPTION: &str = "Follow global default";

/// TUI entry point — called from main.rs.
pub(crate) async fn run(bootstrap_opts: BootstrapOptions) -> io::Result<()> {
    let runtime = InProcessRuntime::start_with(bootstrap_opts);
    let server_stream = runtime.subscribe_events();
    let mut terminal = match TerminalSession::enter() {
        Ok(terminal) => terminal,
        Err(error) => {
            runtime.shutdown().await;
            return Err(error);
        },
    };

    let result = run_tui_loop(&runtime, server_stream, &mut terminal).await;

    drop(terminal);
    runtime.shutdown().await;

    if let Some(reason) = result? {
        eprintln!("[TUI] exited abnormally: {reason}");
    }

    Ok(())
}

async fn run_tui_loop(
    runtime: &InProcessRuntime,
    mut server_stream: NotificationStream,
    terminal: &mut TerminalSession,
) -> io::Result<Option<String>> {
    let theme = Theme::detect();
    let mut app = App::new();

    let broker = EventBroker::new();
    let mut event_stream = EventStream::new(broker);

    // Streaming chunking policy
    let mut chunking_policy = AdaptiveChunkingPolicy::new();

    // Initial draw
    let panel = build_panel(&app, &theme);
    terminal.draw_frame(|frame| {
        render_panel(frame, &panel);
    })?;

    let commands = runtime.session_commands().await.map_err(io_error)?;
    refresh_extension_commands(&mut app, &commands).await;

    let mut exit_reason = None::<String>;
    let mut recap_deadline: Option<tokio::time::Instant> = None;

    loop {
        let dirty;
        let was_streaming = app.is_streaming;
        let recap_sleep = async {
            match recap_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            // Input events (keyboard, paste, resize/draw)
            event = event_stream.next() => {
                let Some(event) = event else {
                    exit_reason = Some("event stream ended".into());
                    break;
                };
                match event {
                    TuiEvent::Key(key) => {
                        if handle_key(key, &mut app, &commands, terminal).await? {
                            recap_deadline = None;
                        }
                    },
                    TuiEvent::Paste(text) => {
                        if let Some(attachment) = clipboard_image::read_image_attachment() {
                            if !app.composer.add_attachment(attachment) {
                                app.status_text = "Max 4 images".into();
                            }
                        } else {
                            let text = normalize_paste(&text);
                            app.composer.insert_paste(&text);
                        }
                    },
                    TuiEvent::Draw => {
                        app.content_width = viewport::content_width();
                    },
                }
                dirty = true;
            },
            // Runtime notifications
            notification = server_stream.recv() => {
                app.apply(&notification.map_err(io_error)?);
                for pending in server_stream.drain_pending() {
                    app.apply(&pending);
                }
                if was_streaming && !app.is_streaming && app.active_session_id.is_some() {
                    recap_deadline = Some(tokio::time::Instant::now() + IDLE_RECAP_DELAY);
                } else if app.is_streaming {
                    recap_deadline = None;
                }
                // Commit streaming lines
                let now = std::time::Instant::now();
                for ctrl in app.stream_states.values_mut() {
                    let output = run_commit_tick(&mut chunking_policy, Some(ctrl), now);
                    for line in output.lines {
                        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                        app.scrollback_queue.push(
                            store::transcript::ScrollbackEntry::AssistantStreamText {
                                text,
                            },
                        );
                    }
                }
                dirty = true;
            },
            () = recap_sleep => {
                recap_deadline = None;
                if !app.is_streaming
                    && let Some(sid) = app.active_session_id.clone()
                {
                    let commands = commands.clone();
                    tokio::spawn(async move {
                        if let Err(error) = commands.recap_session(&SessionId::from(sid), "idle").await {
                            tracing::debug!(%error, "auto-recap skipped");
                        }
                    });
                }
                dirty = false;
            },
        }

        if app.needs_extension_refresh {
            app.needs_extension_refresh = false;
            if app.active_session_id.is_some() {
                refresh_extension_commands(&mut app, &commands).await;
            }
        }

        if app.should_quit {
            break;
        }
        if dirty {
            // Session switch: clear old content before flushing new scrollback.
            if app.needs_terminal_reset {
                app.needs_terminal_reset = false;
                terminal.reset_for_session_switch()?;
            }
            // Flush scrollback entries into terminal native scrollback.
            let entries = std::mem::take(&mut app.scrollback_queue);
            terminal.flush_scrollback(entries, &theme)?;
            // Redraw the bottom panel (inline viewport).
            let panel = build_panel(&app, &theme);
            let panel_height = panel_total_height(&panel);
            terminal.draw_frame_with_height(panel_height, |frame| {
                render_panel(frame, &panel);
            })?;
        }
    }

    Ok(exit_reason)
}

async fn refresh_extension_commands(app: &mut App, commands: &SessionCommandService) {
    let working_dir = current_working_dir(app);
    let surface = commands.interactive_command_surface(&working_dir).await;
    app.apply_command_surface(surface);
}

fn current_working_dir(app: &App) -> String {
    if !app.working_dir.is_empty() {
        return app.working_dir.clone();
    }
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".into())
}

async fn ensure_session(app: &mut App, commands: &SessionCommandService) -> Option<SessionId> {
    if let Some(sid) = app.active_session_id.as_deref() {
        return Some(SessionId::from(sid.to_string()));
    }
    let wd = current_working_dir(app);
    match commands.create_session(wd, None).await {
        Ok(sid) => {
            app.active_session_id = Some(sid.to_string());
            Some(sid)
        },
        Err(error) => {
            app.show_error(&error.to_string());
            None
        },
    }
}

// ─── Key handling ─────────────────────────────────────────────────────────────

/// 返回 true 表示本次按键提交/切换了会话，需要重置空闲 recap 定时器。
async fn handle_key(
    key: crossterm::event::KeyEvent,
    app: &mut App,
    commands: &SessionCommandService,
    terminal: &mut TerminalSession,
) -> io::Result<bool> {
    if let Some(pending) = app.pending_tool_approval.clone() {
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(ApprovalDecision::AllowOnce),
            KeyCode::Char('n') | KeyCode::Char('N') => Some(ApprovalDecision::DenyOnce),
            _ => None,
        };
        if let Some(decision) = decision {
            if let Some(sid) = ensure_session(app, commands).await {
                match commands
                    .resolve_tool_approval(&sid, &pending.call_id, decision)
                    .await
                {
                    Ok(true) => {
                        app.status_text = format!("● Approval sent for {}", pending.tool_name);
                    },
                    Ok(false) => {
                        app.show_error(&format!(
                            "no pending approval for call_id {}",
                            pending.call_id
                        ));
                    },
                    Err(error) => app.show_error(&error.to_string()),
                }
            }
            app.pending_tool_approval = None;
            return Ok(false);
        }
    }

    // 本地 /model 选择器模式：拦截 Up/Down/Enter/Esc
    if app.ui_picker.is_some() {
        match key.code {
            KeyCode::Esc => {
                app.close_ui_picker();
                app.status_text = "Ready".into();
            },
            KeyCode::Up => {
                app.ui_picker_up();
            },
            KeyCode::Down => {
                app.ui_picker_down();
            },
            KeyCode::Enter => {
                if let Some((step, selected)) = app.ui_picker_accept() {
                    advance_model_picker(app, commands, step, selected).await;
                }
            },
            _ => {},
        }
        return Ok(false);
    }

    // Session picker 模式：拦截 Up/Down/Enter/Esc
    if app.session_picker.is_some() {
        match key.code {
            KeyCode::Esc => {
                app.close_session_picker();
            },
            KeyCode::Up => {
                app.session_picker_up();
            },
            KeyCode::Down => {
                app.session_picker_down();
            },
            KeyCode::Enter => {
                if let Some(sid) = app.session_picker_accept() {
                    if let Err(error) = commands.resume_session(&SessionId::from(sid)).await {
                        app.show_error(&error.to_string());
                    } else {
                        app.status_text = "Resuming session".into();
                    }
                    return Ok(true);
                }
            },
            _ => {},
        }
        return Ok(false);
    }

    // 任何非 Ctrl+C 的按键重置退出等待
    if !(key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) {
        app.reset_quit_pending();
    }

    let mut reset_recap = false;
    match key.code {
        KeyCode::Esc => {
            if app.is_streaming {
                if let Some(sid) = app.active_session_id.as_deref() {
                    if let Err(error) = commands.abort_session(&SessionId::from(sid)).await {
                        app.show_error(&error.to_string());
                    } else {
                        app.status_text = "Stopping turn".into();
                    }
                }
            } else if app.show_slash_palette {
                app.close_slash();
            }
        },
        KeyCode::Enter => {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                app.composer.insert_char('\n');
            } else if app.show_slash_palette {
                accept_slash_selection(app, commands).await?;
                reset_recap = true;
            } else {
                submit_current_input(app, commands).await?;
                reset_recap = true;
            }
        },
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) && !app.show_slash_palette => {
            dispatch_keybinding("shift+tab", app, commands).await?;
        },
        KeyCode::Tab if app.show_slash_palette => {
            complete_slash_selection(app);
        },
        // Shift+Tab（部分终端上报为 BackTab）
        KeyCode::BackTab => {
            dispatch_keybinding("shift+tab", app, commands).await?;
        },
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
            app.composer.delete_previous_word();
        },
        KeyCode::Backspace => {
            if app.composer.text().is_empty()
                && app.composer.cursor() == 0
                && app.composer.remove_last_attachment()
            {
                // removed pasted image
            } else {
                app.composer.backspace();
            }
            app.sync_slash_filter();
        },
        KeyCode::Delete => {
            app.composer.delete();
        },
        KeyCode::Left => {
            app.composer.move_left();
        },
        KeyCode::Right => {
            app.composer.move_right();
        },
        KeyCode::Home => {
            app.composer.move_home();
        },
        KeyCode::End => {
            app.composer.move_end();
        },
        KeyCode::Up => {
            if app.show_slash_palette {
                app.slash_move_up();
            } else if !app.composer.move_visual_up(terminal.composer_width()) {
                app.history_previous();
            }
        },
        KeyCode::Down => {
            if app.show_slash_palette {
                app.slash_move_down();
            } else if !app.composer.move_visual_down(terminal.composer_width()) {
                app.history_next();
            }
        },
        KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            match ch.to_ascii_lowercase() {
                'a' => {
                    app.composer.move_home();
                },
                'e' => {
                    app.composer.move_end();
                },
                'u' => {
                    app.composer.delete_before_cursor();
                },
                'k' => {
                    app.composer.delete_after_cursor();
                },
                'w' => {
                    app.composer.delete_previous_word();
                },
                'c' => {
                    app.handle_quit_request();
                },
                _ => {},
            }
        },
        KeyCode::PageUp => {
            // No-op in inline viewport mode (user scrolls with terminal native scroll).
        },
        KeyCode::PageDown => {
            // No-op in inline viewport mode.
        },
        KeyCode::Char(ch) => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                return Ok(false);
            }
            app.composer.insert_char(ch);
            app.sync_slash_filter();
        },
        _ => {},
    }
    Ok(reset_recap)
}

async fn accept_slash_selection(app: &mut App, commands: &SessionCommandService) -> io::Result<()> {
    let available = slash::filtered(&app.slash_filter, &app.extension_commands);
    let Some(spec) = available
        .get(app.slash_selected.min(available.len().saturating_sub(1)))
        .cloned()
    else {
        app.close_slash();
        return Ok(());
    };

    let cmd_name = spec.usage.split_whitespace().next().unwrap_or(&spec.usage);
    let argument = app
        .input_text()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");

    if spec.needs_argument && argument.is_empty() {
        app.set_input(format!("{cmd_name} "));
        return Ok(());
    }

    let full_input = if argument.is_empty() {
        cmd_name.to_string()
    } else {
        format!("{cmd_name} {argument}")
    };
    app.set_input(full_input);
    submit_current_input(app, commands).await
}

fn complete_slash_selection(app: &mut App) {
    let commands = slash::filtered(&app.slash_filter, &app.extension_commands);
    let Some(spec) = commands
        .get(app.slash_selected.min(commands.len().saturating_sub(1)))
        .cloned()
    else {
        return;
    };
    app.set_input(slash::command_line_for(&spec));
}

async fn submit_current_input(app: &mut App, commands: &SessionCommandService) -> io::Result<()> {
    if !app.composer.can_submit() {
        return Ok(());
    }
    let input = app.input_text().trim_end().to_string();

    if let Some(command) = slash::parse(&input, &app.extension_command_names) {
        let input = app.take_input();
        app.remember_input(&input);
        execute_slash_command(command, app, commands).await?;
        return Ok(());
    }

    if app.is_streaming {
        let input = app.take_input();
        if input.trim().is_empty() {
            return Ok(());
        }
        if !app.composer.attachments().is_empty() {
            app.status_text = "Injected text only; attachments kept until turn completes".into();
        } else {
            app.status_text = "Injected into active turn".into();
        }
        app.remember_input(&input);
        app.push_user(&input);
        if let Some(sid) = ensure_session(app, commands).await
            && let Err(error) = commands
                .inject_input(sid, UserInput::text_only(input))
                .await
        {
            app.show_error(&error.to_string());
        }
        return Ok(());
    }

    let attachments = app.composer.take_attachments();
    let input = app.take_input();
    app.remember_input(&input);
    app.push_user(&input);

    if let Some(sid) = ensure_session(app, commands).await
        && let Err(error) = commands
            .submit_interactive_input(
                sid,
                UserInput {
                    text: input,
                    attachments,
                },
            )
            .await
    {
        app.show_error(&error.to_string());
    }

    Ok(())
}

async fn execute_slash_command(
    command: SlashCommand,
    app: &mut App,
    commands: &SessionCommandService,
) -> io::Result<()> {
    match command {
        SlashCommand::New => {
            let working_dir = std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".into());
            match commands.create_session(working_dir, None).await {
                Ok(sid) => {
                    app.active_session_id = Some(sid.to_string());
                    app.status_text = "Creating session".into();
                },
                Err(error) => app.show_error(&error.to_string()),
            }
        },
        SlashCommand::Resume(session_id) => {
            if session_id.trim().is_empty() {
                match commands.list_sessions().await {
                    Ok(sessions) => {
                        app.apply_session_list(&sessions);
                        app.open_session_picker();
                    },
                    Err(error) => app.show_error(&error.to_string()),
                }
            } else {
                let sid = app.resolve_session_id(&session_id);
                if let Err(error) = commands.resume_session(&SessionId::from(sid)).await {
                    app.show_error(&error.to_string());
                } else {
                    app.status_text = "Resuming session".into();
                }
            }
        },
        SlashCommand::Model => {
            let _ = ensure_session(app, commands).await;
            start_model_picker(app);
        },
        SlashCommand::Quit => {
            app.should_quit = true;
        },
        SlashCommand::Help => {
            let mut lines = vec![
                "/new                 create a fresh session".into(),
                "/resume              resume a session (picker)".into(),
                "/resume <id>         resume a session by id".into(),
                "/model               select the active AI model".into(),
                "/help                show this help".into(),
                "/quit                exit astrcode".into(),
            ];
            for cmd in &app.extension_commands {
                let padding = if cmd.needs_argument { " <args>" } else { "" };
                lines.push(format!("/{}{}", cmd.name, padding));
            }
            app.push_message(MessageRole::System, "Help".into(), lines.join("\n"));
        },
        SlashCommand::Extension { name, arguments } => {
            if let Some(sid) = ensure_session(app, commands).await {
                app.status_text = "Executing command".into();
                if let Err(error) = commands
                    .invoke_interactive_command(sid, ParsedSlashCommand { name, arguments })
                    .await
                {
                    app.show_error(&error.to_string());
                }
            }
        },
    }
    Ok(())
}

/// 通过插件注册的 keybinding 表分发快捷键 → 执行对应的扩展命令。
async fn dispatch_keybinding(
    key_id: &str,
    app: &mut App,
    commands: &SessionCommandService,
) -> io::Result<()> {
    let found = keybinding::find_command_for_key(&app.keybindings, key_id)
        .map(|(command, arguments)| (command.to_string(), arguments.to_string()));
    if let Some((name, arguments)) = found
        && let Some(sid) = ensure_session(app, commands).await
        && let Err(error) = commands
            .invoke_interactive_command(sid, ParsedSlashCommand { name, arguments })
            .await
    {
        app.show_error(&error.to_string());
    }
    Ok(())
}

fn start_model_picker(app: &mut App) {
    app.open_ui_picker(
        ModelPickerStep::Target,
        "Select which scope to configure:".into(),
        vec![CURRENT_SESSION_OPTION.into(), GLOBAL_DEFAULT_OPTION.into()],
    );
}

async fn advance_model_picker(
    app: &mut App,
    commands: &SessionCommandService,
    step: ModelPickerStep,
    selected: String,
) {
    match step {
        ModelPickerStep::Target => {
            let target = match selected.as_str() {
                CURRENT_SESSION_OPTION => ModelPickerTarget::CurrentSession,
                GLOBAL_DEFAULT_OPTION => ModelPickerTarget::GlobalDefault,
                other => {
                    app.show_error(&format!("Invalid model target selection: {other}"));
                    return;
                },
            };
            if target == ModelPickerTarget::CurrentSession && app.active_session_id.is_none() {
                app.show_error("No active session for session-scoped model selection");
                return;
            }
            let snapshot = match commands.available_models() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    app.show_error(&error.to_string());
                    return;
                },
            };
            let mut options = snapshot.models;
            if target == ModelPickerTarget::CurrentSession {
                options.insert(0, FOLLOW_GLOBAL_DEFAULT_OPTION.into());
            }
            let prompt = match target {
                ModelPickerTarget::CurrentSession => "Select a model for the current session:",
                ModelPickerTarget::GlobalDefault => "Select a model for the global default:",
            };
            app.open_ui_picker(ModelPickerStep::Model { target }, prompt.into(), options);
        },
        ModelPickerStep::Model { target } => {
            let result = match target {
                ModelPickerTarget::CurrentSession => {
                    let Some(sid) = app.active_session_id.as_deref() else {
                        app.show_error("No active session for session-scoped model selection");
                        return;
                    };
                    let sid = SessionId::from(sid.to_string());
                    if selected == FOLLOW_GLOBAL_DEFAULT_OPTION {
                        commands
                            .configure_session_model(&sid, SessionModelTarget::InheritDefault)
                            .await
                            .map(|info| {
                                app.model_name = info.model_id.clone();
                                format!(
                                    "Current session model set to follow global default ({}/{}). \
                                     It will work for next turn.",
                                    info.profile_name, info.model_id
                                )
                            })
                    } else {
                        match parse_model_option(&selected) {
                            Ok((profile, model)) => commands
                                .configure_session_model(
                                    &sid,
                                    SessionModelTarget::Explicit(SessionModelOverride {
                                        profile_name: profile,
                                        model_id: model,
                                    }),
                                )
                                .await
                                .map(|info| {
                                    app.model_name = info.model_id.clone();
                                    format!(
                                        "Current session model set to {}/{}. It will work for \
                                         next turn.",
                                        info.profile_name, info.model_id
                                    )
                                }),
                            Err(msg) => {
                                app.show_error(&msg);
                                return;
                            },
                        }
                    }
                },
                ModelPickerTarget::GlobalDefault => match parse_model_option(&selected) {
                    Ok((profile, model)) => commands
                        .set_global_default_model(&profile, &model)
                        .await
                        .map(|()| {
                            format!(
                                "Global default model set to {}/{}. It will work for next turn.",
                                profile, model
                            )
                        }),
                    Err(msg) => {
                        app.show_error(&msg);
                        return;
                    },
                },
            };
            match result {
                Ok(content) => {
                    app.push_message(MessageRole::System, "model".into(), content);
                    app.status_text = "Ready".into();
                },
                Err(error) => app.show_error(&error.to_string()),
            }
        },
    }
}

fn parse_model_option(selected: &str) -> Result<(String, String), String> {
    let Some((profile, model)) = selected.split_once('/') else {
        return Err(format!("Invalid model selection: {selected}"));
    };
    if profile.is_empty() || model.is_empty() {
        return Err(format!("Invalid model selection: {selected}"));
    }
    Ok((profile.to_string(), model.to_string()))
}

// ─── Rendering ────────────────────────────────────────────────────────────────

/// Panel state built from App, then rendered into the Frame.
struct Panel {
    attachment_lines: Vec<ratatui::text::Line<'static>>,
    composer_lines: Vec<ratatui::text::Line<'static>>,
    slash_lines: Vec<ratatui::text::Line<'static>>,
    status_line: ratatui::text::Line<'static>,
    footer_line: ratatui::text::Line<'static>,
    cursor_col: u16,
    cursor_row: u16,
}

fn build_panel(app: &App, theme: &Theme) -> Panel {
    use ratatui::text::{Line, Span};
    use render::layout_visual_text;

    let width = app.content_width.max(1);

    let attachment_lines: Vec<Line<'static>> = app
        .composer
        .attachments()
        .iter()
        .enumerate()
        .map(|(index, att)| {
            let label = if att.filename.is_empty() {
                format!("图片 {}", index + 1)
            } else {
                att.filename.clone()
            };
            Line::from(vec![
                Span::styled("  ", theme.dim),
                Span::styled("▣ ", theme.popup_selected),
                Span::styled(label, theme.composer),
            ])
        })
        .collect();

    let vl = layout_visual_text(app.composer.text(), width, Some(app.composer.cursor()));
    let cursor_col = 2 + vl.cursor_column.unwrap_or(0) as u16;
    let cursor_row = (attachment_lines.len() as u16) + vl.cursor_row.unwrap_or(0) as u16;

    let composer_lines: Vec<Line<'static>> =
        if app.composer.text().is_empty() && attachment_lines.is_empty() {
            vec![Line::from(vec![
                Span::styled("> ", theme.assistant_label),
                Span::styled(
                    "Ask astrcode to inspect, edit, or explain...",
                    theme.composer_placeholder,
                ),
            ])]
        } else {
            vl.lines
                .into_iter()
                .enumerate()
                .map(|(idx, line)| {
                    let prefix = if idx == 0 { "> " } else { "  " };
                    Line::from(vec![
                        Span::styled(prefix, theme.assistant_label),
                        Span::styled(line, theme.composer),
                    ])
                })
                .collect()
        };

    let status_line = Line::from(Span::styled(format!("  {}", app.status_text), theme.dim));

    // Slash palette: 输入 / 时显示匹配的命令列表（滑动窗口）
    let slash_lines: Vec<Line<'static>> = if app.show_slash_palette {
        let commands = slash::filtered(&app.slash_filter, &app.extension_commands);
        let max_visible = 8usize;
        let total = commands.len();
        let selected = app.slash_selected.min(total.saturating_sub(1));

        // 滑动窗口：保证选中项始终可见
        let (window_start, window_end) =
            viewport::sliding_window_range(total, selected, max_visible);

        let mut lines: Vec<Line<'static>> = Vec::new();

        // 顶部溢出指示
        if window_start > 0 {
            lines.push(Line::from(Span::styled(
                format!("    ↑ {} more", window_start),
                theme.dim,
            )));
        }

        for (i, cmd) in commands[window_start..window_end].iter().enumerate() {
            let abs_i = window_start + i;
            let marker = if abs_i == selected { "▸" } else { " " };
            let desc = if cmd.description.chars().count() > 40 {
                let truncated: String = cmd.description.chars().take(39).collect();
                format!("{truncated}…")
            } else {
                cmd.description.clone()
            };
            if abs_i == selected {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {marker} /{:<16} ", cmd.name),
                        theme.popup_selected,
                    ),
                    Span::styled(desc, theme.popup_selected),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {marker} /"), theme.dim),
                    Span::styled(format!("{:<16} ", cmd.name), theme.body),
                    Span::styled(desc, theme.dim),
                ]));
            }
        }

        // 底部溢出指示
        if window_end < total {
            lines.push(Line::from(Span::styled(
                format!("    ↓ {} more", total - window_end),
                theme.dim,
            )));
        }

        lines
    } else if let Some(picker) = &app.ui_picker {
        // 服务端 UI picker 渲染（滑动窗口）
        let max_visible = 10usize;
        let total = picker.items.len();
        let selected = picker.selected.min(total.saturating_sub(1));
        let (window_start, window_end) =
            viewport::sliding_window_range(total, selected, max_visible);

        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(Span::styled(
            format!("  {} (↑↓ Enter Esc):", picker.message),
            theme.dim,
        )));
        if window_start > 0 {
            lines.push(Line::from(Span::styled(
                format!("    ↑ {} more", window_start),
                theme.dim,
            )));
        }
        for i in window_start..window_end {
            let item = &picker.items[i];
            let marker = if i == selected { "▸" } else { " " };
            let style = if i == selected {
                theme.popup_selected
            } else {
                theme.body
            };
            lines.push(Line::from(Span::styled(
                format!("  {marker} {item}"),
                style,
            )));
        }
        if window_end < total {
            lines.push(Line::from(Span::styled(
                format!("    ↓ {} more", total - window_end),
                theme.dim,
            )));
        }
        if total == 0 {
            lines.push(Line::from(Span::styled("    No options", theme.dim)));
        }
        lines
    } else if let Some(picker) = &app.session_picker {
        // Session picker 渲染（滑动窗口）
        let max_visible = 10usize;
        let total = picker.items.len();
        let selected = picker.selected.min(total.saturating_sub(1));
        let (window_start, window_end) =
            viewport::sliding_window_range(total, selected, max_visible);

        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(Span::styled(
            "  Select session (↑↓ Enter Esc):",
            theme.dim,
        )));
        // cwd 提示行：让用户清楚自己在看哪个目录的 session
        if !picker.cwd.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("    in {}", compact_path(&picker.cwd)),
                theme.dim,
            )));
        }
        if window_start > 0 {
            lines.push(Line::from(Span::styled(
                format!("    ↑ {} more", window_start),
                theme.dim,
            )));
        }
        let now = jiff::Timestamp::now();
        for i in window_start..window_end {
            let entry = &picker.items[i];
            let marker = if i == selected { "▸" } else { " " };
            let id_short = entry.session_id.get(..8).unwrap_or(&entry.session_id);
            let rel = store::session_picker::format_relative_time(&entry.last_active_at, now);
            // 时间列右对齐到 4 个字符宽，缺失时间用空格占位以保持对齐。
            let time_col = format!("{:>4}", rel);
            let prefix = format!("  {marker} {id_short}  ");
            let suffix = format!("  {}", entry.title);
            let style = if i == selected {
                theme.popup_selected
            } else {
                theme.body
            };
            lines.push(Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(time_col, theme.dim),
                Span::styled(suffix, style),
            ]));
        }
        if window_end < total {
            lines.push(Line::from(Span::styled(
                format!("    ↓ {} more", total - window_end),
                theme.dim,
            )));
        }
        if total == 0 {
            lines.push(Line::from(Span::styled(
                "    No other sessions in this project",
                theme.dim,
            )));
        }
        lines
    } else {
        Vec::new()
    };

    let session = app
        .active_session_id
        .as_deref()
        .map(|id| id.get(..8).unwrap_or(id))
        .unwrap_or("none");
    let model = if app.model_name.is_empty() {
        "model: pending"
    } else {
        &app.model_name
    };
    let cwd = if app.working_dir.is_empty() {
        "cwd pending".to_string()
    } else {
        compact_path(&app.working_dir)
    };
    let hints = if app.is_streaming {
        "Esc stop"
    } else {
        "Enter send · /help"
    };
    // 拼接插件注册的状态栏项（按 key 字母序，排除空值）
    let extension_status: String = app
        .status_items
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let footer_text = if extension_status.is_empty() {
        format!("  {model} · {cwd} · {session}   {hints}")
    } else {
        format!("  [{extension_status}] {model} · {cwd} · {session}   {hints}")
    };
    let footer_line = Line::from(Span::styled(footer_text, theme.footer));

    Panel {
        attachment_lines,
        composer_lines,
        slash_lines,
        status_line,
        footer_line,
        cursor_col,
        cursor_row,
    }
}

/// 计算 panel 需要的总行数（composer + slash palette + status + footer）。
fn panel_total_height(panel: &Panel) -> u16 {
    let attachments = panel.attachment_lines.len() as u16;
    let composer = panel.composer_lines.len().max(1) as u16;
    let slash = panel.slash_lines.len() as u16;
    let status = 1u16;
    let footer = 1u16;
    attachments + composer + slash + status + footer
}

fn render_panel(frame: &mut custom_terminal::Frame<'_>, panel: &Panel) {
    use ratatui::{
        layout::{Constraint, Direction, Layout},
        text::Text,
        widgets::Paragraph,
    };

    let area = frame.area();
    if area.height < 3 {
        return;
    }

    // Layout: [attachments(?), composer(N), slash_palette(?), status(1), footer(1)]
    let footer_height = 1u16;
    let status_height = 1u16;
    let slash_height = panel.slash_lines.len() as u16;
    let attachment_height = panel.attachment_lines.len() as u16;
    let composer_height = panel.composer_lines.len().max(1) as u16;

    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(attachment_height),
            Constraint::Length(composer_height),
            Constraint::Length(slash_height),
            Constraint::Length(status_height),
            Constraint::Length(footer_height),
        ])
        .split(area);

    let mut section = 0usize;
    if attachment_height > 0 {
        let attachment_text = Text::from(panel.attachment_lines.clone());
        frame.render_widget(Paragraph::new(attachment_text), layout[section]);
        section += 1;
    }

    // Composer
    let text = Text::from(panel.composer_lines.clone());
    frame.render_widget(Paragraph::new(text), layout[section]);

    // Cursor position within the composer area.
    let cx = layout[section].x
        + panel
            .cursor_col
            .min(layout[section].width.saturating_sub(1));
    let cy = layout[section].y
        + panel
            .cursor_row
            .saturating_sub(attachment_height)
            .min(layout[section].height.saturating_sub(1));
    frame.set_cursor_position((cx, cy));
    section += 1;

    // Slash palette
    if !panel.slash_lines.is_empty() {
        let slash_text = Text::from(panel.slash_lines.clone());
        frame.render_widget(Paragraph::new(slash_text), layout[section]);
        section += 1;
    }

    // Status
    frame.render_widget(Paragraph::new(panel.status_line.clone()), layout[section]);
    section += 1;

    // Footer
    frame.render_widget(Paragraph::new(panel.footer_line.clone()), layout[section]);
}

fn compact_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let parts: Vec<_> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 3 {
        return normalized;
    }
    let root = if normalized.contains(":/") {
        parts.first().copied().unwrap_or_default()
    } else if normalized.starts_with('/') {
        ""
    } else {
        parts.first().copied().unwrap_or_default()
    };
    let tail = &parts[parts.len().saturating_sub(2)..];
    if root.is_empty() {
        format!("/.../{}", tail.join("/"))
    } else {
        format!("{root}/.../{}", tail.join("/"))
    }
}

fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod render_perf_tests {
    use std::{
        io::{self, Write},
        time::Instant,
    };

    use ratatui::{
        backend::{Backend, ClearType, TestBackend, WindowSize},
        buffer::Cell,
        layout::{Position, Rect, Size},
    };

    use super::{
        app::{App, SessionEntry, SessionPicker},
        build_panel, custom_terminal,
        render::scrollback_entry_to_lines,
        render_panel,
        store::transcript::{Message, MessageBody, MessageRole, ScrollbackEntry},
        streaming::controller::StreamController,
        theme::Theme,
    };

    /// Headless backend combining `ratatui::backend::TestBackend` with an in-memory ANSI sink so
    /// `custom_terminal::Terminal::draw` runs the real double-buffer diff and ANSI emitter.
    struct BenchDrawBackend {
        inner: TestBackend,
        ansi_bytes: Vec<u8>,
    }

    impl BenchDrawBackend {
        fn new(width: u16, height: u16) -> Self {
            Self {
                inner: TestBackend::new(width, height),
                ansi_bytes: Vec::with_capacity(64 * 1024),
            }
        }
    }

    impl Write for BenchDrawBackend {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.ansi_bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Backend for BenchDrawBackend {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.inner
                .draw(content)
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.inner
                .hide_cursor()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.inner
                .show_cursor()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            self.inner
                .get_cursor_position()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            self.inner
                .set_cursor_position(position)
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn clear(&mut self) -> io::Result<()> {
            self.inner
                .clear()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            self.inner
                .clear_region(clear_type)
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn size(&self) -> io::Result<Size> {
            self.inner
                .size()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            self.inner
                .window_size()
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn flush(&mut self) -> io::Result<()> {
            Backend::flush(&mut self.inner).map_err(|e| io::Error::other(e.to_string()))
        }

        fn scroll_region_up(
            &mut self,
            region: std::ops::Range<u16>,
            line_count: u16,
        ) -> io::Result<()> {
            self.inner
                .scroll_region_up(region, line_count)
                .map_err(|e| io::Error::other(e.to_string()))
        }

        fn scroll_region_down(
            &mut self,
            region: std::ops::Range<u16>,
            line_count: u16,
        ) -> io::Result<()> {
            self.inner
                .scroll_region_down(region, line_count)
                .map_err(|e| io::Error::other(e.to_string()))
        }
    }

    fn median_ms(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    #[test]
    fn tui_render_perf_gate() {
        const VIEWPORT_FRAMES: usize = 500;
        const SCROLLBACK_TURNS: usize = 120;
        const STREAM_DELTAS: usize = 20_000;
        const WIDTH: u16 = 120;
        const HEIGHT: u16 = 40;
        const ATTEMPTS: usize = 3;

        // Release-mode CI budgets (ms) with 2.5x shared-runner headroom.
        const BUDGET_VIEWPORT_500_FRAMES_MS: f64 = 250.0;
        const BUDGET_SCROLLBACK_1200_ENTRIES_MS: f64 = 250.0;
        const BUDGET_STREAM_20K_DELTAS_MS: f64 = 250.0;

        let theme = Theme::detect();

        // 1. 500-frame viewport draw + cell diff with 1,000-entry session picker active.
        let mut app = App::new();
        app.content_width = (WIDTH as usize).saturating_sub(4);
        app.active_session_id = Some("bench-tui-session-12345678".to_owned());
        app.working_dir = "/workspace/astrcodey/crates/astrcode-cli".to_owned();
        app.model_name = "claude-sonnet-4-6".to_owned();
        app.is_streaming = true;
        app.status_text = "Streaming turn 42 (8 parallel tools)".to_owned();
        app.status_items
            .insert("mode".to_owned(), "Code".to_owned());
        app.session_picker = Some(SessionPicker {
            items: (0..1_000)
                .map(|idx| SessionEntry {
                    session_id: format!("sess-{idx:04}-abcdef01"),
                    title: format!("Refactor module {idx} and verify benchmarks"),
                    working_dir: "/workspace/astrcodey".to_owned(),
                    is_child: false,
                    last_active_at: "2026-12-07T00:00:00Z".to_owned(),
                })
                .collect(),
            selected: 0,
            cwd: "/workspace/astrcodey".to_owned(),
        });

        let mut viewport_samples = Vec::with_capacity(ATTEMPTS);
        let mut total_ansi_bytes = 0usize;
        for _ in 0..ATTEMPTS {
            let backend = BenchDrawBackend::new(WIDTH, HEIGHT);
            let mut terminal = custom_terminal::Terminal::with_options_and_cursor_position(
                backend,
                Position::new(0, HEIGHT - 16),
            )
            .unwrap();
            terminal.set_viewport_area(Rect::new(0, HEIGHT - 16, WIDTH, 16));
            let started = Instant::now();
            for frame_idx in 0..VIEWPORT_FRAMES {
                if let Some(picker) = app.session_picker.as_mut() {
                    picker.selected = frame_idx % picker.items.len();
                }
                let panel = build_panel(&app, &theme);
                terminal
                    .draw(|frame| {
                        render_panel(frame, &panel);
                    })
                    .unwrap();
            }
            viewport_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
            total_ansi_bytes = terminal.backend().ansi_bytes.len();
            assert!(total_ansi_bytes > 0, "viewport draw emitted no ANSI bytes");
        }
        let viewport_ms = median_ms(&mut viewport_samples);

        // 2. 1,200 scrollback entries (120 turns x 10 entries: user + markdown assistant + 8
        //    tools).
        let mut entries = Vec::with_capacity(SCROLLBACK_TURNS * 10);
        for turn in 0..SCROLLBACK_TURNS {
            entries.push(ScrollbackEntry::Message(Box::new(Message {
                role: MessageRole::User,
                label: "You".to_owned(),
                body: MessageBody::text(format!(
                    "Turn {turn}: inspect `crates/astrcode-session/src/turn_runner.rs` and fix \
                     edge case."
                )),
                is_streaming: false,
            })));
            for tool in 0..8 {
                entries.push(ScrollbackEntry::Message(Box::new(Message {
                    role: MessageRole::Tool,
                    label: "read".to_owned(),
                    body: MessageBody::text(format!(
                        "crates/astrcode-session/src/mod_{tool}.rs: 240 lines read (turn {turn})"
                    )),
                    is_streaming: false,
                })));
            }
            entries.push(ScrollbackEntry::Message(Box::new(Message {
                role: MessageRole::Assistant,
                label: "AstrCode".to_owned(),
                body: MessageBody::text(format!(
                    "## Summary (turn {turn})\n\nUpdated **compaction** boundary and \
                     verified:\n```rust\nassert!(retained.first().is_some());\n```\n- Checked \
                     `Arc::ptr_eq` sharing\n- Verified 0 orphan tool rows"
                )),
                is_streaming: false,
            })));
        }

        let mut scrollback_samples = Vec::with_capacity(ATTEMPTS);
        let mut rendered_lines = 0usize;
        for _ in 0..ATTEMPTS {
            let started = Instant::now();
            let mut line_count = 0usize;
            for entry in &entries {
                line_count += scrollback_entry_to_lines(entry, WIDTH, &theme).len();
            }
            scrollback_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
            rendered_lines = line_count;
            assert!(
                rendered_lines >= entries.len(),
                "scrollback produced fewer lines than entries"
            );
        }
        let scrollback_ms = median_ms(&mut scrollback_samples);

        // 3. 20,000 streaming text deltas through StreamController newline commit & wrap.
        let mut stream_samples = Vec::with_capacity(ATTEMPTS);
        let mut stream_lines = 0usize;
        for _ in 0..ATTEMPTS {
            let mut controller = StreamController::new(Some((WIDTH - 4) as usize));
            let started = Instant::now();
            let mut committed = 0usize;
            for idx in 0..STREAM_DELTAS {
                let delta = if idx % 16 == 15 {
                    "token_end.\n"
                } else {
                    "token "
                };
                if controller.push_delta(delta) {
                    committed += controller.state_mut().drain_all().len();
                }
            }
            committed += controller.finalize("").len();
            stream_samples.push(started.elapsed().as_secs_f64() * 1_000.0);
            stream_lines = committed;
            assert!(
                stream_lines >= STREAM_DELTAS / 16,
                "stream controller dropped committed lines: {stream_lines}"
            );
        }
        let stream_ms = median_ms(&mut stream_samples);

        println!("| TUI Benchmark | Measured | Budget (release) | Details |");
        println!("|---|---:|---:|---|");
        println!(
            "| tui/viewport-500-frames | {viewport_ms:.1} ms | {BUDGET_VIEWPORT_500_FRAMES_MS:.0} \
             ms | {VIEWPORT_FRAMES} frames ({:.3} ms/frame), {total_ansi_bytes} ANSI bytes |",
            viewport_ms / VIEWPORT_FRAMES as f64
        );
        println!(
            "| tui/scrollback-1200-entries | {scrollback_ms:.1} ms | \
             {BUDGET_SCROLLBACK_1200_ENTRIES_MS:.0} ms | {} entries -> {rendered_lines} lines |",
            entries.len()
        );
        println!(
            "| tui/stream-20k-deltas | {stream_ms:.1} ms | {BUDGET_STREAM_20K_DELTAS_MS:.0} ms | \
             {STREAM_DELTAS} deltas -> {stream_lines} lines |"
        );

        let enforce = std::env::var("ASTRCODE_TUI_BENCH_ENFORCE")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        if enforce {
            assert!(
                viewport_ms <= BUDGET_VIEWPORT_500_FRAMES_MS,
                "tui/viewport-500-frames {viewport_ms:.1} ms exceeded budget \
                 {BUDGET_VIEWPORT_500_FRAMES_MS:.0} ms"
            );
            assert!(
                scrollback_ms <= BUDGET_SCROLLBACK_1200_ENTRIES_MS,
                "tui/scrollback-1200-entries {scrollback_ms:.1} ms exceeded budget \
                 {BUDGET_SCROLLBACK_1200_ENTRIES_MS:.0} ms"
            );
            assert!(
                stream_ms <= BUDGET_STREAM_20K_DELTAS_MS,
                "tui/stream-20k-deltas {stream_ms:.1} ms exceeded budget \
                 {BUDGET_STREAM_20K_DELTAS_MS:.0} ms"
            );
        }
    }
}
