//! Fenced code block painting with syntax highlighting.

use crate::ui::widgets::selection::RenderedLine;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::ui::theme::ThemePalette;

use super::super::highlight::highlight_code_lines;
use super::super::wrap::{mapped_spans, truncate_with_ellipsis, wrap_code_spans};
use super::MarkdownBuilder;

impl MarkdownBuilder<'_> {
    pub(super) fn flush_code(&mut self, at_stream_end: bool) {
        let Some(code) = self.code.take() else {
            return;
        };
        let palette = self.palette;
        self.emit_block(|width| {
            let text = code.text.strip_suffix('\n').unwrap_or(&code.text);
            let framed = width >= 8;
            let code_width = if framed { width - 2 } else { width };
            let border_style = Style::new().fg(palette.fg_subtle);
            let first_prefix = (width >= 4).then(|| Span::styled("│ ", border_style));
            let cont_prefix = if width >= 12 {
                Some(Span::styled("│ ↪ ", Style::new().fg(palette.fg_muted)))
            } else {
                first_prefix.clone()
            };

            let mut lines = Vec::new();
            if framed {
                let mut header = RenderedLine::from(code_header_line(
                    &code.language,
                    width,
                    border_style,
                    palette,
                ));
                header.code = Some(text.into());
                lines.push(header);
            } else if !code.language.is_empty() {
                let label = Span::styled(code.language.clone(), palette.text_muted());
                lines.extend(mapped_spans(
                    &[label],
                    width,
                    first_prefix.clone(),
                    first_prefix.as_ref(),
                ));
            }

            let body_start = lines.len();
            for spans in highlight_code_lines(text, &code.language, palette) {
                lines.extend(wrap_code_spans(
                    &spans,
                    code_width,
                    first_prefix.clone(),
                    cont_prefix.as_ref(),
                    usize::MAX,
                ));
            }

            if framed {
                for line in &mut lines[body_start..] {
                    let padding = width.saturating_sub(line.width() + 1);
                    line.spans
                        .push(Span::styled(format!("{:padding$}│", ""), border_style));
                }
                if !at_stream_end {
                    lines.push(RenderedLine::from(Span::styled(
                        format!("╰{}╯", "─".repeat(width - 2)),
                        border_style,
                    )));
                }
            }
            lines
        });
        self.request_blank_line();
    }
}

fn code_header_line(
    language: &str,
    width: usize,
    border_style: Style,
    palette: &ThemePalette,
) -> Line<'static> {
    if language.is_empty() {
        return Line::from(Span::styled(
            format!("╭{}╮", "─".repeat(width - 2)),
            border_style,
        ));
    }
    let lang = truncate_with_ellipsis(language, width - 5);
    let tail_w = width - 5 - lang.width();
    let lang_style = Style::new()
        .fg(palette.accent_thinking)
        .add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::styled("╭─ ", border_style),
        Span::styled(lang, lang_style),
        Span::styled(format!(" {}╮", "─".repeat(tail_w)), border_style),
    ])
}
