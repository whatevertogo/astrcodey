//! Full-screen Grok-style interactive TUI.
//!
//! Architecture:
//! - Alternate-screen mouse-interactive pager with synchronized frame updates (`CSI ?2026`) and OSC
//!   9;4 terminal tab progress indicators.
//! - Structured transcript store (`transcript.rs`) with clickable foldable tool cards, live diffs,
//!   collapsible thinking blocks, and streaming Markdown (`markdown.rs`).
//! - Pure runtime reducer (`events.rs`) + modal/key/mouse action dispatcher (`actions.rs`)
//!   + explicit named layout renderer (`view.rs` & `overlays.rs`).

mod actions;
mod clipboard;
mod commands;
mod composer;
mod events;
mod markdown;
mod overlays;
mod state;
mod theme;
mod transcript;
mod view;

use std::{
    io::{self, Stdout, Write},
    time::Duration,
};

use astrcode_core::types::SessionId;
use astrcode_runtime::{BootstrapOptions, SessionCommandService};
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event as CrosstermEvent, EventStream,
    },
    execute,
    terminal::{
        BeginSynchronizedUpdate, DisableLineWrap, EnableLineWrap, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use self::{
    actions::{
        ActionOutcome, handle_key_event, handle_mouse_event, handle_paste_event,
        refresh_command_surface,
    },
    events::apply_runtime_event,
    state::AppState,
};
use crate::transport::{ClientError, InProcessRuntime, NotificationStream, StreamError};

const ANIMATION_TICK_INTERVAL: Duration = Duration::from_millis(80);
const IDLE_RECAP_DELAY: Duration = Duration::from_secs(300);

/// OSC 9;4 indeterminate progress on / off (Windows Terminal, Ghostty, iTerm2, ConEmu).
const OSC_PROGRESS_INDETERMINATE: &str = "\x1b]9;4;3;0\x07";
const OSC_PROGRESS_CLEAR: &str = "\x1b]9;4;0;0\x07";

/// TUI entry point invoked by `main.rs`.
pub(crate) async fn run(bootstrap_opts: BootstrapOptions) -> io::Result<()> {
    let runtime = InProcessRuntime::start_with(bootstrap_opts);
    // Subscribe BEFORE awaiting bootstrap so startup notifications/errors are never lost.
    let server_stream = runtime.subscribe_events();

    let mut terminal = match TerminalSession::enter() {
        Ok(term) => term,
        Err(err) => {
            runtime.shutdown().await;
            return Err(err);
        },
    };

    let result = run_loop(&runtime, server_stream, &mut terminal).await;

    // Lifecycle invariant: restore terminal BEFORE shutting down runtime so shutdown logs
    // or errors never corrupt alternate-screen state.
    drop(terminal);
    runtime.shutdown().await;

    if let Some(reason) = result? {
        eprintln!("[TUI] exited: {reason}");
    }
    Ok(())
}

/// RAII owner for raw mode, alternate screen, bracketed paste, mouse capture, and OSC progress.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse_enabled: bool,
    progress_active: bool,
}

impl TerminalSession {
    fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            DisableLineWrap,
            cursor::Hide
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }

        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_best_effort();
                return Err(err);
            },
        };

        Ok(Self {
            terminal,
            mouse_enabled: true,
            progress_active: false,
        })
    }

    fn draw(&mut self, state: &mut AppState) -> io::Result<()> {
        let _ = execute!(self.terminal.backend_mut(), BeginSynchronizedUpdate);
        let res = self
            .terminal
            .draw(|frame| {
                view::render_frame(frame, state);
            })
            .map(|_| ());
        let _ = execute!(self.terminal.backend_mut(), EndSynchronizedUpdate);
        res
    }

    fn set_mouse_capture(&mut self, enabled: bool) {
        if self.mouse_enabled == enabled {
            return;
        }
        self.mouse_enabled = enabled;
        if enabled {
            let _ = execute!(self.terminal.backend_mut(), EnableMouseCapture);
        } else {
            let _ = execute!(self.terminal.backend_mut(), DisableMouseCapture);
        }
    }

    fn set_progress_active(&mut self, active: bool) {
        if self.progress_active == active {
            return;
        }
        self.progress_active = active;
        let seq = if active {
            OSC_PROGRESS_INDETERMINATE
        } else {
            OSC_PROGRESS_CLEAR
        };
        let _ = self.terminal.backend_mut().write_all(seq.as_bytes());
        let _ = self.terminal.backend_mut().flush();
    }

    fn composer_inner_width(&self) -> usize {
        self.terminal
            .size()
            .map(|sz| (sz.width as usize).saturating_sub(6).max(8))
            .unwrap_or(74)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.set_progress_active(false);
        restore_terminal_best_effort();
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal_best_effort();
        previous(info);
    }));
}

fn restore_terminal_best_effort() {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(OSC_PROGRESS_CLEAR.as_bytes());
    let _ = execute!(
        stdout,
        EndSynchronizedUpdate,
        EnableLineWrap,
        DisableMouseCapture,
        DisableBracketedPaste,
        cursor::Show,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    let _ = stdout.flush();
}

async fn run_loop(
    runtime: &InProcessRuntime,
    mut server_stream: NotificationStream,
    terminal: &mut TerminalSession,
) -> io::Result<Option<String>> {
    let mut state = AppState::new();
    terminal.draw(&mut state)?;

    let commands = runtime
        .session_commands()
        .await
        .map_err(client_error_to_io)?;
    refresh_command_surface(&mut state, &commands).await;
    terminal.draw(&mut state)?;

    let mut term_events = EventStream::new();
    let mut tick_interval = tokio::time::interval(ANIMATION_TICK_INTERVAL);
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut recap_deadline: Option<tokio::time::Instant> = None;
    let mut exit_reason: Option<String> = None;
    let mut workspace_scan: Option<(String, tokio::task::JoinHandle<Vec<String>>)> = None;

    loop {
        let mut dirty = false;
        let was_streaming = state.is_streaming;

        // Lazily scan workspace files off the UI thread only when an `@` mention is active.
        if state.composer.active_mention().is_some()
            && state.composer.needs_workspace_scan(&state.working_dir)
        {
            let needs_spawn = workspace_scan
                .as_ref()
                .is_none_or(|(dir, _)| dir != &state.working_dir);
            if needs_spawn {
                if let Some((_, old_handle)) = workspace_scan.take() {
                    old_handle.abort();
                }
                let scan_dir = state.working_dir.clone();
                let scan_path = std::path::PathBuf::from(&scan_dir);
                let handle =
                    tokio::task::spawn_blocking(move || composer::scan_workspace_files(&scan_path));
                workspace_scan = Some((scan_dir, handle));
            }
        }

        let mut clear_workspace_scan = false;
        let recap_sleep = async {
            match recap_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        let workspace_scan_fut = async {
            match workspace_scan.as_mut() {
                Some((dir, handle)) => (dir.clone(), handle.await),
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            (scanned_dir, scan_result) = workspace_scan_fut => {
                clear_workspace_scan = true;
                match scan_result {
                    Ok(files) if scanned_dir == state.working_dir => {
                        state.composer.set_workspace_files(scanned_dir, files);
                        dirty = true;
                    },
                    Ok(_) => {},
                    Err(error) => {
                        tracing::warn!(%error, "workspace file scan task failed");
                    },
                }
            }
            maybe_input = term_events.next() => {
                match maybe_input {
                    Some(Ok(event)) => {
                        let outcome = handle_terminal_event(
                            event,
                            &mut state,
                            &commands,
                            terminal,
                        ).await;
                        if let Some(enabled) = outcome.mouse_capture_changed {
                            terminal.set_mouse_capture(enabled);
                        }
                        if outcome.reset_recap_timer {
                            recap_deadline = Some(tokio::time::Instant::now() + IDLE_RECAP_DELAY);
                        }
                        dirty = true;
                    },
                    Some(Err(err)) => {
                        exit_reason = Some(format!("terminal input error: {err}"));
                        break;
                    },
                    None => break,
                }
            }
            runtime_event = server_stream.recv() => {
                match runtime_event {
                    Ok(ev) => {
                        apply_runtime_event(&mut state, &ev);
                        // Coalesce any buffered events before repainting for zero-flicker streaming.
                        for extra in server_stream.drain_pending() {
                            apply_runtime_event(&mut state, &extra);
                        }
                        if state.needs_extension_refresh {
                            refresh_command_surface(&mut state, &commands).await;
                        }
                        dirty = true;
                    },
                    Err(StreamError::Lagged { skipped }) => {
                        tracing::warn!(skipped, "TUI notification stream lagged");
                        state.show_toast(
                            format!("Skipped {skipped} rapid events; synced to latest"),
                            transcript::NoticeTone::Warning,
                        );
                        dirty = true;
                    },
                    Err(StreamError::Disconnected) => {
                        exit_reason = Some("runtime event stream disconnected".to_string());
                        break;
                    },
                }
            }
            _ = tick_interval.tick() => {
                let toast_expired = state.expire_toast();
                let needs_spinner = state.is_streaming || state.transcript.active_tool_count() > 0;
                if needs_spinner {
                    state.tick = state.tick.wrapping_add(1);
                    dirty = true;
                } else if toast_expired {
                    dirty = true;
                }
            }
            _ = recap_sleep => {
                recap_deadline = None;
                if !state.is_streaming
                    && let Some(sid) = state.active_session_id.clone()
                {
                    let _ = commands.recap_session(&SessionId::from(sid), "idle").await;
                }
            }
        }
        if clear_workspace_scan {
            workspace_scan = None;
        }

        // Update terminal progress bar & idle recap schedule when streaming state transitions.
        terminal.set_progress_active(state.is_streaming);
        if was_streaming && !state.is_streaming {
            recap_deadline = Some(tokio::time::Instant::now() + IDLE_RECAP_DELAY);
        } else if state.is_streaming {
            recap_deadline = None;
        }

        if state.should_quit {
            break;
        }

        if dirty {
            terminal.draw(&mut state)?;
        }
    }

    if let Some((_, handle)) = workspace_scan {
        handle.abort();
    }

    Ok(exit_reason)
}

async fn handle_terminal_event(
    event: CrosstermEvent,
    state: &mut AppState,
    commands: &SessionCommandService,
    terminal: &TerminalSession,
) -> ActionOutcome {
    match event {
        CrosstermEvent::Key(key) => {
            handle_key_event(key, state, commands, terminal.composer_inner_width()).await
        },
        CrosstermEvent::Mouse(mouse) => handle_mouse_event(mouse, state),
        CrosstermEvent::Paste(text) => {
            handle_paste_event(&text, state);
            ActionOutcome::default()
        },
        CrosstermEvent::Resize(_, _) => ActionOutcome::default(),
        CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => ActionOutcome::default(),
    }
}

fn client_error_to_io(err: ClientError) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::tui::{
        state::{ActiveModal, ApprovalModal, ModelPickerState, SessionEntry},
        theme::ThemeKind,
        transcript::{
            ChildAgentStep, DiffData, NoticeTone, ThinkingVisibility, ToolDensity, ToolStatus,
        },
    };

    fn render_to_string(state: &mut AppState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                view::render_frame(frame, state);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_welcome_banner_in_night_and_day_themes() {
        for theme in [ThemeKind::GrokNight, ThemeKind::GrokDay] {
            let mut state = AppState::new();
            state.theme = theme;
            state.model_name = "grok-code-fast".into();
            let rendered = render_to_string(&mut state, 100, 30);
            assert!(rendered.contains("astrcode"));
            assert!(rendered.contains("grok-code-fast"));
            assert!(rendered.contains("Ctrl+P"));
        }
    }

    #[test]
    fn renders_transcript_with_thinking_diff_and_click_fold_hit_testing() {
        let mut state = AppState::new();
        state.model_name = "grok-code".into();
        state.context_used_tokens = 24_000;
        state.context_window_tokens = 200_000;
        state.tool_density = ToolDensity::Compact;
        state.thinking_visibility = ThinkingVisibility::Collapsed;

        state
            .transcript
            .push_user("Fix the layout bug".into(), vec!["screen.png".into()]);
        state.transcript.push_completed_assistant(
            "m1".into(),
            "Let me inspect view.rs carefully.".into(),
            "## Summary\n\nReplaced conditional offsets with `Layout::vertical`.".into(),
        );
        let card = state.transcript.ensure_tool_mut(
            "c1",
            "edit",
            "crates/astrcode-cli/src/tui/view.rs".into(),
        );
        card.status = ToolStatus::Completed;
        card.duration_ms = Some(48);
        card.diff = Some(DiffData {
            text: "--- a/view.rs\n+++ b/view.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
            insertions: 1,
            deletions: 1,
        });
        card.child_steps.push(ChildAgentStep {
            tool_name: "grep".into(),
            summary: "3 matches".into(),
            failed: false,
        });

        let rendered = render_to_string(&mut state, 100, 32);
        assert!(rendered.contains("24.0k/200.0k (12%)"));
        assert!(rendered.contains("Thinking"));
        assert!(rendered.contains("Edit"));
        assert!(rendered.contains("+1 -1"));
        assert!(rendered.contains("Summary"));

        // Click on the recorded Thinking hit region to expand reasoning.
        let thinking_hit = state
            .hit_regions
            .fold_targets
            .iter()
            .find(|h| h.entry_index == 1)
            .copied()
            .expect("thinking fold hit target should be recorded");
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: thinking_hit.rect.x + 2,
                row: thinking_hit.rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
        );
        let after_click = render_to_string(&mut state, 100, 32);
        assert!(after_click.contains("Let me inspect view.rs carefully."));
    }

    #[test]
    fn renders_all_modals_and_inline_popups_cleanly() {
        let mut state = AppState::new();
        state.available_sessions.push(SessionEntry {
            session_id: "abcdef123456".into(),
            title: "Rewrite TUI".into(),
            working_dir: state.working_dir.clone(),
            is_child: false,
            last_active_at: Some("2026-12-07T17:00:00Z".into()),
        });

        let modals = vec![
            ActiveModal::Approval(ApprovalModal {
                call_id: "c1".into(),
                tool_name: "shell".into(),
                prompt: "Run cargo test?".into(),
                rule_key: Some("shell:cargo".into()),
                arguments_preview: "{\"command\":\"cargo test\"}".into(),
                selected: 0,
            }),
            ActiveModal::CommandPalette {
                query: "th".into(),
                selected: 0,
            },
            ActiveModal::SessionPicker {
                query: String::new(),
                selected: 0,
                show_all_projects: false,
            },
            ActiveModal::ModelPicker(ModelPickerState::SelectScope { selected: 0 }),
            ActiveModal::Settings { selected: 1 },
            ActiveModal::Help,
        ];

        for modal in modals {
            state.modal = Some(modal);
            let frame_text = render_to_string(&mut state, 96, 28);
            assert!(!frame_text.trim().is_empty());
        }

        // Slash popup above composer.
        state.modal = None;
        state.composer.set_text("/th".into());
        state.sync_slash_popup();
        let slash_frame = render_to_string(&mut state, 96, 28);
        assert!(slash_frame.contains("Commands"));
        assert!(slash_frame.contains("/theme"));
    }

    #[test]
    fn tiny_terminal_and_scrolled_jump_pill_do_not_panic() {
        let mut state = AppState::new();
        let tiny = render_to_string(&mut state, 20, 5);
        assert!(tiny.contains("Resize terminal"));

        for i in 0..30 {
            state.transcript.push_notice(
                format!("Notice {i}"),
                format!("Line content {i}"),
                NoticeTone::Info,
            );
        }
        let _ = render_to_string(&mut state, 80, 20);
        state.scroll_up(10);
        let scrolled = render_to_string(&mut state, 80, 20);
        assert!(scrolled.contains("Jump to latest"));

        let pill = state
            .hit_regions
            .jump_to_latest_pill
            .expect("jump pill hit region should exist");
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pill.x + 1,
                row: pill.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
        );
        assert!(!state.is_scrolled_up());
    }
}
