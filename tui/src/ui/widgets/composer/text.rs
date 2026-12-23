//! Projects editable composer text into styled display ranges and wrapped rows.

use std::borrow::Cow;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

use crate::state::store::composer::file_reference_escape;
use crate::state::store::{AppStore, ComposerMode};

use super::super::markdown::wrap_plain_text_by;
use crate::contracts::selection::cell_width;

pub(super) const SHELL_LABEL: &str = "run shell: ";
pub(super) const STDIN_LABEL: &str = "stdin › ";

pub(super) fn display_width(text: &str) -> usize {
    let mut parts = text.split('\t');
    let mut column = parts.next().unwrap_or_default().width();
    for part in parts {
        column += cell_width("\t", column) + part.width();
    }
    column
}

/// Expand tabs for painting only, relative to the row before the soft cursor was inserted.
pub(super) fn display_span(text: &str, range: Range<usize>) -> Cow<'_, str> {
    let part = &text[range.clone()];
    if !part.contains('\t') {
        return Cow::Borrowed(part);
    }
    let mut column = display_width(&text[..range.start]);
    let mut expanded = String::new();
    for segment in part.split_inclusive('\t') {
        let content = segment.trim_end_matches('\t');
        expanded.push_str(content);
        column += content.width();
        if segment.ends_with('\t') {
            let spaces = cell_width("\t", column);
            expanded.push_str(&"    "[..spaces]);
            column += spaces;
        }
    }
    Cow::Owned(expanded)
}

#[derive(Clone, Copy)]
pub(super) enum Highlight {
    Prefix,
    File,
    Skill,
}

/// Visible composer text and the byte mapping back to the editable buffer.
pub(crate) struct ComposerText {
    pub(super) text: String,
    pub(super) mode: ComposerMode,
    pub(super) stdin_active: bool,
    cursor_byte: usize,
    pub(super) hidden: Vec<usize>,
    highlights: Vec<(Range<usize>, Highlight)>,
}

impl ComposerText {
    pub(crate) fn new(store: &AppStore) -> Self {
        let buffer = &store.composer.buffer;
        let stdin_active = store.is_shell_stdin_active();
        let mode = buffer.mode();
        let raw = buffer.as_str();
        let mut text = String::with_capacity(raw.len() + STDIN_LABEL.len());
        let mut hidden = Vec::new();
        let mut highlights = Vec::new();
        let mut prev_end = 0;
        if stdin_active {
            text.push_str(STDIN_LABEL);
            highlights.push((0..STDIN_LABEL.len(), Highlight::Prefix));
        } else if mode == ComposerMode::InlineShell {
            text.push_str(SHELL_LABEL);
            prev_end = 1;
            highlights.push((0..SHELL_LABEL.len(), Highlight::Prefix));
        }
        if stdin_active {
            text.push_str(raw);
            let cursor_byte = STDIN_LABEL.len() + buffer.cursor_byte();
            return Self {
                text,
                mode,
                stdin_active,
                cursor_byte,
                hidden,
                highlights,
            };
        }
        for (range, kind) in references(store) {
            // An escaped space in a confirmed file path can precede a literal dollar sign.
            if range.start < prev_end {
                continue;
            }
            text.push_str(&raw[prev_end..range.start]);
            let start = text.len();
            hidden.push(range.start);
            let mut chars = raw[range.start + 1..range.end].char_indices().peekable();
            while let Some((byte, ch)) = chars.next() {
                if ch == '\\'
                    && chars
                        .peek()
                        .is_some_and(|&(_, next)| file_reference_escape(next))
                {
                    hidden.push(range.start + 1 + byte);
                    text.extend(chars.next().map(|(_, next)| next));
                } else {
                    text.push(ch);
                }
            }
            highlights.push((start..text.len(), kind));
            prev_end = range.end;
        }
        text.push_str(&raw[prev_end..]);
        let mut projection = Self {
            text,
            mode,
            stdin_active,
            cursor_byte: 0,
            hidden,
            highlights,
        };
        for range in buffer.image_ranges().chain(buffer.paste_ranges()) {
            let start = projection.display_byte(range.start);
            projection
                .highlights
                .push((start..start + range.len(), Highlight::File));
        }
        projection
            .highlights
            .sort_unstable_by_key(|(range, _)| range.start);
        projection.cursor_byte = projection.display_byte(buffer.cursor_byte());
        projection
    }

    pub(crate) fn max_line_width(&self) -> usize {
        self.text.split('\n').map(display_width).max().unwrap_or(0)
    }

    pub(crate) fn row_count(&self, max_width: usize) -> usize {
        self.wrap(max_width).len()
    }

    pub(crate) fn column_at(&self, raw_byte: usize, max_width: usize) -> usize {
        let byte = self.display_byte(raw_byte);
        let lines = self.wrap(max_width);
        lines
            .iter()
            .rev()
            .find(|line| line.start <= byte)
            .and_then(|line| line.text.get(..byte - line.start))
            .map_or(0, display_width)
    }

    fn display_byte(&self, raw_byte: usize) -> usize {
        if self.mode == ComposerMode::InlineShell {
            return SHELL_LABEL.len() + raw_byte.saturating_sub(1);
        }
        raw_byte - self.hidden.partition_point(|&byte| byte < raw_byte)
    }

    pub(super) fn wrap(&self, max_width: usize) -> Vec<WrappedComposerLine> {
        let mut rows: Vec<WrappedComposerLine> = Vec::new();
        let mut start = 0;
        for line in self.text.split('\n') {
            for text in wrap_plain_text_by(line, max_width, cell_width) {
                let end = start + text.len();
                let cursor_byte = (start..=end)
                    .contains(&self.cursor_byte)
                    .then(|| self.cursor_byte - start);
                if cursor_byte == Some(0)
                    && let Some(prev) = rows.last_mut()
                    && prev.start + prev.text.len() == start
                {
                    prev.cursor_byte = None;
                }
                let first = self
                    .highlights
                    .partition_point(|(range, _)| range.end <= start);
                let highlights = self.highlights[first..]
                    .iter()
                    .take_while(|(range, _)| range.start < end)
                    .filter_map(|(range, kind)| {
                        let from = range.start.max(start);
                        let to = range.end.min(end);
                        (from < to).then(|| (from - start..to - start, *kind))
                    })
                    .collect();
                rows.push(WrappedComposerLine {
                    text,
                    start,
                    cursor_byte,
                    highlights,
                });
                start = end;
            }
            start += 1;
        }
        rows
    }
}

fn references(store: &AppStore) -> Vec<(Range<usize>, Highlight)> {
    let buffer = &store.composer.buffer;
    let mut refs: Vec<_> = buffer
        .confirmed_file_references()
        .map(|range| (range, Highlight::File))
        .collect();
    let skills = &store.config.extensions.skills;
    let raw = buffer.as_str();
    if buffer.mode() == ComposerMode::Normal && !skills.is_empty() && raw.contains('$') {
        refs.extend(vela_core::skill_mentions(raw).filter_map(|name| {
            skills
                .binary_search_by(|skill| skill.name.as_str().cmp(name))
                .ok()?;
            let range = raw.substr_range(name)?;
            Some((range.start - 1..range.end, Highlight::Skill))
        }));
        refs.sort_unstable_by_key(|(range, _)| range.start);
    }
    refs
}

pub(super) struct WrappedComposerLine {
    pub(super) text: String,
    pub(super) start: usize,
    pub(super) cursor_byte: Option<usize>,
    pub(super) highlights: Vec<(Range<usize>, Highlight)>,
}
