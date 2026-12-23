//! Sub-pixel Braille galaxy band and cross-cell interpolated starfield renderer.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::ui::runtime::{BrailleCell, SampledStarfield, StarTier};
use crate::ui::theme::ThemePalette;

/// Renders the Braille galaxy dust layer and foreground interpolated stars onto `buf`.
pub fn render_starfield(
    buf: &mut Buffer,
    area: Rect,
    field: &SampledStarfield,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let clipped = area.intersection(buf.area);
    for &dust in &field.braille {
        if !in_rect(dust.col, dust.row, clipped) {
            continue;
        }
        if let Some(cell) = buf.cell_mut((dust.col, dust.row)) {
            put_braille_dust(cell, dust, palette);
        }
    }

    for star in &field.stars {
        if !in_rect(star.col, star.row, clipped) {
            continue;
        }
        let color = palette.star_tone(star.luma, f32::from(star.tone) / 255.0);
        let Some(cell) = buf.cell_mut((star.col, star.row)) else {
            continue;
        };

        match star.tier {
            StarTier::L0 => put_simple_star(cell, '·', color, palette.bg),
            StarTier::L1 | StarTier::L2 => put_simple_star(cell, '∙', color, palette.bg),
        }
    }
}

const fn in_rect(col: u16, row: u16, rect: Rect) -> bool {
    col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom()
}

fn is_braille_symbol(sym: &str) -> bool {
    let mut chars = sym.chars();
    matches!(chars.next(), Some('\u{2800}'..='\u{28FF}')) && chars.next().is_none()
}

fn put_braille_dust(cell: &mut ratatui::buffer::Cell, dust: BrailleCell, palette: &ThemePalette) {
    if cell.symbol() != " " {
        return;
    }
    let Some(ch) = char::from_u32(0x2800 + u32::from(dust.mask)) else {
        return;
    };
    cell.set_char(ch);
    cell.set_fg(palette.star_tone(dust.luma, f32::from(dust.tone) / 255.0));
    cell.set_bg(palette.bg);
}

fn put_simple_star(cell: &mut ratatui::buffer::Cell, glyph: char, fg: Color, bg: Color) {
    let sym = cell.symbol();
    if sym == " " || is_braille_symbol(sym) {
        cell.set_char(glyph);
        cell.set_fg(fg);
        cell.set_bg(bg);
    }
}
