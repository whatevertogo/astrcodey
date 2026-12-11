//! Multi-line Unicode-safe composer with history, attachments, and `@file` mentions.

use std::path::Path;

use astrcode_core::message_attachment::MessageAttachment;
use unicode_width::UnicodeWidthChar;

const MAX_HISTORY_ITEMS: usize = 200;
const MAX_MENTION_FILES_SCANNED: usize = 1_500;
const MAX_MENTION_RESULTS: usize = 8;

/// Visual wrapping layout of the composer buffer for a given inner text width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComposerVisualLayout {
    pub(crate) lines: Vec<String>,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_col: usize,
}

/// Active `@file` mention span detected immediately before the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveMention {
    pub(crate) start_byte: usize,
    pub(crate) end_byte: usize,
    pub(crate) query: String,
}

/// Multi-line prompt editor state.
#[derive(Debug, Default)]
pub(crate) struct Composer {
    text: String,
    /// Byte offset into `text`; always guaranteed to sit on a UTF-8 char boundary.
    cursor: usize,
    attachments: Vec<MessageAttachment>,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft_before_history: String,
    /// Cached workspace relative file paths for `@file` mention completion.
    workspace_files: Vec<String>,
    workspace_root_cached: String,
    pub(crate) mention_selected: usize,
    mention_dismissed_at: Option<usize>,
}

impl Composer {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn attachments(&self) -> &[MessageAttachment] {
        &self.attachments
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty()
    }

    pub(crate) fn can_submit(&self) -> bool {
        !self.text.trim().is_empty() || !self.attachments.is_empty()
    }

    pub(crate) fn set_text(&mut self, value: String) {
        self.cursor = value.len();
        self.text = value;
        self.history_pos = None;
        self.mention_selected = 0;
        self.mention_dismissed_at = None;
    }

    pub(crate) fn take_text(&mut self) -> String {
        self.cursor = 0;
        self.history_pos = None;
        self.mention_selected = 0;
        self.mention_dismissed_at = None;
        std::mem::take(&mut self.text)
    }

    pub(crate) fn push_attachment(&mut self, attachment: MessageAttachment) {
        self.attachments.push(attachment);
    }

    pub(crate) fn remove_last_attachment(&mut self) -> bool {
        self.attachments.pop().is_some()
    }

    pub(crate) fn remove_attachment_at(&mut self, idx: usize) -> bool {
        if idx < self.attachments.len() {
            self.attachments.remove(idx);
            true
        } else {
            false
        }
    }

    pub(crate) fn take_attachments(&mut self) -> Vec<MessageAttachment> {
        std::mem::take(&mut self.attachments)
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        // Normalize CRLF / CR pastes to LF.
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.text, self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = next_char_boundary(&self.text, self.cursor);
        self.text.drain(self.cursor..next);
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn delete_before_cursor(&mut self) {
        let line_start = self.current_line_start();
        if line_start < self.cursor {
            self.text.drain(line_start..self.cursor);
            self.cursor = line_start;
        } else if self.cursor > 0 {
            self.text.drain(..self.cursor);
            self.cursor = 0;
        }
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn delete_after_cursor(&mut self) {
        let line_end = self.current_line_end();
        if self.cursor < line_end {
            self.text.drain(self.cursor..line_end);
        } else if self.cursor < self.text.len() {
            let next = next_char_boundary(&self.text, self.cursor);
            self.text.drain(self.cursor..next);
        }
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn delete_previous_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut pos = self.cursor;
        // Skip trailing whitespace before cursor.
        while pos > 0 {
            let prev = prev_char_boundary(&self.text, pos);
            let ch = self.text[prev..pos].chars().next();
            if ch.is_some_and(char::is_whitespace) {
                pos = prev;
            } else {
                break;
            }
        }
        // Delete non-whitespace word characters.
        while pos > 0 {
            let prev = prev_char_boundary(&self.text, pos);
            let ch = self.text[prev..pos].chars().next();
            if ch.is_some_and(|c| !c.is_whitespace()) {
                pos = prev;
            } else {
                break;
            }
        }
        self.text.drain(pos..self.cursor);
        self.cursor = pos;
        self.history_pos = None;
        self.mention_selected = 0;
        self.sync_mention_dismissal();
    }

    pub(crate) fn move_left(&mut self) {
        self.cursor = prev_char_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_right(&mut self) {
        self.cursor = next_char_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_word_left(&mut self) {
        let mut pos = self.cursor;
        while pos > 0 {
            let prev = prev_char_boundary(&self.text, pos);
            let ch = self.text[prev..pos].chars().next();
            pos = prev;
            if ch.is_some_and(|c| !c.is_whitespace()) {
                break;
            }
        }
        while pos > 0 {
            let prev = prev_char_boundary(&self.text, pos);
            let ch = self.text[prev..pos].chars().next();
            if ch.is_some_and(|c| !c.is_whitespace()) {
                pos = prev;
            } else {
                break;
            }
        }
        self.cursor = pos;
    }

    pub(crate) fn move_word_right(&mut self) {
        let mut pos = self.cursor;
        while pos < self.text.len() {
            let next = next_char_boundary(&self.text, pos);
            let ch = self.text[pos..next].chars().next();
            if ch.is_some_and(|c| !c.is_whitespace()) {
                pos = next;
            } else {
                break;
            }
        }
        while pos < self.text.len() {
            let next = next_char_boundary(&self.text, pos);
            let ch = self.text[pos..next].chars().next();
            if ch.is_some_and(char::is_whitespace) {
                pos = next;
            } else {
                break;
            }
        }
        self.cursor = pos;
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = self.current_line_start();
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.current_line_end();
    }

    /// Moves cursor up one visual row. Returns `false` if already on the first visual row.
    pub(crate) fn move_visual_up(&mut self, width: usize) -> bool {
        let rows = visual_row_ranges(&self.text, width.max(4));
        let Some((row_idx, col)) = locate_cursor_in_rows(&self.text, &rows, self.cursor) else {
            return false;
        };
        if row_idx == 0 {
            return false;
        }
        let target_row = &rows[row_idx - 1];
        self.cursor = byte_offset_for_display_col(&self.text, target_row.0, target_row.1, col);
        true
    }

    /// Moves cursor down one visual row. Returns `false` if already on the last visual row.
    pub(crate) fn move_visual_down(&mut self, width: usize) -> bool {
        let rows = visual_row_ranges(&self.text, width.max(4));
        let Some((row_idx, col)) = locate_cursor_in_rows(&self.text, &rows, self.cursor) else {
            return false;
        };
        if row_idx + 1 >= rows.len() {
            return false;
        }
        let target_row = &rows[row_idx + 1];
        self.cursor = byte_offset_for_display_col(&self.text, target_row.0, target_row.1, col);
        true
    }

    pub(crate) fn remember_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|last| last == trimmed) {
            return;
        }
        self.history.push(trimmed.to_string());
        if self.history.len() > MAX_HISTORY_ITEMS {
            let overflow = self.history.len() - MAX_HISTORY_ITEMS;
            self.history.drain(..overflow);
        }
    }

    pub(crate) fn history_previous(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_pos {
            None => {
                self.draft_before_history = self.text.clone();
                self.history.len() - 1
            },
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_pos = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.cursor = self.text.len();
    }

    pub(crate) fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 < self.history.len() {
            let next_idx = pos + 1;
            self.history_pos = Some(next_idx);
            self.text = self.history[next_idx].clone();
            self.cursor = self.text.len();
        } else {
            self.history_pos = None;
            self.text = std::mem::take(&mut self.draft_before_history);
            self.cursor = self.text.len();
        }
    }

    /// Computes soft-wrapped lines and cursor `(row, col)` for rendering.
    pub(crate) fn visual_layout(&self, width: usize) -> ComposerVisualLayout {
        let rows = visual_row_ranges(&self.text, width.max(4));
        let (cursor_row, cursor_col) =
            locate_cursor_in_rows(&self.text, &rows, self.cursor).unwrap_or((0, 0));
        let lines = rows
            .into_iter()
            .map(|(start, end)| self.text[start..end].to_string())
            .collect();
        ComposerVisualLayout {
            lines,
            cursor_row,
            cursor_col,
        }
    }

    fn raw_active_mention(&self) -> Option<ActiveMention> {
        let before = self.text.get(..self.cursor)?;
        let at_pos = before.rfind('@')?;
        // Must be at start of input or preceded by whitespace.
        if at_pos > 0 {
            let prev_start = prev_char_boundary(before, at_pos);
            let prev_ch = before[prev_start..at_pos].chars().next()?;
            if !prev_ch.is_whitespace() {
                return None;
            }
        }
        let query = &before[at_pos + 1..];
        if query.chars().any(char::is_whitespace) {
            return None;
        }
        Some(ActiveMention {
            start_byte: at_pos,
            end_byte: self.cursor,
            query: query.to_string(),
        })
    }

    /// Detects an active `@file` mention token ending at the current cursor, unless the user
    /// explicitly dismissed the popup for this `@` token with `Esc`.
    pub(crate) fn active_mention(&self) -> Option<ActiveMention> {
        let mention = self.raw_active_mention()?;
        if self.mention_dismissed_at == Some(mention.start_byte) {
            return None;
        }
        Some(mention)
    }

    /// Dismisses the `@file` popup for the current `@` token without modifying the text buffer.
    pub(crate) fn dismiss_mention(&mut self) {
        self.mention_dismissed_at = self.raw_active_mention().map(|mention| mention.start_byte);
        self.mention_selected = 0;
    }

    fn sync_mention_dismissal(&mut self) {
        if let Some(dismissed_at) = self.mention_dismissed_at {
            let still_same_token = self
                .raw_active_mention()
                .is_some_and(|mention| mention.start_byte == dismissed_at);
            if !still_same_token {
                self.mention_dismissed_at = None;
            }
        }
    }

    /// Clears the cached workspace file index so the next `@` mention triggers a fresh lazy scan.
    pub(crate) fn invalidate_workspace_files(&mut self) {
        self.workspace_root_cached.clear();
        self.workspace_files.clear();
    }

    /// Returns `true` when `working_dir` has not yet been indexed for `@file` completion.
    pub(crate) fn needs_workspace_scan(&self, working_dir: &str) -> bool {
        !working_dir.is_empty() && self.workspace_root_cached != working_dir
    }

    /// Installs the workspace file list produced by a background scan.
    pub(crate) fn set_workspace_files(&mut self, working_dir: String, files: Vec<String>) {
        self.workspace_root_cached = working_dir;
        self.workspace_files = files;
    }

    /// Returns matching relative file paths for the active `@file` query.
    pub(crate) fn matching_mentions(&self, query: &str) -> Vec<&str> {
        let needle = query.to_ascii_lowercase();
        let mut prefix_matches = Vec::new();
        let mut contains_matches = Vec::new();
        for path in &self.workspace_files {
            let lower = path.to_ascii_lowercase();
            if needle.is_empty() || lower.starts_with(&needle) {
                prefix_matches.push(path.as_str());
            } else if lower.contains(&needle) {
                contains_matches.push(path.as_str());
            }
        }
        prefix_matches
            .into_iter()
            .chain(contains_matches)
            .take(MAX_MENTION_RESULTS)
            .collect()
    }

    /// Replaces the active `@query` token with `@<selected_path> `.
    pub(crate) fn accept_mention(&mut self, path: &str) -> bool {
        let Some(mention) = self.active_mention() else {
            return false;
        };
        let replacement = format!("@{path} ");
        self.text
            .replace_range(mention.start_byte..mention.end_byte, &replacement);
        self.cursor = mention.start_byte + replacement.len();
        self.mention_selected = 0;
        self.mention_dismissed_at = None;
        true
    }

    fn current_line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map(|idx| idx + 1)
            .unwrap_or(0)
    }

    fn current_line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map(|rel| self.cursor + rel)
            .unwrap_or(self.text.len())
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut pos = idx.saturating_sub(1).min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx + 1;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

/// Computes `(start_byte, end_byte)` slices for each soft-wrapped visual row.
fn visual_row_ranges(text: &str, max_width: usize) -> Vec<(usize, usize)> {
    let max_width = max_width.max(4);
    let mut rows = Vec::new();
    let mut line_start = 0usize;

    for raw_line in text.split('\n') {
        let line_end = line_start + raw_line.len();
        if raw_line.is_empty() {
            rows.push((line_start, line_end));
        } else {
            let mut seg_start = line_start;
            let mut used = 0usize;
            for (rel_idx, ch) in raw_line.char_indices() {
                let cw = ch.width().unwrap_or(0);
                if used + cw > max_width && seg_start < line_start + rel_idx {
                    rows.push((seg_start, line_start + rel_idx));
                    seg_start = line_start + rel_idx;
                    used = 0;
                }
                used += cw;
            }
            rows.push((seg_start, line_end));
        }
        line_start = line_end + 1; // skip '\n'
    }

    if rows.is_empty() {
        rows.push((0, 0));
    }
    rows
}

fn locate_cursor_in_rows(
    text: &str,
    rows: &[(usize, usize)],
    cursor: usize,
) -> Option<(usize, usize)> {
    for (idx, &(start, end)) in rows.iter().enumerate() {
        let is_last = idx + 1 == rows.len();
        let next_starts_same_para = rows.get(idx + 1).is_some_and(|&(ns, _)| ns == end);
        // When wrapped mid-paragraph, cursor sitting on the wrap boundary belongs to the next row.
        let in_row = if next_starts_same_para {
            cursor >= start && cursor < end
        } else {
            cursor >= start && (cursor <= end || is_last)
        };
        if in_row {
            let clamped = cursor.clamp(start, end);
            let col = text[start..clamped]
                .chars()
                .map(|c| c.width().unwrap_or(0))
                .sum();
            return Some((idx, col));
        }
    }
    None
}

fn byte_offset_for_display_col(text: &str, start: usize, end: usize, target_col: usize) -> usize {
    let slice = &text[start..end];
    let mut used = 0usize;
    for (rel_idx, ch) in slice.char_indices() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > target_col {
            return start + rel_idx;
        }
        used += cw;
    }
    end
}

pub(crate) fn scan_workspace_files(root: &Path) -> Vec<String> {
    let mut results = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if results.len() >= MAX_MENTION_FILES_SCANNED {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if results.len() >= MAX_MENTION_FILES_SCANNED {
                break;
            }
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if astrcode_core::hostpaths::WORKSPACE_IGNORED_DIRECTORIES.contains(&name.as_ref())
                || astrcode_core::hostpaths::is_sensitive_path_component(name.as_ref())
            {
                continue;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                results.push(rel_str);
            }
        }
    }
    results.sort();
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_unicode_editing_and_word_deletion() {
        let mut c = Composer::default();
        c.insert_str("hello 世界 rust");
        c.delete_previous_word();
        assert_eq!(c.text(), "hello 世界 ");
        c.backspace();
        c.backspace();
        assert_eq!(c.text(), "hello 世");
        c.move_home();
        c.insert_char('>');
        assert_eq!(c.text(), ">hello 世");
    }

    #[test]
    fn history_round_trip_preserves_unsent_draft() {
        let mut c = Composer::default();
        c.remember_history("first prompt");
        c.remember_history("second prompt");
        c.set_text("wip draft".into());

        c.history_previous();
        assert_eq!(c.text(), "second prompt");
        c.history_previous();
        assert_eq!(c.text(), "first prompt");
        c.history_next();
        assert_eq!(c.text(), "second prompt");
        c.history_next();
        assert_eq!(c.text(), "wip draft");
    }

    #[test]
    fn detects_and_accepts_at_file_mentions() {
        let mut c = Composer::default();
        c.insert_str("check @src/ma");
        let mention = c.active_mention().unwrap();
        assert_eq!(mention.query, "src/ma");
        assert!(c.accept_mention("src/main.rs"));
        assert_eq!(c.text(), "check @src/main.rs ");
        assert!(c.active_mention().is_none());

        c.insert_str("@lib");
        assert!(c.active_mention().is_some());
        c.dismiss_mention();
        assert!(c.active_mention().is_none());
        assert_eq!(c.text(), "check @src/main.rs @lib");
        c.insert_str(" @new");
        assert_eq!(c.active_mention().unwrap().query, "new");
    }

    #[test]
    fn visual_layout_tracks_multiline_and_wrapped_cursor() {
        let mut c = Composer::default();
        c.insert_str("line one\nline two");
        let layout = c.visual_layout(20);
        assert_eq!(layout.lines, vec!["line one", "line two"]);
        assert_eq!((layout.cursor_row, layout.cursor_col), (1, 8));
        assert!(c.move_visual_up(20));
        let layout_up = c.visual_layout(20);
        assert_eq!((layout_up.cursor_row, layout_up.cursor_col), (0, 8));
    }
}
