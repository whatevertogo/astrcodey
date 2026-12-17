//! Structured transcript model for the full-screen Grok-style pager.
//!
//! Unlike raw line buffers, every turn element (user message, assistant message with
//! collapsible reasoning, live/settled tool card with inline diff and child-agent steps,
//! and system notice) is stored structurally so the view layer can re-wrap on resize,
//! fold/unfold cards on click, and switch densities or themes instantaneously.

use std::collections::HashMap;

use astrcode_core::{tool::ToolResult, types::inline_preview};
use serde_json::Value;

/// Maximum retained bytes per tool card's live streaming output tail.
const MAX_LIVE_TOOL_OUTPUT_BYTES: usize = 32 * 1024;

/// Global tool card display density (toggleable via `/tools` or `F2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolDensity {
    Compact,
    Detailed,
    Minimal,
}

impl ToolDensity {
    pub(crate) fn cycle(self) -> Self {
        match self {
            Self::Compact => Self::Detailed,
            Self::Detailed => Self::Minimal,
            Self::Minimal => Self::Compact,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Detailed => "Detailed",
            Self::Minimal => "Minimal",
        }
    }
}

/// Global reasoning / thinking block visibility (toggleable via `/thinking` or `F2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingVisibility {
    Collapsed,
    Expanded,
    Hidden,
}

impl ThinkingVisibility {
    pub(crate) fn cycle(self) -> Self {
        match self {
            Self::Collapsed => Self::Expanded,
            Self::Expanded => Self::Hidden,
            Self::Hidden => Self::Collapsed,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Collapsed => "Collapsed",
            Self::Expanded => "Expanded",
            Self::Hidden => "Hidden",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeTone {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolStatus {
    Preparing,
    PendingApproval,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl ToolStatus {
    pub(crate) fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::PendingApproval | Self::Running
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffData {
    pub(crate) text: String,
    pub(crate) insertions: u64,
    pub(crate) deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildAgentStep {
    pub(crate) tool_name: String,
    pub(crate) summary: String,
    pub(crate) failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCardState {
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) display_name: String,
    pub(crate) summary: String,
    pub(crate) status: ToolStatus,
    pub(crate) live_output: String,
    pub(crate) final_content: String,
    pub(crate) error: Option<String>,
    pub(crate) diff: Option<DiffData>,
    pub(crate) plan_content: Option<String>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) expanded: Option<bool>,
    pub(crate) child_steps: Vec<ChildAgentStep>,
}

impl ToolCardState {
    pub(crate) fn new(call_id: String, tool_name: String, summary: String) -> Self {
        let display_name = tool_display_name(&tool_name).to_string();
        Self {
            call_id,
            tool_name,
            display_name,
            summary,
            status: ToolStatus::Preparing,
            live_output: String::new(),
            final_content: String::new(),
            error: None,
            diff: None,
            plan_content: None,
            duration_ms: None,
            expanded: None,
            child_steps: Vec::new(),
        }
    }

    pub(crate) fn is_expanded(&self, density: ToolDensity) -> bool {
        if let Some(override_state) = self.expanded {
            return override_state;
        }
        match density {
            ToolDensity::Detailed => true,
            ToolDensity::Compact => {
                self.status == ToolStatus::Failed
                    || self.status == ToolStatus::PendingApproval
                    || self.diff.is_some()
                    || self.plan_content.is_some()
                    || (self.status == ToolStatus::Running && !self.child_steps.is_empty())
            },
            ToolDensity::Minimal => self.status == ToolStatus::PendingApproval,
        }
    }

    pub(crate) fn append_live_output(&mut self, delta: &str) {
        self.live_output.push_str(delta);
        if self.live_output.len() > MAX_LIVE_TOOL_OUTPUT_BYTES {
            let excess = self.live_output.len() - MAX_LIVE_TOOL_OUTPUT_BYTES;
            let mut cut = excess;
            while cut < self.live_output.len() && !self.live_output.is_char_boundary(cut) {
                cut += 1;
            }
            self.live_output.drain(..cut);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssistantEntry {
    pub(crate) message_id: String,
    pub(crate) reasoning: String,
    pub(crate) text: String,
    pub(crate) streaming: bool,
    pub(crate) reasoning_expanded: Option<bool>,
    /// Incremented whenever `text` is overwritten with non-prefix content (never on append).
    pub(crate) text_replace_epoch: u64,
    /// Incremented whenever `reasoning` changes.
    pub(crate) reasoning_revision: u64,
}

impl AssistantEntry {
    pub(crate) fn is_reasoning_expanded(&self, visibility: ThinkingVisibility) -> bool {
        if visibility == ThinkingVisibility::Hidden {
            return false;
        }
        if let Some(override_state) = self.reasoning_expanded {
            return override_state;
        }
        matches!(visibility, ThinkingVisibility::Expanded)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptEntry {
    User {
        text: String,
        attachments: Vec<String>,
    },
    Assistant(AssistantEntry),
    Tool(Box<ToolCardState>),
    Notice {
        title: String,
        body: String,
        tone: NoticeTone,
    },
}

/// Owns the session's ordered transcript entries with O(1) index lookup for streaming updates.
#[derive(Debug, Default)]
pub(crate) struct TranscriptStore {
    entries: Vec<TranscriptEntry>,
    revisions: Vec<u64>,
    next_revision: u64,
    message_index: HashMap<String, usize>,
    tool_index: HashMap<String, usize>,
}

impl TranscriptStore {
    fn bump_next_revision(&mut self) -> u64 {
        self.next_revision = self.next_revision.wrapping_add(1);
        self.next_revision
    }

    fn touch_entry(&mut self, idx: usize) {
        let rev = self.bump_next_revision();
        if let Some(slot) = self.revisions.get_mut(idx) {
            *slot = rev;
        }
    }

    pub(crate) fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub(crate) fn entry_revision(&self, index: usize) -> u64 {
        self.revisions.get(index).copied().unwrap_or(0)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.revisions.clear();
        self.message_index.clear();
        self.tool_index.clear();
    }

    pub(crate) fn push_user(&mut self, text: String, attachments: Vec<String>) {
        let rev = self.bump_next_revision();
        self.entries
            .push(TranscriptEntry::User { text, attachments });
        self.revisions.push(rev);
    }

    pub(crate) fn push_notice(
        &mut self,
        title: impl Into<String>,
        body: impl Into<String>,
        tone: NoticeTone,
    ) {
        let rev = self.bump_next_revision();
        self.entries.push(TranscriptEntry::Notice {
            title: title.into(),
            body: body.into(),
            tone,
        });
        self.revisions.push(rev);
    }

    pub(crate) fn push_completed_assistant(
        &mut self,
        message_id: String,
        reasoning: String,
        text: String,
    ) {
        let idx = self.entries.len();
        let rev = self.bump_next_revision();
        self.entries
            .push(TranscriptEntry::Assistant(AssistantEntry {
                message_id: message_id.clone(),
                reasoning,
                text,
                streaming: false,
                reasoning_expanded: None,
                text_replace_epoch: 0,
                reasoning_revision: 0,
            }));
        self.revisions.push(rev);
        if !message_id.is_empty() {
            self.message_index.insert(message_id, idx);
        }
    }

    /// Ensures an assistant streaming entry exists for `message_id` and returns a mutable handle.
    pub(crate) fn ensure_assistant_mut(&mut self, message_id: &str) -> &mut AssistantEntry {
        let idx = match self.message_index.get(message_id).copied() {
            Some(i) if matches!(self.entries.get(i), Some(TranscriptEntry::Assistant(_))) => i,
            _ => {
                let i = self.entries.len();
                let rev = self.bump_next_revision();
                self.entries
                    .push(TranscriptEntry::Assistant(AssistantEntry {
                        message_id: message_id.to_string(),
                        reasoning: String::new(),
                        text: String::new(),
                        streaming: true,
                        reasoning_expanded: None,
                        text_replace_epoch: 0,
                        reasoning_revision: 0,
                    }));
                self.revisions.push(rev);
                self.message_index.insert(message_id.to_string(), i);
                i
            },
        };
        self.touch_entry(idx);
        match &mut self.entries[idx] {
            TranscriptEntry::Assistant(entry) => entry,
            _ => unreachable!("verified TranscriptEntry::Assistant at idx"),
        }
    }

    /// Finalizes an assistant message; drops empty assistant placeholders (e.g. pure tool calls).
    pub(crate) fn finalize_assistant(
        &mut self,
        message_id: &str,
        text: &str,
        reasoning_content: Option<&str>,
    ) {
        if let Some(&idx) = self.message_index.get(message_id)
            && let Some(TranscriptEntry::Assistant(entry)) = self.entries.get_mut(idx)
        {
            entry.streaming = false;
            if !text.is_empty() && entry.text != text {
                if !text.starts_with(&entry.text) {
                    entry.text_replace_epoch = entry.text_replace_epoch.wrapping_add(1);
                }
                entry.text.clear();
                entry.text.push_str(text);
            }
            if let Some(rc) = reasoning_content
                && !rc.trim().is_empty()
                && entry.reasoning != rc
            {
                entry.reasoning.clear();
                entry.reasoning.push_str(rc);
                entry.reasoning_revision = entry.reasoning_revision.wrapping_add(1);
            }
            self.touch_entry(idx);
            return;
        }

        let has_reasoning = reasoning_content.is_some_and(|r| !r.trim().is_empty());
        if text.trim().is_empty() && !has_reasoning {
            return;
        }
        self.push_completed_assistant(
            message_id.to_string(),
            reasoning_content.unwrap_or_default().to_string(),
            text.to_string(),
        );
    }

    /// Ensures a tool card exists for `call_id` and returns a mutable handle.
    pub(crate) fn ensure_tool_mut(
        &mut self,
        call_id: &str,
        tool_name: &str,
        summary: String,
    ) -> &mut ToolCardState {
        let idx = match self.tool_index.get(call_id).copied() {
            Some(i) if matches!(self.entries.get(i), Some(TranscriptEntry::Tool(_))) => i,
            _ => {
                let i = self.entries.len();
                let rev = self.bump_next_revision();
                self.entries
                    .push(TranscriptEntry::Tool(Box::new(ToolCardState::new(
                        call_id.to_string(),
                        tool_name.to_string(),
                        summary,
                    ))));
                self.revisions.push(rev);
                self.tool_index.insert(call_id.to_string(), i);
                i
            },
        };
        self.touch_entry(idx);
        match &mut self.entries[idx] {
            TranscriptEntry::Tool(card) => card,
            _ => unreachable!("verified TranscriptEntry::Tool at idx"),
        }
    }

    pub(crate) fn tool_mut(&mut self, call_id: &str) -> Option<&mut ToolCardState> {
        let &idx = self.tool_index.get(call_id)?;
        if matches!(self.entries.get(idx), Some(TranscriptEntry::Tool(_))) {
            self.touch_entry(idx);
            match self.entries.get_mut(idx) {
                Some(TranscriptEntry::Tool(card)) => Some(card),
                _ => None,
            }
        } else {
            None
        }
    }

    /// Toggles fold state for a clicked tool card or reasoning block.
    pub(crate) fn toggle_entry_fold(
        &mut self,
        index: usize,
        density: ToolDensity,
        thinking: ThinkingVisibility,
    ) -> bool {
        let changed = match self.entries.get_mut(index) {
            Some(TranscriptEntry::Tool(card)) => {
                let next = !card.is_expanded(density);
                card.expanded = Some(next);
                true
            },
            Some(TranscriptEntry::Assistant(entry)) if !entry.reasoning.trim().is_empty() => {
                let next = !entry.is_reasoning_expanded(thinking);
                entry.reasoning_expanded = Some(next);
                true
            },
            _ => false,
        };
        if changed {
            self.touch_entry(index);
        }
        changed
    }

    /// Toggles expand/collapse on the most recent tool card (for `Ctrl+O`).
    pub(crate) fn toggle_latest_tool(&mut self, density: ToolDensity) -> bool {
        for idx in (0..self.entries.len()).rev() {
            if matches!(self.entries[idx], TranscriptEntry::Tool(_)) {
                return self.toggle_entry_fold(idx, density, ThinkingVisibility::Collapsed);
            }
        }
        false
    }

    /// Returns the most recent non-empty assistant response text for `/copy`.
    pub(crate) fn last_assistant_text(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Assistant(a) if !a.text.trim().is_empty() => Some(a.text.as_str()),
            _ => None,
        })
    }

    /// Counts active (non-settled) tools for status display.
    pub(crate) fn active_tool_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Tool(card) if card.status.is_active()))
            .count()
    }
}

/// Human-friendly short label for built-in and extension tools.
pub(crate) fn tool_display_name(tool_name: &str) -> &str {
    match tool_name {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "patch" => "Patch",
        "glob" => "Glob",
        "grep" => "Grep",
        "shell" | "shell_poll" => "Shell",
        "agent" => "Subagent",
        "switchMode" => "Mode",
        "upsertSessionPlan" => "Plan",
        "fetch-url" => "Fetch",
        "web-search" => "Search",
        other => other,
    }
}

/// Builds a concise one-line summary from a tool name and parsed JSON arguments.
pub(crate) fn summarize_tool_call(tool_name: &str, args: Option<&Value>) -> String {
    let Some(args) = args else {
        return tool_display_name(tool_name).to_string();
    };
    let str_field = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim);

    match tool_name {
        "read" | "write" | "edit" | "patch" => str_field("path")
            .map(|p| inline_preview(p, 72))
            .unwrap_or_else(|| tool_display_name(tool_name).to_string()),
        "shell" => str_field("command")
            .map(|c| inline_preview(c, 72))
            .unwrap_or_else(|| "shell command".to_string()),
        "grep" => {
            let pat = str_field("pattern").unwrap_or("");
            let path = str_field("path").unwrap_or(".");
            if pat.is_empty() {
                format!("search {path}")
            } else {
                format!("/{}/ in {path}", inline_preview(pat, 44))
            }
        },
        "glob" => str_field("pattern")
            .map(|p| inline_preview(p, 64))
            .unwrap_or_else(|| "files".to_string()),
        "agent" => str_field("description")
            .or_else(|| str_field("prompt"))
            .map(|d| inline_preview(d, 68))
            .unwrap_or_else(|| "delegated task".to_string()),
        "switchMode" => str_field("mode")
            .map(|m| format!("switch to {m}"))
            .unwrap_or_else(|| "switch mode".to_string()),
        "upsertSessionPlan" => "update session plan".to_string(),
        _ => {
            if let Some(obj) = args.as_object()
                && let Some((k, v)) = obj.iter().next()
            {
                let val_str = v
                    .as_str()
                    .map(|s| inline_preview(s, 52))
                    .unwrap_or_else(|| inline_preview(&v.to_string(), 52));
                format!("{k}={val_str}")
            } else {
                tool_display_name(tool_name).to_string()
            }
        },
    }
}

/// Extracts structured unified diff metadata from a `ToolResult`, if present.
pub(crate) fn extract_diff_data(result: &ToolResult) -> Option<DiffData> {
    let diff = result.metadata.get("diff").and_then(Value::as_str)?;
    if diff.trim().is_empty() {
        return None;
    }
    let insertions = result
        .metadata
        .get("insertions")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            diff.lines()
                .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                .count() as u64
        });
    let deletions = result
        .metadata
        .get("deletions")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            diff.lines()
                .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                .count() as u64
        });
    Some(DiffData {
        text: diff.to_string(),
        insertions,
        deletions,
    })
}

/// Extracts a human-readable completion summary from a settled `ToolResult`.
pub(crate) fn summarize_tool_result(tool_name: &str, result: &ToolResult) -> String {
    if result.is_error {
        let err = result
            .error
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or(result.content.as_str());
        return first_line_preview(err, 90);
    }

    match tool_name {
        "read" => {
            let path = result
                .metadata
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("file");
            let file_type = result
                .metadata
                .get("fileType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if file_type == "image" {
                let bytes = result
                    .metadata
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let size = if bytes >= 1024 {
                    format!("{} KB", bytes / 1024)
                } else {
                    format!("{bytes} B")
                };
                format!("{path} (image · {size})")
            } else {
                let lines = result.content.lines().count().max(1);
                format!("{path} ({lines} lines)")
            }
        },
        "write" | "edit" | "patch" => {
            let path = result
                .metadata
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(diff) = extract_diff_data(result) {
                if path.is_empty() {
                    format!("+{} -{}", diff.insertions, diff.deletions)
                } else {
                    format!("{path} (+{} -{})", diff.insertions, diff.deletions)
                }
            } else if result
                .metadata
                .get("created")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let bytes = result
                    .metadata
                    .get("newBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if path.is_empty() {
                    format!("created ({bytes} bytes)")
                } else {
                    format!("created {path} ({bytes} bytes)")
                }
            } else if let Some(ops) = result
                .metadata
                .get("operationCount")
                .and_then(Value::as_u64)
            {
                format!("{ops} edit(s) applied")
            } else {
                first_line_preview(&result.content, 80)
            }
        },
        "shell" | "shell_poll" => {
            let exit_code = result
                .metadata
                .get("exitCode")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let timed_out = result
                .metadata
                .get("timedOut")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let duration = result.duration_ms.map(format_duration).unwrap_or_default();
            if timed_out {
                "timed out".to_string()
            } else if exit_code == 0 {
                if duration.is_empty() {
                    "exit 0".to_string()
                } else {
                    format!("exit 0 · {duration}")
                }
            } else if duration.is_empty() {
                format!("exit {exit_code}")
            } else {
                format!("exit {exit_code} · {duration}")
            }
        },
        "grep" => {
            let returned = result
                .metadata
                .get("returned")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let has_more = result
                .metadata
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_more {
                format!("{returned}+ matches")
            } else {
                format!("{returned} match(es)")
            }
        },
        "glob" => {
            let count = result
                .metadata
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total = result
                .metadata
                .get("totalMatches")
                .and_then(Value::as_u64)
                .unwrap_or(count);
            let has_more = result
                .metadata
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_more {
                format!("{count} of {total} files")
            } else {
                format!("{total} file(s)")
            }
        },
        "upsertSessionPlan" => {
            let gate = result
                .metadata
                .get("gateStatus")
                .and_then(Value::as_str)
                .unwrap_or("updated");
            format!("plan {gate}")
        },
        "agent" => {
            if result.content.trim().is_empty() {
                "task completed".to_string()
            } else {
                first_line_preview(&result.content, 72)
            }
        },
        _ => {
            let line = first_line_preview(&result.content, 80);
            if line.is_empty() {
                "done".to_string()
            } else {
                line
            }
        },
    }
}

pub(crate) fn first_line_preview(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        first.to_string()
    } else {
        let prefix: String = first.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

pub(crate) fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn transcript_tracks_streaming_assistant_and_tool_cards() {
        let mut store = TranscriptStore::default();
        store.push_user("Explain this".into(), vec!["shot.png".into()]);
        {
            let entry = store.ensure_assistant_mut("m1");
            entry.reasoning.push_str("checking files");
            entry.text.push_str("Hello ");
        }
        store.finalize_assistant("m1", "Hello world", Some("checking files"));
        assert_eq!(store.last_assistant_text(), Some("Hello world"));

        let card = store.ensure_tool_mut("c1", "edit", "src/lib.rs".into());
        card.status = ToolStatus::Running;
        assert_eq!(store.active_tool_count(), 1);

        assert!(store.toggle_latest_tool(ToolDensity::Compact));
        assert!(
            store
                .tool_mut("c1")
                .unwrap()
                .is_expanded(ToolDensity::Compact)
        );
    }

    #[test]
    fn extract_diff_data_computes_insertions_and_deletions() {
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "diff".into(),
            Value::String("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n+more\n".into()),
        );
        let result = ToolResult {
            content: String::new(),
            is_error: false,
            error: None,
            metadata,
            duration_ms: Some(42),
        };
        let diff = extract_diff_data(&result).unwrap();
        assert_eq!(diff.insertions, 2);
        assert_eq!(diff.deletions, 1);
    }

    #[test]
    fn live_output_truncates_on_char_boundary() {
        let mut card = ToolCardState::new("c1".into(), "shell".into(), "echo".into());
        let chunk = "你好世界\n".repeat(4000);
        card.append_live_output(&chunk);
        assert!(card.live_output.len() <= MAX_LIVE_TOOL_OUTPUT_BYTES);
        assert!(std::str::from_utf8(card.live_output.as_bytes()).is_ok());
    }
}
