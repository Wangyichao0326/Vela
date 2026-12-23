//! Semantic color palette with a pure-black canvas.

use ratatui::style::{Color, Modifier, Style};

use super::color_depth::{ColorDepth, adapt_color, ansi256_to_rgb};

/// Semantic color tokens for the built-in dark theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    /// Target color depth used to generate this palette.
    pub depth: ColorDepth,
    /// Pure-black canvas background.
    pub bg: Color,
    /// Primary high-legibility foreground text.
    pub fg_primary: Color,
    /// Secondary body/metadata text.
    pub fg_secondary: Color,
    /// Muted labels, hints, and collapsed thinking text.
    pub fg_muted: Color,
    /// Faint structural rules and resting divider line.
    pub fg_subtle: Color,
    /// Primary brand accent (ice indigo/blue).
    pub accent_primary: Color,
    /// Inline `!cmd` shell accent (warm amber).
    pub accent_shell: Color,
    /// Success status dot and ok badges.
    pub accent_success: Color,
    /// Thinking phase divider and indicator tint.
    pub accent_thinking: Color,
    /// Approval-pending warm amber accent.
    pub accent_approval: Color,
    /// Error / failure / rejected semantic red.
    pub accent_error: Color,
    /// Subtle surface fill for centered modal overlays.
    pub surface_overlay: Color,
    /// Diff insertion line foreground.
    pub diff_add: Color,
    /// Diff deletion line foreground.
    pub diff_remove: Color,
}

impl ThemePalette {
    /// Builds the built-in dark palette adapted to `depth`.
    #[must_use]
    pub fn new(depth: ColorDepth) -> Self {
        let c = |r, g, b| adapt_color(Color::Rgb(r, g, b), depth);
        Self {
            depth,
            bg: adapt_color(Color::Rgb(0, 0, 0), depth),
            fg_primary: c(236, 240, 246),
            fg_secondary: c(166, 174, 188),
            fg_muted: c(104, 112, 128),
            fg_subtle: c(72, 78, 92),
            accent_primary: c(138, 173, 244),
            accent_shell: c(238, 190, 120),
            accent_success: c(126, 206, 180),
            accent_thinking: c(144, 156, 204),
            accent_approval: c(240, 172, 92),
            accent_error: c(230, 118, 124),
            surface_overlay: c(24, 27, 34),
            diff_add: c(132, 210, 152),
            diff_remove: c(232, 126, 134),
        }
    }

    /// Adapts a raw grayscale luminance (`0..=255`) for neutral starfield rendering.
    #[must_use]
    pub fn star_luma(&self, luma: u8) -> Color {
        let blue_shift = luma.saturating_add(6);
        adapt_color(Color::Rgb(luma, luma, blue_shift), self.depth)
    }

    /// Maps luminance (`0..=255`) and wave-crest factor (`0.0..=1.0`) along a restrained
    /// deep-space slate-blue to crisp ice-silver-white micro-gradient.
    #[must_use]
    pub fn star_tone(&self, luma: u8, crest: f32) -> Color {
        if self.depth == ColorDepth::Ansi256 {
            return self.star_luma(luma);
        }
        let blend = crest.clamp(0.0, 1.0);
        let luma_f = f32::from(luma);
        let r_mul = 0.90 + 0.08 * blend;
        let g_mul = 0.94 + 0.05 * blend;
        let b_add = 8.0 - 3.0 * blend;

        let red = f32_to_u8_clamped((luma_f * r_mul).round());
        let green = f32_to_u8_clamped((luma_f * g_mul).round());
        let blue = f32_to_u8_clamped((luma_f + b_add).round());
        Color::Rgb(red, green, blue)
    }

    /// Returns a smooth breathing cursor color interpolated between slate-blue dim and ice-white.
    #[must_use]
    pub fn cursor_glow(&self, level: f32) -> Color {
        let t = level.clamp(0.0, 1.0);
        if self.depth == ColorDepth::Ansi256 {
            let luma = f32_to_u8_clamped((112.0 + (255.0 - 112.0) * t).round());
            return self.star_luma(luma);
        }
        let r = f32_to_u8_clamped((112.0 + (255.0 - 112.0) * t).round());
        let g = f32_to_u8_clamped((130.0 + (255.0 - 130.0) * t).round());
        let b = f32_to_u8_clamped((158.0 + (255.0 - 158.0) * t).round());
        Color::Rgb(r, g, b)
    }

    /// Adapts an arbitrary RGB color to the palette's active [`ColorDepth`].
    #[must_use]
    pub fn adapt_rgb(&self, r: u8, g: u8, b: u8) -> Color {
        adapt_color(Color::Rgb(r, g, b), self.depth)
    }

    /// Linearly interpolates between two colors in `TrueColor` or steps cleanly in `Ansi256`.
    #[must_use]
    pub fn blend_color(&self, from: Color, to: Color, t: f32) -> Color {
        let alpha = t.clamp(0.0, 1.0);
        match (color_to_rgb(from), color_to_rgb(to)) {
            (Some((r0, g0, b0)), Some((r1, g1, b1))) => {
                let r = f32_to_u8_clamped(
                    (f32::from(r0) + (f32::from(r1) - f32::from(r0)) * alpha).round(),
                );
                let g = f32_to_u8_clamped(
                    (f32::from(g0) + (f32::from(g1) - f32::from(g0)) * alpha).round(),
                );
                let b = f32_to_u8_clamped(
                    (f32::from(b0) + (f32::from(b1) - f32::from(b0)) * alpha).round(),
                );
                adapt_color(Color::Rgb(r, g, b), self.depth)
            }
            _ => {
                if alpha >= 0.5 {
                    to
                } else {
                    from
                }
            }
        }
    }

    /// Blends `target` toward the deep-space background canvas (`factor = 0.0` void .. `1.0` full).
    #[must_use]
    pub fn void_blend(&self, target: Color, factor: f32) -> Color {
        self.blend_color(self.bg, target, factor)
    }

    /// High-contrast ink and fill for selected text, including muted syntax tokens.
    #[must_use]
    pub fn text_selection(&self) -> Style {
        Style::new()
            .bg(self.adapt_rgb(135, 175, 255))
            .fg(self.adapt_rgb(11, 24, 44))
            .remove_modifier(Modifier::DIM | Modifier::REVERSED)
    }

    /// Returns default primary text style over the canvas background.
    #[must_use]
    pub const fn text_primary(&self) -> Style {
        Style::new().fg(self.fg_primary)
    }

    /// Returns secondary text style.
    #[must_use]
    pub const fn text_secondary(&self) -> Style {
        Style::new().fg(self.fg_secondary)
    }

    /// Returns muted hint/metadata style.
    #[must_use]
    pub const fn text_muted(&self) -> Style {
        Style::new().fg(self.fg_muted)
    }
}

impl Default for ThemePalette {
    fn default() -> Self {
        Self::new(ColorDepth::TrueColor)
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn f32_to_u8_clamped(value: f32) -> u8 {
    value.clamp(0.0, 255.0) as u8
}

const fn color_to_rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(idx) => Some(ansi256_to_rgb(idx)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi256_blend_steps_smoothly_between_indexed_colors() {
        let palette = ThemePalette::new(ColorDepth::Ansi256);
        let mid = palette.void_blend(palette.fg_muted, 0.35);
        assert_ne!(mid, palette.bg);
        assert_ne!(mid, palette.fg_muted);
        assert!(matches!(mid, Color::Indexed(_)));
    }
}
