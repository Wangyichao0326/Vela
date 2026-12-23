//! Width-aware GFM table layout for the timeline.

use pulldown_cmark::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::ui::theme::ThemePalette;

use super::adapter::Inline as Cell;
use crate::ui::widgets::selection::RenderedLine;

pub(super) struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Cell>>,
    row: Vec<Cell>,
}

impl Table {
    pub(super) fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            row: Vec::new(),
        }
    }

    pub(super) fn push_cell(&mut self, cell: Cell) {
        self.row.push(cell);
    }

    pub(super) fn finish_row(&mut self) {
        self.rows.push(std::mem::take(&mut self.row));
    }

    pub(super) fn render(&self, width: usize, palette: &ThemePalette) -> Vec<RenderedLine> {
        let columns = self.alignments.len();
        if columns == 0 {
            return Vec::new();
        }
        let available = width.saturating_sub(3 * (columns - 1));
        let minimum = 4;
        if columns > 1 && available / columns < minimum {
            return self.render_stacked(width, palette);
        }

        let border = table_border_style(palette);
        let widths = self.column_widths(columns, available, minimum);
        let rendered_rows: Vec<Vec<RenderedLine>> = self
            .rows
            .iter()
            .map(|row| self.render_row(row, &widths, border))
            .collect();
        let has_wrapped_body = rendered_rows.iter().skip(1).any(|lines| lines.len() > 1);

        let mut lines = Vec::new();
        for (index, row_lines) in rendered_rows.into_iter().enumerate() {
            if index > 1 && has_wrapped_body {
                lines.push(RenderedLine::from(rule_line(&widths, border)));
            }
            lines.extend(row_lines);
            if index == 0 {
                lines.push(RenderedLine::from(rule_line(&widths, border)));
            }
        }
        lines
    }

    fn column_widths(&self, columns: usize, available: usize, minimum: usize) -> Vec<usize> {
        let mut widths = vec![minimum.min(available); columns];
        let mut preferred = widths.clone();
        for row in &self.rows {
            for (cell, target) in row.iter().zip(&mut preferred) {
                let cell_width = cell.spans.iter().map(Span::width).sum();
                *target = (*target).max(cell_width);
            }
        }
        let mut remaining = available.saturating_sub(widths.iter().sum::<usize>());
        while remaining > 0 {
            let before = remaining;
            for (size, target) in widths.iter_mut().zip(&preferred) {
                if *size < *target {
                    *size += 1;
                    remaining -= 1;
                }
                if remaining == 0 {
                    break;
                }
            }
            if remaining == before {
                break;
            }
        }
        widths
    }

    fn render_row(&self, row: &[Cell], widths: &[usize], border: Style) -> Vec<RenderedLine> {
        let mut columns = widths
            .iter()
            .enumerate()
            .map(|(index, width)| {
                row.get(index)
                    .map_or_default(|cell| cell.wrap(*width, None, None))
                    .into_iter()
            })
            .collect::<Vec<_>>();
        let height = columns
            .iter()
            .map(ExactSizeIterator::len)
            .max()
            .unwrap_or(0);

        let mut lines = Vec::with_capacity(height);
        for _ in 0..height {
            let mut spans = Vec::new();
            let mut paths = Vec::new();
            let mut offset = 0;
            for (index, (column, width)) in columns.iter_mut().zip(widths).enumerate() {
                if index > 0 {
                    spans.push(Span::styled(" │ ", border));
                    offset += " │ ".len();
                }
                let cell_line = column.next().unwrap_or_default();
                let padding = width.saturating_sub(cell_line.width());
                let left = match self.alignments[index] {
                    Alignment::Right => padding,
                    Alignment::Center => padding / 2,
                    Alignment::None | Alignment::Left => 0,
                };
                if left > 0 {
                    spans.push(Span::raw(" ".repeat(left)));
                }
                offset += left;
                for mut link in cell_line.links {
                    link.bytes.start += offset;
                    link.bytes.end += offset;
                    paths.push(link);
                }
                offset += cell_line
                    .line
                    .spans
                    .iter()
                    .map(|s| s.content.len())
                    .sum::<usize>();
                spans.extend(cell_line.line.spans);
                let right = padding.saturating_sub(left);
                if right > 0 && index + 1 < widths.len() {
                    spans.push(Span::raw(" ".repeat(right)));
                    offset += right;
                }
            }
            let line = Line::from(spans);
            let text = line.to_string();
            let mut rendered = RenderedLine::from(line).content(0, text);
            rendered.links = paths;
            lines.push(rendered);
        }
        lines
    }

    fn render_stacked(&self, width: usize, palette: &ThemePalette) -> Vec<RenderedLine> {
        let Some((headers, rows)) = self.rows.split_first() else {
            return Vec::new();
        };
        if rows.is_empty() {
            return headers
                .iter()
                .flat_map(|cell| cell.wrap(width, None, None))
                .collect();
        }

        let marker = Span::styled("▸ ", Style::new().fg(palette.accent_primary));
        let indent = Span::raw("  ");
        let divider = table_border_style(palette);
        let mut lines = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            if index > 0 {
                lines.push(RenderedLine::from(Span::styled(
                    "─".repeat(width.min(24)),
                    divider,
                )));
            }
            for (column, cell) in row.iter().enumerate() {
                if let Some(header) = headers.get(column).filter(|cell| !cell.spans.is_empty()) {
                    lines.extend(header.wrap(width, Some(marker.clone()), Some(&indent)));
                }
                lines.extend(cell.wrap(width, Some(indent.clone()), Some(&indent)));
            }
        }
        lines
    }
}

fn table_border_style(palette: &ThemePalette) -> Style {
    Style::new().fg(palette.void_blend(palette.fg_subtle, 0.55))
}

fn rule_line(widths: &[usize], style: Style) -> Line<'static> {
    let rule = widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┼─");
    Line::from(Span::styled(rule, style))
}
