//! Logical text travels alongside layout, before gutters and visual padding are painted.

use std::ops::{Deref, DerefMut, Range};
use std::path::Path;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::text::Line;

use crate::contracts::selection::{PathLink, TextMap, TextSelection};
use crate::ui::theme::ThemePalette;

/// Byte range in logical content, independent of gutters and terminal cell widths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathSpan {
    pub bytes: Range<usize>,
    pub target: PathLink<Arc<Path>>,
}

/// Distribute ordered links across wrapped lines before the selection index
/// combines the lines into a block. A wrap may consume a space or a newline.
pub(crate) fn attach_links(rows: &mut [RenderedLine], mut links: &[PathSpan]) {
    let mut start = 0;
    for (index, line) in rows.iter_mut().enumerate() {
        if links.is_empty() {
            break;
        }
        if index != 0 {
            start += line.separator.len();
        }
        let end = start + line.source.as_ref().map_or(0, String::len);
        links = &links[links.partition_point(|link| link.bytes.end <= start)..];
        for link in links.iter().take_while(|link| link.bytes.start < end) {
            line.links.push(PathSpan {
                bytes: link.bytes.start.saturating_sub(start)..link.bytes.end.min(end) - start,
                target: link.target.clone(),
            });
        }
        start = end;
    }
}

/// A visual line and the part of it that can be selected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RenderedLine {
    pub line: Line<'static>,
    pub links: Vec<PathSpan>,
    pub prefix: usize,
    pub column: usize,
    pub code: Option<Arc<str>>,
    pub bytes: Option<Range<usize>>,
    pub text: Arc<str>,
    source: Option<String>,
    separator: &'static str,
}

impl RenderedLine {
    /// By default labels, rules and other decorations have no logical text.
    pub fn from(line: impl Into<Line<'static>>) -> Self {
        Self {
            line: line.into(),
            ..Self::default()
        }
    }

    pub fn content(mut self, prefix: usize, text: String) -> Self {
        self.prefix = prefix;
        self.source = Some(text);
        self.separator = "\n";
        self
    }

    pub fn wrapped(mut self, separator: &'static str, column: usize) -> Self {
        self.separator = separator;
        self.column = column;
        self
    }

    pub fn blank() -> Self {
        Self::default().content(0, String::new())
    }
}

impl Deref for RenderedLine {
    type Target = Line<'static>;
    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

impl DerefMut for RenderedLine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.line
    }
}

impl std::fmt::Display for RenderedLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.line.fmt(f)
    }
}

/// Build one shared snapshot per block. Selection keeps only the text after cache eviction.
pub(crate) fn index_lines(lines: &mut [RenderedLine]) {
    let mut text = String::new();
    let mut started = false;
    for row in &mut *lines {
        if let Some(source) = row.source.take() {
            if started {
                text.push_str(row.separator);
            }
            started = true;
            let start = text.len();
            text.push_str(&source);
            row.bytes = Some(start..text.len());
        }
    }
    let text: Arc<str> = text.into();
    for row in lines {
        row.text = Arc::clone(&text);
    }
}

pub(crate) fn highlight(
    buf: &mut Buffer,
    map: &TextMap,
    selection: &TextSelection,
    palette: &ThemePalette,
) {
    let style = palette.text_selection();
    for row in &map.rows {
        let Some(range) = selection.range(&row.block) else {
            continue;
        };
        for cell in &row.cells {
            if cell.bytes.start < range.end && cell.bytes.end > range.start {
                for x in cell.columns.clone() {
                    if let Some(cell) = buf.cell_mut((x, row.y)) {
                        cell.set_style(style);
                    }
                }
            }
        }
    }
}
