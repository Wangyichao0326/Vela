//! Terminal color depth detection and RGB-to-ANSI-256 quantization.

use ratatui::style::Color;

/// Supported terminal color capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorDepth {
    /// 24-bit RGB truecolor (`COLORTERM=truecolor` or `24bit`).
    #[default]
    TrueColor,
    /// 256-color indexed palette fallback for legacy terminals / multiplexers.
    Ansi256,
}

impl ColorDepth {
    /// Detects terminal color capability from standard environment variables.
    #[must_use]
    pub fn detect() -> Self {
        let colorterm = std::env::var("COLORTERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if colorterm == "truecolor" || colorterm == "24bit" {
            return Self::TrueColor;
        }
        let term = std::env::var("TERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if term.contains("truecolor") || term.contains("direct") {
            return Self::TrueColor;
        }
        if has_known_truecolor_terminal_env() {
            return Self::TrueColor;
        }
        if term.contains("256color") || term == "xterm" || term == "screen" {
            return Self::Ansi256;
        }
        // Default to TrueColor on modern Windows/macOS/Linux terminals unless explicitly 256-only.
        Self::TrueColor
    }
}

/// Adapts an RGB color to the target [`ColorDepth`], preserving [`Color::Reset`].
#[must_use]
pub fn adapt_color(color: Color, depth: ColorDepth) -> Color {
    match (color, depth) {
        (Color::Rgb(r, g, b), ColorDepth::Ansi256) => Color::Indexed(rgb_to_ansi256(r, g, b)),
        _ => color,
    }
}

fn has_known_truecolor_terminal_env() -> bool {
    const TRUECOLOR_VARS: &[&str] = &[
        "WT_SESSION",
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_EXECUTABLE",
        "KONSOLE_VERSION",
    ];
    if TRUECOLOR_VARS
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
    {
        return true;
    }

    let term_program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        term_program.as_str(),
        "iterm.app" | "wezterm" | "vscode" | "ghostty" | "warpterminal" | "alacritty" | "rio"
    )
}

/// Quantizes an `(r, g, b)` triplet into the xterm 256-color palette (`16..=255`).
#[must_use]
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    // Use the 24-step grayscale ramp (232..=255) for neutral/near-neutral tones
    // so the starfield and muted text keep smooth depth without color cast.
    if max_c.saturating_sub(min_c) <= 10 {
        let avg = (u16::from(r) + u16::from(g) + u16::from(b)) / 3;
        if avg < 4 {
            return 16;
        }
        if avg > 246 {
            return 231;
        }
        let step = ((avg.saturating_sub(8)) * 24 / 240).min(23);
        return u8::try_from(232 + step).unwrap_or(255);
    }

    let r_idx = (u16::from(r) * 5 / 255).min(5);
    let g_idx = (u16::from(g) * 5 / 255).min(5);
    let b_idx = (u16::from(b) * 5 / 255).min(5);
    let idx = 16 + 36 * r_idx + 6 * g_idx + b_idx;
    u8::try_from(idx).unwrap_or(231)
}

/// Decodes an xterm 256-color palette index into approximate `(r, g, b)` values.
#[must_use]
pub const fn ansi256_to_rgb(idx: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

    if idx < 16 {
        return ANSI16[idx as usize];
    }
    if idx >= 232 {
        let v = 8 + (idx - 232) * 10;
        return (v, v, v);
    }
    let cube_idx = idx - 16;
    let r = CUBE[(cube_idx / 36) as usize];
    let g = CUBE[((cube_idx % 36) / 6) as usize];
    let b = CUBE[(cube_idx % 6) as usize];
    (r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_reset_and_quantizes_neutral_grays() {
        assert_eq!(adapt_color(Color::Reset, ColorDepth::Ansi256), Color::Reset);
        assert_eq!(
            adapt_color(Color::Rgb(120, 140, 200), ColorDepth::TrueColor),
            Color::Rgb(120, 140, 200)
        );
        let gray = rgb_to_ansi256(128, 128, 128);
        assert!((232..=255).contains(&gray));
        assert_eq!(ansi256_to_rgb(16), (0, 0, 0));
        assert_eq!(ansi256_to_rgb(232), (8, 8, 8));
        assert_eq!(ansi256_to_rgb(255), (238, 238, 238));
    }
}
