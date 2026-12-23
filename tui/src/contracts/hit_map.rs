//! Lightweight read-only geometry snapshot emitted by `ui` and queried by `input`.

use vela_protocol::SessionId;

use super::ids::TimelineItemId;
use super::input_event::{ApprovalEvent, QueueEvent, SessionChoice, SidebarTab};

/// Terminal cell rectangle used for hit testing without leaking rendering crate types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectArea {
    /// Zero-based left column.
    pub x: u16,
    /// Zero-based top row.
    pub y: u16,
    /// Width in terminal columns.
    pub width: u16,
    /// Height in terminal rows.
    pub height: u16,
}

impl RectArea {
    /// Creates a new [`RectArea`].
    #[must_use]
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns `true` if `(col, row)` falls inside this rectangle.
    #[must_use]
    pub const fn contains(self, col: u16, row: u16) -> bool {
        let right = self.x.saturating_add(self.width);
        let bottom = self.y.saturating_add(self.height);
        col >= self.x && col < right && row >= self.y && row < bottom
    }
}

/// Interactive target associated with a rendered [`RectArea`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    /// Dimmed backdrop behind a centered modal overlay.
    ModalBackdrop,
    /// Scrollable/interactive body of the active modal overlay.
    OverlayBody,
    /// Action button in the single-key approval bar.
    ApprovalButton(ApprovalEvent),
    /// Action button in the paused-queue pill.
    QueueAction(QueueEvent),
    /// Specific session row inside the sidebar.
    SidebarSession(SessionId),
    /// Trashed session row, selectable without opening it.
    SidebarTrashedSession(SessionId),
    /// Sidebar tab label.
    SidebarTab(SidebarTab),
    /// Button inside a session confirmation.
    SessionChoice(SessionId, SessionChoice),
    /// Button in the empty-trash confirmation.
    EmptyTrashChoice(SessionChoice),
    /// Open the empty-trash confirmation.
    SidebarEmptyTrash,
    /// Close button in the session sidebar header.
    SidebarClose,
    /// General sidebar area (background / scroll target).
    SidebarArea,
    /// Specific collapsible/inspectable card in the timeline.
    TimelineCard(TimelineItemId),
    /// Expandable inline diff and its first visible row relative to the timeline.
    TimelineDiff(TimelineItemId, u16),
    /// Expandable shell tool card and the timeline row used to anchor it.
    TimelineToolDetails(TimelineItemId, u16),
    /// General timeline area (scroll / focus target).
    TimelineArea,
    /// Composer input area.
    ComposerArea,
    /// General inline completion popup area (wheel scroll target).
    CompletionPopup,
    /// Specific candidate row inside the inline completion popup (click to accept).
    CompletionItem(usize),
}

/// Maximal scrollable offsets reported for each surface in the current frame.
///
/// Emitted by `ui` alongside the [`HitMap`] so the reducer can clamp scroll positions
/// to real content length. A surface without a measured extent reports `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollExtents {
    /// Highest reachable timeline line offset measured from the bottom.
    pub timeline: Option<usize>,
    /// First display line of the live answer, including its speaker label.
    pub timeline_answer: Option<(TimelineItemId, usize)>,
    /// Bottom offset after anchoring a card or a previously visible answer.
    pub timeline_anchor_offset: Option<usize>,
    /// Highest reachable first wrapped row in the composer.
    pub composer: Option<usize>,
    /// First wrapped row the composer would show while following the cursor.
    pub composer_cursor_offset: usize,
    /// Highest reachable sidebar row offset above the viewport top.
    pub sidebar: Option<usize>,
    /// Sidebar viewport height in rows, used to keep the cursor row visible.
    pub sidebar_visible_rows: Option<usize>,
    /// Highest reachable overlay body line offset above the viewport top.
    pub overlay: Option<usize>,
}

/// A single rendered region and its interactive target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitRegion {
    /// Terminal cell rectangle.
    pub area: RectArea,
    /// Target hit when the pointer interacts with `area`.
    pub target: HitTarget,
}

/// Frame-local geometry index produced by `ui` in bottom-to-top paint order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HitMap {
    pub(crate) text: super::selection::TextMap,
    regions: Vec<HitRegion>,
    scroll_extents: ScrollExtents,
}

impl HitMap {
    /// Creates an empty [`HitMap`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a painted region in draw order (later regions have higher z-order).
    pub fn push(&mut self, area: RectArea, target: HitTarget) {
        self.regions.push(HitRegion { area, target });
    }

    /// Clears all recorded regions while retaining allocated capacity.
    pub fn clear(&mut self) {
        self.regions.clear();
        self.text = super::selection::TextMap::default();
        self.scroll_extents = ScrollExtents::default();
    }

    /// Returns all recorded regions in draw order.
    #[must_use]
    pub fn regions(&self) -> &[HitRegion] {
        &self.regions
    }

    /// Records the maximal scrollable offsets reached by this frame's layout.
    pub fn set_scroll_extents(&mut self, extents: ScrollExtents) {
        self.scroll_extents = extents;
    }

    /// Returns mutable access to this frame's scroll extents.
    pub fn scroll_extents_mut(&mut self) -> &mut ScrollExtents {
        &mut self.scroll_extents
    }

    /// Returns the maximal scrollable offsets reported by this frame.
    #[must_use]
    pub const fn scroll_extents(&self) -> ScrollExtents {
        self.scroll_extents
    }

    /// Finds the topmost [`HitTarget`] containing `(col, row)`.
    #[must_use]
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&HitTarget> {
        self.regions
            .iter()
            .rev()
            .find(|region| region.area.contains(col, row))
            .map(|region| &region.target)
    }
}
