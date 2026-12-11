//! Core TUI application state, modal definitions, hit-testing geometry, and git/context helpers.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    time::{Duration, Instant},
};

use ratatui::layout::Rect;

use crate::tui::{
    commands::{RegisteredKeybinding, SlashCommandSpec},
    composer::Composer,
    theme::{ComposerVisualMode, ThemeKind},
    transcript::{NoticeTone, ThinkingVisibility, ToolDensity, TranscriptStore},
    view::TranscriptRenderCache,
};

const TOAST_DURATION: Duration = Duration::from_secs(3);

/// Session item displayed in the searchable `/resume` picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionEntry {
    pub(crate) session_id: String,
    pub(crate) title: String,
    pub(crate) working_dir: String,
    pub(crate) is_child: bool,
    pub(crate) last_active_at: Option<String>,
}

/// Ephemeral bottom-bar notification that auto-expires without cluttering the transcript.
#[derive(Debug, Clone)]
pub(crate) struct ToastMessage {
    pub(crate) text: String,
    pub(crate) tone: NoticeTone,
    pub(crate) expires_at: Instant,
}

/// Pending tool approval modal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalModal {
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) prompt: String,
    pub(crate) rule_key: Option<String>,
    pub(crate) arguments_preview: String,
    /// `0` = Allow once, `1` = Always allow, `2` = Deny once, `3` = Always deny.
    pub(crate) selected: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelScope {
    CurrentSession,
    GlobalDefault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelPickerState {
    SelectScope {
        selected: usize,
    },
    SelectModel {
        scope: ModelScope,
        options: Vec<String>,
        query: String,
        selected: usize,
    },
}

/// Active full-focus modal overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveModal {
    Approval(ApprovalModal),
    CommandPalette {
        query: String,
        selected: usize,
    },
    SessionPicker {
        query: String,
        selected: usize,
        show_all_projects: bool,
    },
    ModelPicker(ModelPickerState),
    Settings {
        selected: usize,
    },
    Help,
}

/// Clickable region inside the rendered frame for mouse hit-testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FoldHitRegion {
    pub(crate) rect: Rect,
    pub(crate) entry_index: usize,
}

/// Recorded geometry from the latest rendered frame.
#[derive(Debug, Default, Clone)]
pub(crate) struct FrameHitRegions {
    pub(crate) jump_to_latest_pill: Option<Rect>,
    pub(crate) fold_targets: Vec<FoldHitRegion>,
    pub(crate) attachment_chips: Vec<(Rect, usize)>,
}

/// Complete state of the Grok-style interactive TUI.
pub(crate) struct AppState {
    pub(crate) active_session_id: Option<String>,
    pub(crate) working_dir: String,
    pub(crate) git_branch: Option<String>,
    pub(crate) model_name: String,
    pub(crate) is_streaming: bool,
    pub(crate) status_text: String,
    pub(crate) tick: u64,
    pub(crate) should_quit: bool,
    pub(crate) quit_armed_at: Option<Instant>,

    // Context utilization meter (populated from TokenUsageRecorded).
    pub(crate) context_used_tokens: u64,
    pub(crate) context_window_tokens: u64,

    // Structured transcript & pager scroll state.
    pub(crate) transcript: TranscriptStore,
    pub(crate) render_cache: TranscriptRenderCache,
    /// Number of visual lines scrolled upward from the bottom (`0` = pinned to latest).
    pub(crate) scroll_offset_from_bottom: usize,
    pub(crate) total_rendered_lines: usize,
    pub(crate) viewport_height: usize,
    pub(crate) hit_regions: FrameHitRegions,

    // Multi-line composer & inline slash popup.
    pub(crate) composer: Composer,
    pub(crate) slash_open: bool,
    pub(crate) slash_selected: usize,

    // View & interaction preferences.
    pub(crate) theme: ThemeKind,
    pub(crate) tool_density: ToolDensity,
    pub(crate) thinking_visibility: ThinkingVisibility,
    pub(crate) mouse_capture: bool,

    // Modals & transient feedback.
    pub(crate) modal: Option<ActiveModal>,
    pub(crate) pending_approvals: VecDeque<ApprovalModal>,
    pub(crate) toast: Option<ToastMessage>,

    // Runtime extension surface & session/subagent registries.
    pub(crate) extension_commands: Vec<SlashCommandSpec>,
    pub(crate) extension_command_names: HashSet<String>,
    pub(crate) keybindings: Vec<RegisteredKeybinding>,
    pub(crate) needs_extension_refresh: bool,
    pub(crate) available_sessions: Vec<SessionEntry>,
    pub(crate) child_session_map: HashMap<String, String>,
    pub(crate) tool_names: HashMap<String, String>,
}

impl AppState {
    pub(crate) fn new() -> Self {
        let working_dir = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let git_branch = detect_git_branch(Path::new(&working_dir));

        let composer = Composer::default();

        Self {
            active_session_id: None,
            working_dir,
            git_branch,
            model_name: String::new(),
            is_streaming: false,
            status_text: "Starting runtime…".to_string(),
            tick: 0,
            should_quit: false,
            quit_armed_at: None,
            context_used_tokens: 0,
            context_window_tokens: 0,
            transcript: TranscriptStore::default(),
            render_cache: TranscriptRenderCache::default(),
            scroll_offset_from_bottom: 0,
            total_rendered_lines: 0,
            viewport_height: 0,
            hit_regions: FrameHitRegions::default(),
            composer,
            slash_open: false,
            slash_selected: 0,
            theme: ThemeKind::detect(),
            tool_density: ToolDensity::Compact,
            thinking_visibility: ThinkingVisibility::Collapsed,
            mouse_capture: true,
            modal: None,
            pending_approvals: VecDeque::new(),
            toast: None,
            extension_commands: Vec::new(),
            extension_command_names: HashSet::new(),
            keybindings: Vec::new(),
            needs_extension_refresh: false,
            available_sessions: Vec::new(),
            child_session_map: HashMap::new(),
            tool_names: HashMap::new(),
        }
    }

    pub(crate) fn set_working_dir(&mut self, dir: String) {
        if self.working_dir != dir {
            self.git_branch = detect_git_branch(Path::new(&dir));
            self.composer.invalidate_workspace_files();
            self.working_dir = dir;
        }
    }

    /// Shows `approval` immediately when no modal is open; otherwise queues it in FIFO order so
    /// concurrent tool approvals or open utility modals never overwrite each other.
    pub(crate) fn enqueue_approval(&mut self, approval: ApprovalModal) {
        let already_active = matches!(
            &self.modal,
            Some(ActiveModal::Approval(current)) if current.call_id == approval.call_id
        );
        let already_queued = self
            .pending_approvals
            .iter()
            .any(|queued| queued.call_id == approval.call_id);
        if already_active || already_queued {
            return;
        }
        if self.modal.is_none() {
            self.modal = Some(ActiveModal::Approval(approval));
        } else {
            self.pending_approvals.push_back(approval);
        }
    }

    /// Removes `call_id` from the active modal or approval queue and promotes the next pending
    /// approval if the active approval modal was cleared.
    pub(crate) fn resolve_approval_modal(&mut self, call_id: &str) {
        self.pending_approvals
            .retain(|queued| queued.call_id != call_id);
        if matches!(
            &self.modal,
            Some(ActiveModal::Approval(modal)) if modal.call_id == call_id
        ) {
            self.modal = self
                .pending_approvals
                .pop_front()
                .map(ActiveModal::Approval);
        }
    }

    /// Promotes the next queued approval modal when no other modal is currently open.
    pub(crate) fn promote_pending_approval(&mut self) {
        if self.modal.is_none()
            && let Some(next) = self.pending_approvals.pop_front()
        {
            self.status_text = format!("Approval required · {}", next.tool_name);
            self.modal = Some(ActiveModal::Approval(next));
        }
    }

    pub(crate) fn composer_visual_mode(&self) -> ComposerVisualMode {
        if matches!(self.modal, Some(ActiveModal::Approval(_))) {
            ComposerVisualMode::Approval
        } else if self.slash_open {
            ComposerVisualMode::Command
        } else if self.is_streaming {
            ComposerVisualMode::Streaming
        } else {
            ComposerVisualMode::Idle
        }
    }

    pub(crate) fn show_toast(&mut self, text: impl Into<String>, tone: NoticeTone) {
        self.toast = Some(ToastMessage {
            text: text.into(),
            tone,
            expires_at: Instant::now() + TOAST_DURATION,
        });
    }

    pub(crate) fn expire_toast(&mut self) -> bool {
        if let Some(toast) = &self.toast
            && Instant::now() >= toast.expires_at
        {
            self.toast = None;
            return true;
        }
        false
    }

    pub(crate) fn show_error(&mut self, message: impl Into<String>) {
        let msg = message.into();
        self.transcript
            .push_notice("Error", msg.clone(), NoticeTone::Error);
        self.status_text = "Error".to_string();
        self.show_toast(msg, NoticeTone::Error);
    }

    pub(crate) fn sync_slash_popup(&mut self) {
        let text = self.composer.text();
        let should_open = text.starts_with('/') && !text.contains('\n');
        self.slash_open = should_open;
        if !should_open {
            self.slash_selected = 0;
        }
    }

    pub(crate) fn slash_query(&self) -> &str {
        self.composer
            .text()
            .strip_prefix('/')
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        let max_offset = self
            .total_rendered_lines
            .saturating_sub(self.viewport_height.max(1));
        self.scroll_offset_from_bottom = self
            .scroll_offset_from_bottom
            .saturating_add(lines)
            .min(max_offset);
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        self.scroll_offset_from_bottom = self.scroll_offset_from_bottom.saturating_sub(lines);
    }

    pub(crate) fn jump_to_latest(&mut self) {
        self.scroll_offset_from_bottom = 0;
    }

    pub(crate) fn is_scrolled_up(&self) -> bool {
        self.scroll_offset_from_bottom > 0
    }

    pub(crate) fn context_usage_percent(&self) -> Option<u8> {
        if self.context_window_tokens == 0 || self.context_used_tokens == 0 {
            return None;
        }
        let pct = self
            .context_used_tokens
            .saturating_mul(100)
            .checked_div(self.context_window_tokens)
            .unwrap_or(0)
            .min(100);
        u8::try_from(pct).ok()
    }

    pub(crate) fn short_working_dir(&self) -> String {
        let path = Path::new(&self.working_dir);
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && !name.is_empty()
        {
            return name.to_string();
        }
        self.working_dir.clone()
    }

    pub(crate) fn resolve_session_id(&self, prefix_or_id: &str) -> String {
        let needle = prefix_or_id.trim();
        self.available_sessions
            .iter()
            .find(|s| s.session_id == needle || s.session_id.starts_with(needle))
            .map(|s| s.session_id.clone())
            .unwrap_or_else(|| needle.to_string())
    }

    pub(crate) fn filtered_sessions(
        &self,
        query: &str,
        show_all_projects: bool,
    ) -> Vec<&SessionEntry> {
        let needle = query.trim().to_ascii_lowercase();
        let norm_cwd = normalize_dir(&self.working_dir);
        self.available_sessions
            .iter()
            .filter(|entry| !entry.is_child)
            .filter(|entry| {
                show_all_projects
                    || norm_cwd.is_empty()
                    || normalize_dir(&entry.working_dir) == norm_cwd
            })
            .filter(|entry| {
                needle.is_empty()
                    || entry.title.to_ascii_lowercase().contains(&needle)
                    || entry.session_id.to_ascii_lowercase().contains(&needle)
                    || entry.working_dir.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }
}

/// Reads the current git branch or detached short SHA directly from `.git/HEAD`
/// without spawning an external process.
pub(crate) fn detect_git_branch(start_dir: &Path) -> Option<String> {
    let mut current = Some(start_dir);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            // Worktree `.git` file contains `gitdir: <path>`.
            std::fs::read_to_string(&dot_git).ok().and_then(|content| {
                content
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("gitdir:"))
                    .map(|raw| {
                        let target = Path::new(raw.trim());
                        if target.is_absolute() {
                            target.join("HEAD")
                        } else {
                            dir.join(target).join("HEAD")
                        }
                    })
            })
        } else {
            None
        };

        if let Some(head_path) = head_path
            && let Ok(head) = std::fs::read_to_string(head_path)
        {
            let trimmed = head.trim();
            if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
                return Some(branch.to_string());
            }
            if let Some(short) = trimmed.get(..7) {
                return Some(short.to_string());
            }
        }
        current = dir.parent();
    }
    None
}

/// Formats token count compactly (e.g., `18.4k`, `1.2M`, `850`).
pub(crate) fn format_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

fn normalize_dir(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_usage_percent_clamps_cleanly() {
        let mut state = AppState::new();
        assert_eq!(state.context_usage_percent(), None);
        state.context_used_tokens = 50_000;
        state.context_window_tokens = 200_000;
        assert_eq!(state.context_usage_percent(), Some(25));
        state.context_used_tokens = 250_000;
        assert_eq!(state.context_usage_percent(), Some(100));
    }

    #[test]
    fn scroll_bounds_respect_viewport_and_total_lines() {
        let mut state = AppState::new();
        state.total_rendered_lines = 100;
        state.viewport_height = 25;
        state.scroll_up(200);
        assert_eq!(state.scroll_offset_from_bottom, 75);
        state.scroll_down(30);
        assert_eq!(state.scroll_offset_from_bottom, 45);
        state.jump_to_latest();
        assert!(!state.is_scrolled_up());
    }

    #[test]
    fn detects_git_branch_in_repo_or_worktree() {
        let cwd = std::env::current_dir().unwrap();
        let branch = detect_git_branch(&cwd);
        assert!(branch.is_some());
    }
}
