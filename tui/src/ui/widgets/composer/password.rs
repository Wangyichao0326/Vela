//! Rendering for the centered shell password field. Receives the prompt and mask length only.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::i18n;
use crate::ui::theme::ThemePalette;
use crate::ui::widgets::{markdown::truncate_with_ellipsis, paint_line};

pub(crate) fn render_password_prompt(
    buf: &mut Buffer,
    area: Rect,
    prompt: &(String, usize),
    language: crate::config::UiLanguage,
    palette: &ThemePalette,
) -> Option<Position> {
    if area.width < 4 || area.height == 0 {
        return None;
    }
    let (label, count) = prompt;
    let fallback = i18n::text(language, "shell-password-prompt");
    let label = if label.is_empty() {
        fallback.as_ref()
    } else {
        label
    };
    let width = usize::from(area.width - 2);
    let masked = "•".repeat((*count).min(width / 3));
    let label = truncate_with_ellipsis(label, width.saturating_sub(masked.width() + 2));
    let col = u16::try_from(label.width() + 1 + masked.width()).ok()?;
    let total_w = u16::try_from(label.width() + 1 + masked.width() + 1).ok()?;
    let x = if total_w + 2 <= area.width {
        area.x + (area.width - total_w) / 2
    } else {
        area.x + 1
    };
    paint_line(
        buf,
        x,
        area.y,
        area.right().saturating_sub(x),
        &Line::from(vec![
            Span::styled(label, Style::new().fg(palette.accent_shell)),
            Span::raw(" "),
            Span::styled(masked, palette.text_primary()),
            Span::styled("│", palette.text_primary()),
        ]),
    );
    Some(Position::new(x + col, area.y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UiLanguage;
    use crate::ui::theme::ColorDepth;

    #[test]
    fn password_prompt_centers_horizontally_and_anchors_cursor() {
        let area = Rect::new(0, 0, 100, 1);
        let mut buf = Buffer::empty(area);
        let palette = ThemePalette::new(ColorDepth::TrueColor);
        let pos = render_password_prompt(
            &mut buf,
            area,
            &("[sudo] password:".to_owned(), 4),
            UiLanguage::English,
            &palette,
        );
        // "[sudo] password: ••••│" -> width 16 + 1 + 4 + 1 = 22 -> x = (100 - 22) / 2 = 39
        // cursor at 39 + 16 + 1 + 4 = 60
        assert_eq!(pos, Some(Position::new(60, 0)));
        assert_eq!(
            buf.cell((39, 0)).map(ratatui::buffer::Cell::symbol),
            Some("[")
        );
        assert_eq!(
            buf.cell((60, 0)).map(ratatui::buffer::Cell::symbol),
            Some("│")
        );
    }
}
