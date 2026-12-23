//! Frame-local hit testing and durable logical ranges for mouse selection.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{RectArea, TimelineItemId};

/// A timeline link, shared by wrapped cells and rooted in the session on click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathLink<P = PathBuf> {
    /// Use only the path supplied by the author or filesystem tool.
    Exact(P),
    /// A bare filename in assistant prose can also name a file deeper in the workspace.
    WorkspaceFile(P),
}

impl PathLink<Arc<Path>> {
    pub(crate) fn from_prose(path: Arc<Path>) -> Self {
        // Test the original spelling before joining. Even "./name" and "name/"
        // are explicit paths, though Path's component comparisons normalize them.
        if path.file_name() == Some(path.as_os_str()) && !path.to_string_lossy().contains('\\') {
            Self::WorkspaceFile(path)
        } else {
            Self::Exact(path)
        }
    }
}

impl<P: AsRef<Path>> PathLink<P> {
    /// The literal path to try first, also used for copying over SSH.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Exact(path) | Self::WorkspaceFile(path) => path.as_ref(),
        }
    }

    fn rooted(&self, root: &Path) -> PathLink {
        match self {
            Self::Exact(path) => PathLink::Exact(root.join(path)),
            Self::WorkspaceFile(path) => PathLink::WorkspaceFile(root.join(path)),
        }
    }
}

/// Selection actions shared between input and the state reducer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionEvent {
    /// Start or extend a highlight. A release may also request automatic copy.
    Set(Box<TextSelection>),
    /// Clear the selection without affecting keyboard focus.
    Clear,
    /// Explicitly copy and dismiss the current selection.
    Copy,
    /// Copy an entire fenced code block.
    CopyCode(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockId {
    Item(TimelineItemId),
    Live,
    Composer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextBlock {
    pub id: BlockId,
    pub order: usize,
    pub text: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextCell {
    pub columns: Range<u16>,
    pub bytes: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextRow {
    pub block: TextBlock,
    pub y: u16,
    pub cells: Vec<TextCell>,
    pub bytes: Range<usize>,
}

impl TextRow {
    fn at(&self, x: u16) -> Range<usize> {
        for cell in &self.cells {
            if x < cell.columns.start {
                return cell.bytes.start..cell.bytes.start;
            }
            if cell.columns.contains(&x) {
                return cell.bytes.clone();
            }
        }
        self.bytes.end..self.bytes.end
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextMap {
    pub timeline: Option<RectArea>,
    pub first_line: usize,
    pub composer_start: Option<usize>,
    pub composer_cursor: Option<(u16, u16)>,
    pub composer_stdin: bool,
    pub composer_prefix: usize,
    /// Display offsets where the draft contains a hidden reference marker or escape.
    pub composer_hidden: Vec<usize>,
    pub rows: Vec<TextRow>,
    pub buttons: Vec<(RectArea, Arc<str>)>,
    pub path_root: PathBuf,
    pub paths: Vec<(RectArea, PathLink<Arc<Path>>)>,
}

impl TextMap {
    /// Only painted path cells match. Do not snap whitespace to nearby text.
    pub fn path_at(&self, x: u16, y: u16) -> Option<PathLink> {
        let (_, path) = self.paths.iter().find(|(area, _)| area.contains(x, y))?;
        Some(path.rooted(&self.path_root))
    }

    /// Clicks outside the painted text snap to the closest boundary on this exact row.
    pub fn composer_byte(&self, x: u16, y: u16) -> Option<usize> {
        let row = self
            .rows
            .iter()
            .rev()
            .find(|row| row.y == y && row.block.id == BlockId::Composer)?;
        let byte =
            row.cells
                .iter()
                .find(|cell| x < cell.columns.end)
                .map_or(row.bytes.end, |cell| {
                    // The right half of a wide glyph places the caret after the whole grapheme.
                    if x >= cell.columns.start && x - cell.columns.start >= cell.columns.end - x {
                        cell.bytes.end
                    } else {
                        cell.bytes.start
                    }
                });
        Some(self.composer_prefix + byte + self.composer_hidden.partition_point(|&at| at < byte))
    }

    fn hit(&self, x: u16, y: u16, composer: bool) -> Option<Endpoint> {
        // Each surface emits its rows top to bottom. In a gap, keep both
        // boundaries so reversing the drag doesn't include the opposite row.
        let mut above = None;
        for row in &self.rows {
            if (row.block.id == BlockId::Composer) != composer || row.cells.is_empty() {
                continue;
            }
            let order = row.block.order;
            if row.y == y {
                let bytes = row.at(x);
                return Some(Endpoint {
                    start: (order, bytes.start),
                    end: (order, bytes.end),
                });
            }
            if row.y > y {
                let start = (order, row.bytes.start);
                return Some(Endpoint {
                    start,
                    end: above.unwrap_or(start),
                });
            }
            above = Some((order, row.bytes.end));
        }
        above.map(|end| Endpoint { start: end, end })
    }

    pub fn begin(&self, x: u16, y: u16, composer: bool) -> Option<TextSelection> {
        if composer && self.composer_stdin {
            return None;
        }
        let anchor = self.hit(x, y, composer)?;
        let mut selection = TextSelection {
            composer,
            anchor,
            focus: anchor,
            blocks: BTreeMap::new(),
            pointer: None,
            viewport: None,
        };
        selection.remember(self, anchor);
        Some(selection)
    }
}

pub(crate) fn cell_width(symbol: &str, column: usize) -> usize {
    if symbol == "\t" {
        4 - column % 4
    } else {
        symbol.width()
    }
}

impl TextBlock {
    pub fn row(
        &self,
        area: RectArea,
        bytes: Range<usize>,
        tab_column: usize,
        cursor: Option<usize>,
    ) -> TextRow {
        let text = self.text.get(bytes.clone()).unwrap_or_default();
        let mut x = area.x;
        let mut column = tab_column;
        let mut cells = Vec::with_capacity(text.len().min(usize::from(area.width)));
        for (byte, symbol) in text.grapheme_indices(true) {
            let start = bytes.start + byte;
            if cursor == Some(start) {
                x = x.saturating_add(1);
            }
            let width = cell_width(symbol, column);
            column += width;
            let end = x.saturating_add(u16::try_from(width).unwrap_or(u16::MAX));
            if end > area.x.saturating_add(area.width) {
                break;
            }
            cells.push(TextCell {
                columns: x..end,
                bytes: start..start + symbol.len(),
            });
            x = end;
        }
        TextRow {
            block: self.clone(),
            y: area.y,
            cells,
            bytes,
        }
    }
}

/// (Block order, byte offset) in reading order.
type Position = (usize, usize);

/// A glyph contributes its whole range. A vertical gap contributes the next
/// row's start when leading a selection and the previous row's end when trailing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint {
    start: Position,
    end: Position,
}

/// Logical endpoints and snapshots of the blocks traversed while dragging.
/// Offscreen blocks remain copyable even after the render cache evicts their lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSelection {
    composer: bool,
    anchor: Endpoint,
    focus: Endpoint,
    blocks: BTreeMap<usize, TextBlock>,
    pub(crate) pointer: Option<(u16, u16)>,
    pub(crate) viewport: Option<usize>,
}

impl TextSelection {
    pub(crate) fn starts_on_text(&self) -> bool {
        self.anchor.start < self.anchor.end
    }

    fn remember(&mut self, map: &TextMap, focus: Endpoint) {
        for row in &map.rows {
            let block = &row.block;
            if (block.id == BlockId::Composer) != self.composer {
                continue;
            }
            let saved = self
                .blocks
                .entry(block.order)
                .or_insert_with(|| block.clone());
            // A gap can straddle two messages. Both offsets must refer to the
            // same snapshots as the current frame, especially during streaming.
            if block.order == focus.start.0 || block.order == focus.end.0 {
                if saved.id != block.id {
                    return;
                }
                if !Arc::ptr_eq(&saved.text, &block.text) {
                    saved.text = block.text.clone();
                }
            }
        }
        self.focus = focus;
    }

    pub(crate) fn extend(&mut self, map: &TextMap, x: u16, y: u16) {
        self.pointer = Some((x, y));
        self.viewport = (!self.composer).then_some(map.first_line);
        if let Some(focus) = map.hit(x, y, self.composer) {
            self.remember(map, focus);
        }
    }

    pub(crate) fn expand(&mut self, line: bool) {
        let (order, pos) = self.anchor.start;
        let Some(block) = self.blocks.get(&order) else {
            return;
        };
        let text = &block.text;
        let range = if line {
            let start = text[..pos].rfind('\n').map_or(0, |idx| idx + 1);
            let end = text[pos..].find('\n').map_or(text.len(), |idx| pos + idx);
            start..end
        } else if let Some((idx, word)) = text
            .split_word_bound_indices()
            .find(|(idx, word)| (*idx..*idx + word.len()).contains(&pos))
        {
            idx..idx + word.len()
        } else {
            return;
        };
        self.anchor = Endpoint {
            start: (order, range.start),
            end: (order, range.end),
        };
        self.focus = self.anchor;
    }

    pub(crate) fn scroll(&self, map: &TextMap) -> Option<(u16, u16, i16)> {
        let (x, y) = self.pointer?;
        let area = map.timeline?;
        if self.composer || area.height < 2 {
            return None;
        }
        let delta = if y <= area.y {
            -1
        } else if y >= area.y + area.height - 1 {
            1
        } else {
            return None;
        };
        Some((x, y, delta))
    }

    pub(crate) fn range(&self, block: &TextBlock) -> Option<Range<usize>> {
        let first = self.anchor.min(self.focus).start;
        let last = self.anchor.max(self.focus).end;
        if first >= last
            || !(first.0..=last.0).contains(&block.order)
            || self.blocks.get(&block.order)?.id != block.id
        {
            return None;
        }
        let start = if block.order == first.0 { first.1 } else { 0 };
        let end = if block.order == last.0 {
            last.1
        } else {
            block.text.len()
        };
        Some(start..end)
    }

    /// Selected text in reading order, independent of drag direction or viewport.
    #[must_use]
    pub fn text(&self) -> String {
        self.blocks
            .values()
            .filter_map(|block| {
                let range = self.range(block)?;
                block.text.get(range).filter(|s| !s.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}
