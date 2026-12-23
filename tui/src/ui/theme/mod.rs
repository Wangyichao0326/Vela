//! Theme palette, color depth adaptation, single-focus rhythm, and `tachyonfx` effects.

mod color_depth;
mod palette;
mod rhythm;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use tachyonfx::{Duration as FxDuration, Effect, EffectRenderer, Interpolation, fx};

pub use color_depth::ColorDepth;
pub use palette::ThemePalette;
pub use rhythm::{
    CANCEL_PULSE_DURATION_MS, CursorVisualState, DividerVisualState, ERROR_PULSE_DURATION_MS,
    FocusRhythm, WELCOME_TRANSITION_MS, compute_focus_rhythm, workspace_cursor_step,
};

/// Creates the 300ms welcome-to-workspace starfield dissolve `tachyonfx` effect.
#[must_use]
pub fn build_welcome_dissolve_effect() -> Effect {
    fx::dissolve((u32::from(WELCOME_TRANSITION_MS), Interpolation::QuadOut))
}

/// Applies a muted dim scrim over `area` behind centered modal overlays using `tachyonfx`.
pub fn apply_dim_scrim(buf: &mut Buffer, area: Rect, palette: &ThemePalette) {
    let dim_fg = palette.adapt_rgb(76, 82, 96);
    let mut scrim = fx::freeze_at(
        0.58,
        false,
        fx::fade_to_fg(dim_fg, (100, Interpolation::Linear)),
    );
    buf.render_effect(&mut scrim, area, FxDuration::ZERO);
}
