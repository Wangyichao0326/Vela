//! Multiline UTF-8 composer buffer and semantic prefix mode detection.

use std::ops::Range;

use super::file_reference::{escaped_reference, file_reference_ranges};
use crate::contracts::ClipboardItem;
use vela_protocol::{ContentPart, ConversationMessage, ImageInput};

/// Maximum character count inserted inline before collapsing into a placeholder.
pub const LARGE_PASTE_CHAR_THRESHOLD: usize = 1000;

/// Visual and semantic mode derived from the composer buffer contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMode {
    /// Normal prompt text sent to the LLM.
    Normal,
    /// Single-line `/` command invocation (not suppressed by paste or path heuristic).
    SlashCommand,
    /// Inline `!cmd` shell invocation.
    InlineShell,
}

/// Multiline UTF-8 text buffer with byte-aligned cursor tracking.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextBuffer {
    text: String,
    cursor_byte: usize,
    slash_suppressed_by_paste: bool,
    confirmed_files: Vec<Range<usize>>,
    images: Vec<(Range<usize>, ImageInput)>,
    pastes: Vec<(Range<usize>, String)>,
}

impl TextBuffer {
    /// Creates an empty [`TextBuffer`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the underlying buffer string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns `true` when the buffer contains no characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Returns the cursor offset in UTF-8 bytes (`<= text.len()`).
    #[must_use]
    pub const fn cursor_byte(&self) -> usize {
        self.cursor_byte
    }

    /// Ignore stale pointer positions if the draft changed since the last frame.
    pub(crate) fn place_cursor(&mut self, byte: usize) -> bool {
        if !self.text.is_char_boundary(byte) {
            return false;
        }
        self.cursor_byte = self.snap_cursor(byte);
        true
    }

    /// Returns `true` when `/` command recognition was suppressed because text arrived via paste.
    #[must_use]
    pub const fn is_slash_suppressed_by_paste(&self) -> bool {
        self.slash_suppressed_by_paste
    }

    /// Derives the current [`ComposerMode`] from buffer prefix and paste suppression state.
    ///
    /// Implements `commands.md §3.2`: pasted `/...` text, multiline text, or single-line text
    /// containing a second `/` in the first whitespace-delimited token (e.g. `/etc/hosts`) is
    /// treated as [`ComposerMode::Normal`] so Unix paths pass through to the LLM.
    #[must_use]
    pub fn mode(&self) -> ComposerMode {
        if !self.images.is_empty() {
            return ComposerMode::Normal;
        }
        if self.text.starts_with('!') {
            return ComposerMode::InlineShell;
        }
        if !self.text.starts_with('/')
            || self.slash_suppressed_by_paste
            || self.text.contains('\n')
            || self
                .pastes
                .iter()
                .any(|(_, content)| content.contains('\n'))
        {
            return ComposerMode::Normal;
        }
        let first_token = self.text.split_whitespace().next().unwrap_or("");
        if first_token[1..].contains('/') {
            return ComposerMode::Normal;
        }
        ComposerMode::SlashCommand
    }

    /// Replaces the entire buffer text, placing the cursor at the end.
    pub fn set_text(&mut self, text: String, pasted: bool) {
        self.cursor_byte = text.len();
        self.text = text;
        self.confirmed_files.clear();
        self.images.clear();
        self.pastes.clear();
        self.slash_suppressed_by_paste = pasted && self.text.starts_with('/');
    }

    pub(crate) fn remaining_image_budget(&self) -> usize {
        // Account for the base64 expansion of a 10 MiB turn.
        let used: usize = self.images.iter().map(|(_, image)| image.data.len()).sum();
        (10_usize * 1024 * 1024)
            .div_ceil(3)
            .saturating_mul(4)
            .saturating_sub(used)
    }

    pub(crate) fn insert_attachments(&mut self, items: Vec<ClipboardItem>) {
        for item in items {
            if !self.text[..self.cursor_byte].ends_with(char::is_whitespace) && self.cursor_byte > 0
            {
                self.insert_char(' ');
            }
            let start = self.cursor_byte;
            match item {
                ClipboardItem::File(path) => {
                    self.complete_file_reference(start..start, &escaped_reference(&path));
                }
                ClipboardItem::Image(image) => {
                    self.insert_paste(ImageInput::MARKER);
                    let idx = self
                        .images
                        .partition_point(|(range, _)| range.start < start);
                    self.images.insert(idx, (start..self.cursor_byte, image));
                }
            }
        }
    }

    pub(crate) fn image_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.images.iter().map(|(range, _)| range.clone())
    }

    pub(crate) fn paste_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.pastes.iter().map(|(range, _)| range.clone())
    }

    #[must_use]
    pub(crate) fn has_pasted_content(&self) -> bool {
        !self.pastes.is_empty()
    }

    /// Returns the draft text with any collapsed paste placeholders expanded.
    #[must_use]
    pub fn expanded_text(&self) -> String {
        self.expand_text_range(0, self.text.len())
    }

    fn expand_text_range(&self, start: usize, end: usize) -> String {
        let mut out = String::new();
        let mut cursor = start;
        for (range, content) in &self.pastes {
            if range.end <= start {
                continue;
            }
            if range.start >= end {
                break;
            }
            if cursor < range.start {
                out.push_str(&self.text[cursor..range.start]);
            }
            out.push_str(content);
            cursor = range.end;
        }
        if cursor < end {
            out.push_str(&self.text[cursor..end]);
        }
        out
    }

    pub(crate) fn user_message(&self) -> ConversationMessage {
        let mut parts = Vec::new();
        let mut start = 0;
        for (range, image) in &self.images {
            if start < range.start {
                parts.push(ContentPart::Text(
                    self.expand_text_range(start, range.start),
                ));
            }
            parts.push(ContentPart::Image(image.clone()));
            start = range.end;
        }
        if start < self.text.len() {
            parts.push(ContentPart::Text(
                self.expand_text_range(start, self.text.len()),
            ));
        }
        ConversationMessage::user_parts(parts)
    }

    fn atomic_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.images
            .iter()
            .map(|(range, _)| range.clone())
            .chain(self.pastes.iter().map(|(range, _)| range.clone()))
    }

    fn atomic_range_at(&self, byte: usize) -> Option<Range<usize>> {
        self.atomic_ranges()
            .find(|range| range.start < byte && byte < range.end)
    }

    fn snap_cursor(&self, byte: usize) -> usize {
        self.atomic_range_at(byte).map_or(byte, |range| range.end)
    }

    fn snap_cursor_start(&self, byte: usize) -> usize {
        self.atomic_range_at(byte).map_or(byte, |range| range.start)
    }

    /// Inserts a character at the current cursor byte offset.
    pub fn insert_char(&mut self, ch: char) {
        self.replace_range(
            self.cursor_byte,
            self.cursor_byte,
            ch.encode_utf8(&mut [0; 4]),
        );
    }

    /// Inserts sanitized pasted text at the current cursor byte offset.
    pub fn insert_paste(&mut self, pasted: &str) {
        let was_empty = self.text.is_empty();
        self.replace_range(self.cursor_byte, self.cursor_byte, pasted);
        if was_empty && self.text.starts_with('/') {
            self.slash_suppressed_by_paste = true;
        }
    }

    /// Inserts pasted text, collapsing large payloads into an atomic placeholder chip.
    pub fn insert_pasted_text(&mut self, pasted: &str) {
        let char_count = pasted.chars().count();
        if char_count <= LARGE_PASTE_CHAR_THRESHOLD {
            self.insert_paste(pasted);
            return;
        }
        let placeholder = format!("[Pasted Content {char_count} chars]");
        let start = self.snap_cursor_start(self.cursor_byte);
        self.replace_range(start, start, &placeholder);
        let end = self.cursor_byte;
        let idx = self
            .pastes
            .partition_point(|(range, _)| range.start < start);
        self.pastes.insert(idx, (start..end, pasted.to_owned()));
    }

    /// Clears the buffer and resets cursor and paste suppression flags.
    pub fn clear(&mut self) {
        self.text.clear();
        self.confirmed_files.clear();
        self.images.clear();
        self.pastes.clear();
        self.cursor_byte = 0;
        self.slash_suppressed_by_paste = false;
    }

    /// Replaces the buffer with a new [`TextBuffer`] and returns the previous contents.
    #[must_use]
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Deletes the character immediately before the cursor, returning `true` if modified.
    pub fn backspace(&mut self) -> bool {
        let Some(prev) = self.prev_char_boundary(self.cursor_byte) else {
            return false;
        };
        self.replace_range(prev, self.cursor_byte, "");
        true
    }

    /// Deletes the character at the cursor, returning `true` if modified.
    pub fn delete(&mut self) -> bool {
        let Some(next) = self.next_char_boundary(self.cursor_byte) else {
            return false;
        };
        self.replace_range(self.cursor_byte, next, "");
        true
    }

    /// Deletes the word immediately before the cursor, returning `true` if modified.
    pub fn delete_word_back(&mut self) -> bool {
        let start = self.snap_cursor_start(self.prev_word_boundary(self.cursor_byte));
        if start == self.cursor_byte {
            return false;
        }
        self.replace_range(start, self.cursor_byte, "");
        true
    }

    /// Moves the cursor one character left, returning `true` if moved.
    pub fn move_left(&mut self) -> bool {
        let Some(prev) = self.prev_char_boundary(self.cursor_byte) else {
            return false;
        };
        self.cursor_byte = self.snap_cursor_start(prev);
        true
    }

    /// Moves the cursor one character right, returning `true` if moved.
    pub fn move_right(&mut self) -> bool {
        let Some(next) = self.next_char_boundary(self.cursor_byte) else {
            return false;
        };
        self.cursor_byte = self.snap_cursor(next);
        true
    }

    /// Moves the cursor left to the start of the previous word.
    pub fn move_word_left(&mut self) -> bool {
        let target = self.snap_cursor_start(self.prev_word_boundary(self.cursor_byte));
        if target == self.cursor_byte {
            return false;
        }
        self.cursor_byte = target;
        true
    }

    /// Moves the cursor right to the end of the next word.
    pub fn move_word_right(&mut self) -> bool {
        let target = self.snap_cursor(self.next_word_boundary(self.cursor_byte));
        if target == self.cursor_byte {
            return false;
        }
        self.cursor_byte = target;
        true
    }

    /// Moves the cursor to the start of the current line.
    pub fn move_line_start(&mut self) -> bool {
        let start = self.text[..self.cursor_byte]
            .rfind('\n')
            .map_or(0, |idx| idx + 1);
        if start == self.cursor_byte {
            return false;
        }
        self.cursor_byte = start;
        true
    }

    /// Moves the cursor to the end of the current line.
    pub fn move_line_end(&mut self) -> bool {
        let end = self.text[self.cursor_byte..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor_byte + rel);
        if end == self.cursor_byte {
            return false;
        }
        self.cursor_byte = end;
        true
    }

    /// Returns `true` when the buffer holds no line break (an empty buffer counts as one line).
    #[must_use]
    pub fn is_single_line(&self) -> bool {
        !self.text.contains('\n')
    }

    /// Moves the cursor up one line within multiline text; returns `false` if already on line 0.
    pub fn move_up_line(&mut self) -> bool {
        let Some(line_start) = self.text[..self.cursor_byte].rfind('\n').map(|i| i + 1) else {
            return false;
        };
        let col_chars = self.text[line_start..self.cursor_byte].chars().count();
        let prev_line_end = line_start - 1;
        let prev_line_start = self.text[..prev_line_end].rfind('\n').map_or(0, |i| i + 1);
        self.cursor_byte = byte_at_char_col(&self.text[prev_line_start..prev_line_end], col_chars)
            + prev_line_start;
        self.cursor_byte = self.snap_cursor(self.cursor_byte);
        true
    }

    /// Moves the cursor down one line within multiline text; returns `false` if on the last line.
    pub fn move_down_line(&mut self) -> bool {
        let Some(rel_nl) = self.text[self.cursor_byte..].find('\n') else {
            return false;
        };
        let line_start = self.text[..self.cursor_byte]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let col_chars = self.text[line_start..self.cursor_byte].chars().count();
        let next_line_start = self.cursor_byte + rel_nl + 1;
        let next_line_end = self.text[next_line_start..]
            .find('\n')
            .map_or(self.text.len(), |rel| next_line_start + rel);
        self.cursor_byte = byte_at_char_col(&self.text[next_line_start..next_line_end], col_chars)
            + next_line_start;
        self.cursor_byte = self.snap_cursor(self.cursor_byte);
        true
    }

    /// Replaces `[start..end]` with `replacement` and moves the cursor after `replacement`.
    pub fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        // Any edit crossing a marker removes the entire attachment.
        let start = self.snap_cursor_start(start);
        let end = self.snap_cursor(end);
        self.text.replace_range(start..end, replacement);
        self.cursor_byte = start + replacement.len();
        let shift = |range: &mut Range<usize>| {
            if range.end <= start {
                return true;
            }
            if range.start >= end {
                range.start = range.start - end + self.cursor_byte;
                range.end = range.end - end + self.cursor_byte;
                return true;
            }
            false
        };
        self.confirmed_files.retain_mut(shift);
        self.images.retain_mut(|(range, _)| shift(range));
        self.pastes.retain_mut(|(range, _)| shift(range));
        self.refresh_paste_suppression();
    }

    /// Returns byte ranges for file references in a prompt, including their leading markers.
    fn file_references(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let offset = if self.mode() == ComposerMode::Normal {
            0
        } else {
            self.text.len()
        };
        file_reference_ranges(&self.text, offset)
    }

    /// Returns confirmed references that still match whole tokens in the draft.
    pub(crate) fn confirmed_file_references(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        (!self.confirmed_files.is_empty())
            .then(|| {
                self.file_references()
                    .filter(|range| self.is_confirmed_file(range))
            })
            .into_iter()
            .flatten()
    }

    fn is_confirmed_file(&self, range: &Range<usize>) -> bool {
        self.confirmed_files
            .binary_search_by_key(&range.start, |file| file.start)
            .is_ok_and(|idx| self.confirmed_files[idx] == *range)
    }

    pub(crate) fn complete_file_reference(&mut self, range: Range<usize>, reference: &str) {
        let start = range.start;
        self.complete_word(range, reference, true);
        let idx = self
            .confirmed_files
            .partition_point(|file| file.start < start);
        self.confirmed_files
            .insert(idx, start..start + reference.len());
    }

    /// Detects an active file reference and returns its start and raw prefix up to the cursor.
    #[must_use]
    pub fn active_at_token(&self) -> Option<(usize, &str)> {
        let range = self.active_file_range()?;
        Some((range.start, &self.text[range.start + 1..self.cursor_byte]))
    }

    pub(crate) fn active_file_range(&self) -> Option<Range<usize>> {
        self.file_references().find(|range| {
            range.start < self.cursor_byte
                && self.cursor_byte <= range.end
                && !self
                    .atomic_ranges()
                    .any(|atomic| atomic.start < range.end && atomic.end > range.start)
                && !self.is_confirmed_file(range)
        })
    }

    pub(crate) fn complete_word(&mut self, mut range: Range<usize>, word: &str, add_space: bool) {
        if !add_space {
            self.replace_range(range.start, range.end, word);
            return;
        }
        let separator = match self.text.as_bytes().get(range.end) {
            Some(b' ' | b'\t') => {
                range.end += 1;
                &self.text[range.end - 1..range.end]
            }
            Some(b'\n') => "",
            _ => " ",
        };
        let replacement = format!("{word}{separator}");
        self.replace_range(range.start, range.end, &replacement);
    }

    fn refresh_paste_suppression(&mut self) {
        if self.text.is_empty() || !self.text.starts_with('/') {
            self.slash_suppressed_by_paste = false;
        }
    }

    fn prev_char_boundary(&self, pos: usize) -> Option<usize> {
        if pos == 0 {
            return None;
        }
        self.text[..pos].char_indices().next_back().map(|(i, _)| i)
    }

    fn next_char_boundary(&self, pos: usize) -> Option<usize> {
        if pos >= self.text.len() {
            return None;
        }
        self.text[pos..]
            .chars()
            .next()
            .map(|ch| pos + ch.len_utf8())
    }

    fn prev_word_boundary(&self, pos: usize) -> usize {
        let mut cur = pos;
        while let Some(prev) = self.prev_char_boundary(cur) {
            let ch = self.text[prev..cur].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            cur = prev;
        }
        while let Some(prev) = self.prev_char_boundary(cur) {
            let ch = self.text[prev..cur].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            cur = prev;
        }
        cur
    }

    fn next_word_boundary(&self, pos: usize) -> usize {
        let mut cur = pos;
        while let Some(next) = self.next_char_boundary(cur) {
            let ch = self.text[cur..next].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            cur = next;
        }
        while let Some(next) = self.next_char_boundary(cur) {
            let ch = self.text[cur..next].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            cur = next;
        }
        cur
    }
}

fn byte_at_char_col(line: &str, col: usize) -> usize {
    line.char_indices()
        .nth(col)
        .map_or(line.len(), |(byte_idx, _)| byte_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_paste_stays_inline_and_large_paste_collapses() {
        let mut buf = TextBuffer::new();
        let small = "a".repeat(LARGE_PASTE_CHAR_THRESHOLD);
        buf.insert_pasted_text(&small);
        assert_eq!(buf.as_str(), small);
        assert!(!buf.has_pasted_content());

        buf.clear();
        let large = format!("{}中", "x\n".repeat(1464));
        assert_eq!(large.chars().count(), 2929);
        buf.insert_pasted_text(&large);
        assert_eq!(buf.as_str(), "[Pasted Content 2929 chars]");
        assert!(buf.has_pasted_content());
        assert_eq!(buf.expanded_text(), large);
        assert_eq!(buf.mode(), ComposerMode::Normal);
    }

    #[test]
    fn large_paste_cursor_movement_skips_placeholder() {
        let mut buf = TextBuffer::new();
        buf.insert_pasted_text(&"a".repeat(2929));
        let chip_len = "[Pasted Content 2929 chars]".len();
        assert_eq!(buf.cursor_byte(), chip_len);
        assert!(buf.move_left());
        assert_eq!(buf.cursor_byte(), 0);
        assert!(buf.move_right());
        assert_eq!(buf.cursor_byte(), chip_len);
        assert!(buf.move_word_left());
        assert_eq!(buf.cursor_byte(), 0);
        assert!(buf.move_word_right());
        assert_eq!(buf.cursor_byte(), chip_len);
        assert!(buf.place_cursor(5));
        assert_eq!(buf.cursor_byte(), chip_len);
    }

    #[test]
    fn large_paste_backspace_removes_entire_placeholder() {
        let mut buf = TextBuffer::new();
        buf.insert_pasted_text(&"a".repeat(2929));
        assert!(buf.backspace());
        assert!(buf.is_empty());
        assert!(!buf.has_pasted_content());
        assert_eq!(buf.expanded_text(), "");
    }

    #[test]
    fn multiple_pastes_track_independent_ranges_across_edits() {
        let mut buf = TextBuffer::new();
        let first = "甲".repeat(1200);
        let second = "乙".repeat(1200);
        buf.insert_pasted_text(&first);
        buf.insert_char(' ');
        buf.insert_pasted_text(&second);
        assert_eq!(
            buf.as_str(),
            "[Pasted Content 1200 chars] [Pasted Content 1200 chars]"
        );

        let pill_len = "[Pasted Content 1200 chars]".len();
        assert!(buf.place_cursor(0));
        buf.insert_paste("开头 ");
        assert!(buf.move_word_right());
        assert_eq!(buf.cursor_byte(), "开头 ".len() + pill_len);
        assert!(buf.delete_word_back());
        assert_eq!(buf.as_str(), "开头  [Pasted Content 1200 chars]");
        assert_eq!(buf.expanded_text(), format!("开头  {second}"));

        assert!(buf.place_cursor("开头  ".len()));
        assert!(buf.delete());
        assert_eq!(buf.as_str(), "开头  ");
        assert!(!buf.has_pasted_content());
    }

    #[test]
    fn large_paste_with_newlines_forces_normal_mode_for_slash_and_keeps_shell_expansion() {
        let mut buf = TextBuffer::new();
        let slash_paste = format!("/model\n{}", "a".repeat(1000));
        buf.insert_pasted_text(&slash_paste);
        assert_eq!(buf.mode(), ComposerMode::Normal);

        buf.clear();
        buf.insert_char('/');
        buf.insert_pasted_text(&slash_paste);
        assert_eq!(buf.mode(), ComposerMode::Normal);

        buf.clear();
        buf.insert_paste("!echo ");
        let payload = "z".repeat(1500);
        buf.insert_pasted_text(&payload);
        assert_eq!(buf.mode(), ComposerMode::InlineShell);
        assert_eq!(buf.as_str(), "!echo [Pasted Content 1500 chars]");
        assert_eq!(buf.expanded_text(), format!("!echo {payload}"));
    }
}
