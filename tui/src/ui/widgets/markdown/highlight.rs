//! Lazy `syntect` syntax highlighting adapter with transparent background.

use std::sync::OnceLock;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;

use crate::ui::theme::ThemePalette;

struct HighlightAssets {
    syntax_set: SyntaxSet,
    theme: Theme,
}

static ASSETS: OnceLock<HighlightAssets> = OnceLock::new();
static WARMUP_STARTED: OnceLock<()> = OnceLock::new();

/// Spawns a one-time background thread to warm up `syntect` syntax tables off the UI thread.
pub fn warm_up_highlighter() {
    WARMUP_STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("vela-syntect-init".to_owned())
            .spawn(|| {
                let _ = assets();
            });
    });
}

fn assets() -> &'static HighlightAssets {
    ASSETS.get_or_init(|| {
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let theme_set = ThemeSet::load_defaults();
        let theme = theme_set
            .themes
            .get("base16-ocean.dark")
            .cloned()
            .unwrap_or_default();
        HighlightAssets { syntax_set, theme }
    })
}

/// Highlights a fenced code block into foreground-only spans preserving transparent background.
#[must_use]
pub fn highlight_code_lines(
    code: &str,
    lang: &str,
    palette: &ThemePalette,
) -> Vec<Vec<Span<'static>>> {
    let assets = assets();
    let token = lang.trim();
    let syntax = if token.is_empty() {
        assets.syntax_set.find_syntax_plain_text()
    } else {
        assets
            .syntax_set
            .find_syntax_by_token(token)
            .unwrap_or_else(|| assets.syntax_set.find_syntax_plain_text())
    };

    let mut highlighter = HighlightLines::new(syntax, &assets.theme);
    let mut out = Vec::new();
    for raw_line in code.split('\n') {
        let line_with_nl = format!("{raw_line}\n");
        let regions = highlighter
            .highlight_line(&line_with_nl, &assets.syntax_set)
            .unwrap_or_default();

        if regions.is_empty() {
            out.push(vec![Span::styled(
                raw_line.to_owned(),
                palette.text_secondary(),
            )]);
            continue;
        }

        let mut spans = Vec::with_capacity(regions.len());
        for (syn_style, slice) in regions {
            let trimmed = slice.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            let (r, g, b) = lift_low_contrast_rgb(
                syn_style.foreground.r,
                syn_style.foreground.g,
                syn_style.foreground.b,
            );
            let fg = palette.adapt_rgb(r, g, b);
            let mut style = Style::new().fg(fg);
            if syn_style.font_style.contains(FontStyle::BOLD) {
                style = style.add_modifier(Modifier::BOLD);
            }
            if syn_style.font_style.contains(FontStyle::ITALIC) {
                style = style.add_modifier(Modifier::ITALIC);
            }
            spans.push(Span::styled(trimmed.to_owned(), style));
        }
        out.push(spans);
    }
    out
}

fn lift_low_contrast_rgb(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let peak = r.max(g).max(b);
    if peak == 0 {
        return (140, 148, 164);
    }
    if peak < 110 {
        let boost = 110 - peak;
        return (
            r.saturating_add(boost),
            g.saturating_add(boost),
            b.saturating_add(boost),
        );
    }
    (r, g, b)
}

/// Styles a single diff/preview line with subtle semantic foreground colors.
#[must_use]
pub fn style_diff_or_preview_line(line: &str, palette: &ThemePalette) -> Line<'static> {
    let style = if line.starts_with("+++") || line.starts_with("---") {
        Style::new()
            .fg(palette.fg_secondary)
            .add_modifier(Modifier::BOLD)
    } else if line.starts_with('+') {
        Style::new().fg(palette.diff_add)
    } else if line.starts_with('-') {
        Style::new().fg(palette.diff_remove)
    } else if line.starts_with("@@") {
        Style::new().fg(palette.accent_primary)
    } else {
        palette.text_primary()
    };
    Line::from(Span::styled(line.to_owned(), style))
}
