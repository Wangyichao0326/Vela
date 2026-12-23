//! Transient mouse gesture tracking (double-click timing and drag origin).

use std::time::{Duration, Instant};

/// Tracks transient pointer gestures entirely inside the `input` subsystem.
#[derive(Debug, Clone, Default)]
pub(crate) struct MouseTracker {
    last_left_click: Option<ClickSample>,
    drag_origin: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy)]
struct ClickSample {
    at: Instant,
    col: u16,
    row: u16,
}

/// Classification of a left mouse button press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClickKind {
    Single,
    Double,
}

impl MouseTracker {
    /// Clears all transient click/drag state (called during `suspend`).
    pub(crate) fn reset(&mut self) {
        self.last_left_click = None;
        self.drag_origin = None;
    }

    /// Records a left button press at `(col, row)` and classifies it as single or double click.
    pub(crate) fn record_left_down(
        &mut self,
        col: u16,
        row: u16,
        now: Instant,
        double_click_ms: u64,
    ) -> ClickKind {
        self.drag_origin = Some((col, row));

        let threshold = Duration::from_millis(double_click_ms);
        if let Some(prev) = self.last_left_click
            && now.saturating_duration_since(prev.at) <= threshold
            && col.abs_diff(prev.col) <= 1
            && row == prev.row
        {
            self.last_left_click = None;
            return ClickKind::Double;
        }

        self.last_left_click = Some(ClickSample { at: now, col, row });
        ClickKind::Single
    }

    /// Updates drag tracking on pointer drag.
    pub(crate) fn record_left_drag(&mut self, col: u16, row: u16) {
        if self.drag_origin.is_none() {
            self.drag_origin = Some((col, row));
        }
    }

    /// Ends any active drag sequence on left button release.
    pub(crate) fn record_left_up(&mut self) {
        self.drag_origin = None;
    }

    /// Returns the active drag origin, if any.
    pub(crate) const fn drag_origin(&self) -> Option<(u16, u16)> {
        self.drag_origin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_double_click_within_threshold_and_resets_afterwards() {
        let mut tracker = MouseTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.record_left_down(10, 5, t0, 350), ClickKind::Single);
        assert_eq!(
            tracker.record_left_down(10, 5, t0 + Duration::from_millis(200), 350),
            ClickKind::Double
        );
        // Third click starts a fresh sequence rather than firing another Double.
        assert_eq!(
            tracker.record_left_down(10, 5, t0 + Duration::from_millis(250), 350),
            ClickKind::Single
        );
        // Click beyond 350ms is Single.
        assert_eq!(
            tracker.record_left_down(10, 5, t0 + Duration::from_millis(700), 350),
            ClickKind::Single
        );
    }

    #[test]
    fn reset_clears_drag_origin_and_click_history() {
        let mut tracker = MouseTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.record_left_down(4, 8, t0, 350), ClickKind::Single);
        tracker.record_left_drag(6, 9);
        assert_eq!(tracker.drag_origin(), Some((4, 8)));

        tracker.reset();
        assert_eq!(tracker.drag_origin(), None);
        assert_eq!(
            tracker.record_left_down(4, 8, t0 + Duration::from_millis(50), 350),
            ClickKind::Single
        );
    }
}
