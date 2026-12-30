//! Stateless view widgets and markdown rendering adapters.

pub mod chrome;
pub mod composer;
pub mod divider;
pub mod markdown;
pub mod overlays;
pub(crate) mod selection;
pub mod sidebar;
pub mod starfield;
pub mod timeline;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;

use crate::contracts::RectArea;

/// Converts a `ratatui::layout::Rect` into a crate-neutral [`RectArea`].
#[must_use]
pub const fn rect_to_area(rect: Rect) -> RectArea {
    RectArea::new(rect.x, rect.y, rect.width, rect.height)
}

/// Paints a single [`Line`] at `(x, y)` clipped to `max_width` columns.
pub fn paint_line(buf: &mut Buffer, x: u16, y: u16, max_width: u16, line: &Line<'_>) {
    if max_width == 0 || y >= buf.area.bottom() {
        return;
    }
    let rect = Rect::new(x, y, max_width.min(buf.area.right().saturating_sub(x)), 1);
    if rect.width == 0 {
        return;
    }
    buf.set_line(rect.x, rect.y, line, rect.width);
}

/// Fills `area` with styled spaces, clearing any character split by its left edge.
pub fn fill_surface(buf: &mut Buffer, area: Rect, style: Style) {
    let clipped = area.intersection(buf.area);
    if clipped.is_empty() {
        return;
    }

    for y in clipped.y..clipped.bottom() {
        // The terminal skips continuation cells of a wide character during diffing.
        if let Some(x) = (buf.area.x..clipped.x)
            .rev()
            .find(|&x| buf[(x, y)].symbol() != " ")
            && x.saturating_add(buf[(x, y)].cell_width()) > clipped.x
        {
            let cell = &mut buf[(x, y)];
            let background = cell.bg;
            cell.reset();
            cell.set_bg(background);
        }
        for x in clipped.x..clipped.right() {
            let cell = &mut buf[(x, y)];
            cell.reset();
            cell.set_style(style);
        }
    }
}

/// Formats a token count with a compact `k` suffix, truncating to one decimal.
///
/// Counts below 1,000 are printed verbatim; larger counts never round up, so a usage badge
/// cannot overstate consumption (`4_299` renders as `4.2k`).
#[must_use]
pub fn format_k(tokens: u64) -> String {
    if tokens >= 1_000 {
        let tenths = tokens / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn format_k_truncates_instead_of_rounding() {
        assert_eq!(format_k(0), "0");
        assert_eq!(format_k(999), "999");
        assert_eq!(format_k(1_000), "1k");
        assert_eq!(format_k(4_299), "4.2k");
        assert_eq!(format_k(20_000), "20k");
    }

    #[test]
    fn opaque_surface_over_a_wide_character_updates_its_left_edge() {
        let area = Rect::new(0, 0, 10, 2);
        let surface = Rect::new(3, 0, 4, 1);
        let mut before = Buffer::empty(area);
        for y in 0..2 {
            before.set_string(0, y, "ab界cdef", Style::new().bg(Color::Black));
        }

        let mut after = before.clone();
        fill_surface(&mut after, surface, Style::new().bg(Color::DarkGray));
        after[(3, 0)].set_char('╭');

        assert!(
            before.diff_iter(&after).any(|(x, y, cell)| (x, y) == (3, 0)
                && cell.symbol() == "╭"
                && cell.bg == Color::DarkGray),
            "the terminal diff should draw the surface's top-left corner"
        );
        assert_eq!(after[(2, 0)].symbol(), " ");
        assert_eq!(after[(2, 0)].bg, Color::Black);
        assert_eq!(after[(1, 0)].symbol(), "b");
        assert_eq!(after[(7, 0)].symbol(), "f");
        assert_eq!(after[(2, 1)].symbol(), "界");
    }
}
