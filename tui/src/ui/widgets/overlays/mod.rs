//! Divider-anchored completion and queue widgets, and modal overlays.

mod anchored;
mod command_panel;
mod modal;

pub use anchored::{
    CompletionRenderCtx, desired_completion_height, desired_completion_width,
    render_completion_popup, render_queue_pill,
};
pub(crate) use command_panel::command_panel_size;
pub(crate) use modal::compact_picker_size;
pub(crate) use modal::render_modal;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::state::store::ActiveOverlay;
use crate::ui::theme::ThemePalette;

use super::markdown::truncate_with_ellipsis;
use super::paint_line;

/// Width of the left rule gutter (`"  │ "` or `"  ┃ "`).
pub const COMMAND_PREFIX_WIDTH: usize = 4;

pub(crate) fn is_list_overlay(overlay: &ActiveOverlay) -> bool {
    match overlay {
        ActiveOverlay::DetailPreview { .. } => false,
        ActiveOverlay::SessionActions(_)
        | ActiveOverlay::Extensions { .. }
        | ActiveOverlay::CommandPalette { .. }
        | ActiveOverlay::ModelPicker { .. }
        | ActiveOverlay::ModelManager(_)
        | ActiveOverlay::PolicyPicker { .. }
        | ActiveOverlay::Help { .. } => true,
    }
}

fn paint_list_surface(buf: &mut Buffer, area: Rect, palette: &ThemePalette) {
    super::fill_surface(buf, area, Style::new().bg(palette.bg));
}

fn list_content_area(area: Rect) -> Rect {
    let inset = u16::try_from(COMMAND_PREFIX_WIDTH).unwrap_or(0);
    Rect::new(
        area.x + inset,
        area.y,
        area.width.saturating_sub(inset),
        area.height,
    )
}

fn rail_prefix(thick: bool, color: Color) -> Vec<Span<'static>> {
    vec![
        Span::raw("  "),
        Span::styled(if thick { "┃" } else { "│" }, Style::new().fg(color)),
        Span::raw(" "),
    ]
}

fn list_rail(selected: bool, palette: &ThemePalette) -> Vec<Span<'static>> {
    let color = if selected {
        palette.accent_primary
    } else {
        palette.fg_subtle
    };
    rail_prefix(selected, color)
}

fn list_label(selected: bool, palette: &ThemePalette) -> Style {
    if selected {
        Style::new()
            .fg(palette.accent_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        palette.text_secondary()
    }
}

fn paint_list_search(
    buf: &mut Buffer,
    area: Rect,
    query: &str,
    placeholder: &str,
    palette: &ThemePalette,
) -> Position {
    let y = area.y + 1;
    let budget = usize::from(area.width.saturating_sub(3));
    // Keep the end of the query and the cursor visible at narrow widths.
    let mut start = 0;
    let mut width = query.width();
    for (index, grapheme) in query.grapheme_indices(true) {
        if width <= budget {
            break;
        }
        start = index + grapheme.len();
        width = width.saturating_sub(grapheme.width());
    }
    let text = if query.is_empty() {
        Span::styled(
            truncate_with_ellipsis(placeholder, budget),
            palette.text_muted(),
        )
    } else {
        Span::styled(&query[start..], palette.text_primary())
    };
    let line = Line::from(vec![
        Span::styled("› ", Style::new().fg(palette.accent_primary)),
        text,
    ]);
    paint_line(buf, area.x, y, area.width, &line);
    Position::new(
        area.x + u16::try_from(2 + width).unwrap_or(area.width.saturating_sub(1)),
        y,
    )
}
