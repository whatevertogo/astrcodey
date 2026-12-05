//! App: main state machine.
//!
//! Owns session state, scrollback queue, and streaming state.

pub(crate) mod handle_event;

use std::collections::BTreeMap;

use astrcode_runtime::session_command_contract::InteractiveCommandSurface;
use astrcode_session_projection::SessionSummary;

use crate::{
    transport::RuntimeStreamEvent,
    tui::{
        command::slash::{self, SlashCommandSpec},
        composer::ComposerState,
        render::RenderSpec,
        store::transcript::{Message, MessageBody, MessageRole, ScrollbackEntry},
    },
};

pub(crate) struct App {
    // Session state
    pub(crate) active_session_id: Option<String>,
    pub(crate) working_dir: String,
    pub(crate) model_name: String,
    pub(crate) available_sessions: Vec<SessionEntry>,
    // UI state
    pub(crate) status_text: String,
    pub(crate) is_streaming: bool,
    pub(crate) should_quit: bool,
    /// Ctrl+C 二次确认：首次按下后等待第二次确认退出。
    pub(crate) quit_pending: bool,
    pub(crate) extension_commands: Vec<SlashCommandSpec>,
    /// Cached extension command names for `slash::parse` (refreshed with `extension_commands`).
    pub(crate) extension_command_names: Vec<String>,
    /// Terminal content width for streaming reflow (updated on resize).
    pub(crate) content_width: usize,
    /// 插件注册的状态栏项（由 StatusItemUpdate 通知驱动）。
    pub(crate) status_items: BTreeMap<String, String>,
    /// 插件注册的快捷键绑定（启动时从服务端获取）。
    pub(crate) keybindings: Vec<crate::tui::keybinding::RegisteredKeybinding>,
    /// 服务端扩展注册表变化后，主循环应重新拉取扩展命令快照。
    pub(crate) needs_extension_refresh: bool,
    /// Resume / 切换会话后需要清屏重置终端。
    pub(crate) needs_terminal_reset: bool,
    /// 服务端 UI 选择请求。
    pub(crate) ui_picker: Option<UiPicker>,
    /// 挂起的工具审批（Tool Gate）。
    pub(crate) pending_tool_approval: Option<ToolApprovalPrompt>,
    // Session picker（/resume 触发的选择模式）
    pub(crate) session_picker: Option<SessionPicker>,
    // Composer
    pub(crate) composer: ComposerState,
    pub(crate) show_slash_palette: bool,
    pub(crate) slash_filter: String,
    pub(crate) slash_selected: usize,
    // Transcript
    pub(crate) scrollback_queue: Vec<ScrollbackEntry>,
    // Streaming state
    pub(crate) stream_states: BTreeMap<String, crate::tui::streaming::controller::StreamController>,
    pub(crate) tool_names: BTreeMap<String, String>,
    pub(crate) child_agents: BTreeMap<String, crate::tui::store::child_agent::ChildAgentTracker>,
    /// child_session_id → tool_call_id 映射，用于将子 session 事件路由到对应的 tracker。
    pub(crate) child_session_map: BTreeMap<String, String>,
}

/// 挂起的工具审批请求。
#[derive(Debug, Clone)]
pub(crate) struct ToolApprovalPrompt {
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
}

/// 会话列表中的一条会话。
#[derive(Debug, Clone)]
pub(crate) struct SessionEntry {
    pub(crate) session_id: String,
    pub(crate) title: String,
    pub(crate) working_dir: String,
    pub(crate) is_child: bool,
    /// ISO 8601 格式的最后活跃时间，用于排序。
    pub(crate) last_active_at: String,
}

/// Session picker 交互状态（/resume 触发）。
#[derive(Debug, Clone)]
pub(crate) struct SessionPicker {
    pub(crate) items: Vec<SessionEntry>,
    pub(crate) selected: usize,
    /// 用于过滤的规范化 cwd，同时作为 picker 顶部展示的目录提示。
    pub(crate) cwd: String,
}

/// 本地交互式模型选择器目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelPickerTarget {
    CurrentSession,
    GlobalDefault,
}

/// 本地交互式模型选择器步骤。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelPickerStep {
    Target,
    Model { target: ModelPickerTarget },
}

/// 交互式选择器（`/model` 使用）。
#[derive(Debug, Clone)]
pub(crate) struct UiPicker {
    pub(crate) step: ModelPickerStep,
    pub(crate) message: String,
    pub(crate) items: Vec<String>,
    pub(crate) selected: usize,
}

impl App {
    pub(crate) fn new() -> Self {
        Self {
            active_session_id: None,
            working_dir: String::new(),
            model_name: String::new(),
            available_sessions: Vec::new(),
            status_text: "Ready".into(),
            is_streaming: false,
            should_quit: false,
            quit_pending: false,
            extension_commands: Vec::new(),
            extension_command_names: Vec::new(),
            content_width: crate::tui::viewport::content_width(),
            status_items: BTreeMap::new(),
            keybindings: Vec::new(),
            needs_extension_refresh: false,
            needs_terminal_reset: false,
            ui_picker: None,
            pending_tool_approval: None,
            session_picker: None,
            composer: ComposerState::default(),
            show_slash_palette: false,
            slash_filter: String::new(),
            slash_selected: 0,
            scrollback_queue: Vec::new(),
            stream_states: BTreeMap::new(),
            tool_names: BTreeMap::new(),
            child_agents: BTreeMap::new(),
            child_session_map: BTreeMap::new(),
        }
    }

    pub(crate) fn apply(&mut self, event: &RuntimeStreamEvent) {
        handle_event::apply(self, event);
    }

    pub(crate) fn apply_session_list(&mut self, sessions: &[SessionSummary]) {
        handle_event::apply_session_list(self, sessions);
    }

    pub(crate) fn apply_command_surface(&mut self, surface: InteractiveCommandSurface) {
        handle_event::apply_command_surface(self, surface);
    }

    // ─── Composer helpers ─────────────────────────────────────────────────────

    pub(crate) fn input_text(&self) -> &str {
        self.composer.text()
    }

    pub(crate) fn take_input(&mut self) -> String {
        self.close_slash();
        self.composer.take_submit_text()
    }

    pub(crate) fn set_input(&mut self, text: String) {
        self.composer.set_text(text);
        self.sync_slash_filter();
    }

    pub(crate) fn remember_input(&mut self, input: &str) {
        self.composer.remember_input(input);
    }

    pub(crate) fn history_previous(&mut self) {
        if self.composer.history_previous() {
            self.sync_slash_filter();
        }
    }

    pub(crate) fn history_next(&mut self) {
        if self.composer.history_next() {
            self.sync_slash_filter();
        }
    }

    pub(crate) fn close_slash(&mut self) {
        self.show_slash_palette = false;
        self.slash_filter.clear();
        self.slash_selected = 0;
    }

    pub(crate) fn slash_move_up(&mut self) {
        let len = slash::filtered(&self.slash_filter, &self.extension_commands).len();
        if len == 0 {
            self.slash_selected = 0;
        } else if self.slash_selected == 0 {
            self.slash_selected = len - 1;
        } else {
            self.slash_selected -= 1;
        }
    }

    pub(crate) fn slash_move_down(&mut self) {
        let len = slash::filtered(&self.slash_filter, &self.extension_commands).len();
        if len == 0 {
            self.slash_selected = 0;
        } else {
            self.slash_selected = (self.slash_selected + 1) % len;
        }
    }

    pub(super) fn sync_slash_filter(&mut self) {
        let input = self.composer.text().to_string();
        if input.starts_with('/') {
            let filter = input
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            self.show_slash_palette = true;
            self.slash_filter = filter;
        } else if self.show_slash_palette {
            self.close_slash();
        }
    }

    // ─── Transcript helpers ───────────────────────────────────────────────────

    pub(crate) fn push_message(&mut self, role: MessageRole, label: String, content: String) {
        self.scrollback_queue
            .push(ScrollbackEntry::Message(Box::new(Message {
                role,
                label,
                body: MessageBody::text(content),
                is_streaming: false,
            })));
    }

    pub(crate) fn push_rendered_message(
        &mut self,
        role: MessageRole,
        label: String,
        spec: RenderSpec,
        fallback_text: String,
    ) {
        self.scrollback_queue
            .push(ScrollbackEntry::Message(Box::new(Message {
                role,
                label,
                body: MessageBody::render(spec, fallback_text),
                is_streaming: false,
            })));
    }

    pub(crate) fn push_user(&mut self, text: &str) {
        self.push_message(MessageRole::User, "You".into(), text.into());
    }

    pub(crate) fn show_error(&mut self, message: &str) {
        self.is_streaming = false;
        self.push_message(MessageRole::Error, "Error".into(), message.into());
        self.status_text = "Error".into();
    }

    /// Ctrl+C 二次确认退出。首次按下显示提示，第二次确认退出。
    pub(crate) fn handle_quit_request(&mut self) {
        if self.quit_pending {
            self.should_quit = true;
        } else {
            self.quit_pending = true;
            self.status_text = "Press Ctrl+C again to quit".into();
        }
    }

    /// 重置退出等待状态（任何非 Ctrl+C 的按键都应调用）。
    pub(crate) fn reset_quit_pending(&mut self) {
        if self.quit_pending {
            self.quit_pending = false;
            self.status_text = "Ready".into();
        }
    }

    pub(crate) fn resolve_session_id(&self, input: &str) -> String {
        let needle = input.trim();
        self.available_sessions
            .iter()
            .find(|s| s.session_id.starts_with(needle))
            .map(|s| s.session_id.clone())
            .unwrap_or_else(|| needle.to_string())
    }

    /// 打开 session picker：筛选当前 cwd 的 session（排除子会话和当前活跃 session），
    /// 按最后活跃时间倒序排列，最多显示 10 个。
    pub(crate) fn open_session_picker(&mut self) {
        // 优先使用进程 cwd（尚无活跃 session 时 self.working_dir 为空）
        let raw_cwd = if self.working_dir.is_empty() {
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        } else {
            self.working_dir.clone()
        };
        let cwd = crate::tui::store::session_picker::canonicalize_working_dir(&raw_cwd);
        let active = self.active_session_id.as_deref();
        let mut items: Vec<SessionEntry> = self
            .available_sessions
            .iter()
            .filter(|s| {
                if s.is_child {
                    return false;
                }
                if active.is_some_and(|a| s.session_id == a) {
                    return false;
                }
                let s_cwd =
                    crate::tui::store::session_picker::canonicalize_working_dir(&s.working_dir);
                s_cwd == cwd
            })
            .cloned()
            .collect();
        // 按 last_active_at 倒序（最近的在前）
        items.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));
        // 限制为最近 10 个
        items.truncate(10);
        self.session_picker = Some(SessionPicker {
            items,
            selected: 0,
            cwd,
        });
    }

    pub(crate) fn close_session_picker(&mut self) {
        self.session_picker = None;
    }

    pub(crate) fn session_picker_up(&mut self) {
        if let Some(picker) = &mut self.session_picker
            && picker.selected > 0
        {
            picker.selected -= 1;
        }
    }

    pub(crate) fn session_picker_down(&mut self) {
        if let Some(picker) = &mut self.session_picker
            && picker.selected + 1 < picker.items.len()
        {
            picker.selected += 1;
        }
    }

    pub(crate) fn session_picker_accept(&mut self) -> Option<String> {
        let picker = self.session_picker.take()?;
        picker
            .items
            .get(picker.selected)
            .map(|s| s.session_id.clone())
    }

    pub(crate) fn open_ui_picker(
        &mut self,
        step: ModelPickerStep,
        message: String,
        items: Vec<String>,
    ) {
        self.status_text = message.clone();
        self.ui_picker = Some(UiPicker {
            step,
            message,
            items,
            selected: 0,
        });
    }

    pub(crate) fn close_ui_picker(&mut self) {
        self.ui_picker = None;
    }

    pub(crate) fn ui_picker_up(&mut self) {
        if let Some(picker) = &mut self.ui_picker
            && picker.selected > 0
        {
            picker.selected -= 1;
        }
    }

    pub(crate) fn ui_picker_down(&mut self) {
        if let Some(picker) = &mut self.ui_picker
            && picker.selected + 1 < picker.items.len()
        {
            picker.selected += 1;
        }
    }

    pub(crate) fn ui_picker_accept(&mut self) -> Option<(ModelPickerStep, String)> {
        let picker = self.ui_picker.take()?;
        picker
            .items
            .get(picker.selected)
            .map(|selected| (picker.step, selected.clone()))
    }
}
