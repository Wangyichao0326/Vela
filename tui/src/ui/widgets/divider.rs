//! Composer divider with a feathered activity pulse at its center.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::ui::theme::{DividerVisualState, ThemePalette};

#[derive(Clone, Copy)]
struct HorizonSample {
    center_dist: f32,
    max_dist: f32,
    edge_factor: f32,
    area_width: f32,
}

/// Renders the composer divider across the provided area.
pub fn render_divider(
    buf: &mut Buffer,
    area: Rect,
    state: DividerVisualState,
    palette: &ThemePalette,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let y = area.y;
    let center_x = f32::from(area.x) + (f32::from(area.width) - 1.0) * 0.5;
    let taper_cols = (f32::from(area.width) * 0.16).clamp(3.0, 14.0);
    let max_dist = (center_x - f32::from(area.x)).max(1.0);

    for x in area.x..area.right() {
        let edge_dist = x.saturating_sub(area.x).min(area.right() - 1 - x);
        let edge_factor = 0.18 + 0.82 * smoothstep(0.0, taper_cols, f32::from(edge_dist) + 1.0);
        let sample = HorizonSample {
            center_dist: (f32::from(x) - center_x).abs(),
            max_dist,
            edge_factor,
            area_width: f32::from(area.width),
        };
        let color = resolve_horizon_color(state, sample, palette);

        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_char('─');
            cell.set_fg(color);
        }
    }
}

fn resolve_horizon_color(
    state: DividerVisualState,
    sample: HorizonSample,
    palette: &ThemePalette,
) -> Color {
    match state {
        DividerVisualState::Resting { color } => {
            let center_focus = 1.0 - 0.30 * (sample.center_dist / sample.max_dist).clamp(0.0, 1.0);
            let peak_color = palette.blend_color(color, palette.fg_muted, 0.55);
            let base = palette.blend_color(color, peak_color, center_focus);
            palette.void_blend(base, sample.edge_factor)
        }
        DividerVisualState::Animated { color, span_ratio } => {
            let track = palette.void_blend(palette.fg_subtle, sample.edge_factor * 0.55);
            let half_span = (sample.area_width * span_ratio.clamp(0.1, 1.0) * 0.5).max(1.0);
            let feather = (half_span * 0.32).clamp(3.0, 12.0);
            let pulse = 1.0
                - smoothstep(
                    (half_span - feather).max(0.0),
                    half_span,
                    sample.center_dist,
                );
            let active = palette.void_blend(color, sample.edge_factor);
            palette.blend_color(track, active, pulse)
        }
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = (edge1 - edge0).max(1e-5);
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
