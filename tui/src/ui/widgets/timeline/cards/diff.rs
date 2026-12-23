//! Inline rendering of a tool's unified diff.

use crate::ui::widgets::selection::RenderedLine;
use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::Span;

use crate::ui::theme::ThemePalette;
use crate::ui::widgets::markdown::wrap_code_spans;

const DIFF_PREVIEW_ROWS: usize = 5;
const MIN_CODE_WIDTH: usize = 8;
const MIN_NUMBER_COLUMNS: usize = 3;

pub(super) fn render_diff(
    diff: &str,
    width: usize,
    collapsed: bool,
    palette: &ThemePalette,
) -> (Vec<RenderedLine>, bool) {
    let mut rows = Vec::new();
    let mut old = 0;
    let mut new = 0;
    // The summary row already names the file, and the unified-diff headers are not content
    // changes: left in, they would render as a removed and an added line. Only the leading
    // header block is dropped, so a hunk line whose content starts with `-- ` survives.
    let mut in_header = true;
    let lines = diff
        .lines()
        .flat_map(|line| line.split('\r'))
        .filter(|line| {
            if line.starts_with("@@ ") {
                in_header = false;
            }
            !(in_header && (line.starts_with("--- ") || line.starts_with("+++ ")))
        });
    if collapsed {
        let mut more = false;
        for line in lines {
            // Hunk labels and context are useful in the expanded view, but obscure edits in
            // a short preview.
            let is_change = matches!(line.as_bytes().first(), Some(b'+' | b'-'));
            let row = diff_row(line, &mut old, &mut new, palette);
            if !is_change || line.starts_with("@@ ") {
                more = true;
                continue;
            }
            if rows.len() >= DIFF_PREVIEW_ROWS {
                more = true;
                continue;
            }
            let remaining = DIFF_PREVIEW_ROWS - rows.len();
            let mut rendered = row.wrap(width, remaining + 1, palette);
            if rendered.len() > remaining {
                more = true;
                rendered.truncate(remaining);
            }
            rows.extend(rendered);
        }
        return (rows, more);
    }
    for line in lines {
        let row = diff_row(line, &mut old, &mut new, palette);
        rows.extend(row.wrap(width, usize::MAX, palette));
    }
    let expandable = rows.len() > DIFF_PREVIEW_ROWS;
    (rows, expandable)
}

struct DiffRow<'a> {
    number: Option<usize>,
    sign: char,
    text: &'a str,
    style: Style,
}

impl DiffRow<'_> {
    fn wrap(self, width: usize, max_rows: usize, palette: &ThemePalette) -> Vec<RenderedLine> {
        let number = self
            .number
            .map_or_else(String::new, |value| value.to_string());
        let number_columns = number.len().max(MIN_NUMBER_COLUMNS);
        let gutter_width = number_columns + 3;
        // On very narrow columns drop the line numbers instead of the code.
        let gutter = if width >= gutter_width + MIN_CODE_WIDTH {
            format!("{number:>number_columns$} ")
        } else {
            String::new()
        };
        let prefix_width = if gutter.is_empty() { 2 } else { gutter_width };
        // Mirror the gutter on the right so the code sits in the center of the reading column.
        let trailing_pad = prefix_width.min(width.saturating_sub(prefix_width + MIN_CODE_WIDTH));
        let gutter_style = Style::new().fg(palette.fg_subtle);
        let continuation = Span::styled(" ".repeat(prefix_width), gutter_style);
        let mut rows = wrap_code_spans(
            &[Span::styled(visible_controls(self.text), self.style)],
            width.saturating_sub(trailing_pad),
            Some(continuation.clone()),
            Some(&continuation),
            max_rows,
        );
        if let Some(first) = rows.first_mut() {
            let mut head = Vec::with_capacity(2);
            if !gutter.is_empty() {
                head.push(Span::styled(gutter, gutter_style));
            }
            head.push(Span::styled(format!("{} ", self.sign), self.style));
            first.spans.splice(..1, head);
        }
        rows
    }
}

fn diff_row<'a>(
    line: &'a str,
    old: &mut usize,
    new: &mut usize,
    palette: &ThemePalette,
) -> DiffRow<'a> {
    let (number, sign, text, style) = match line.as_bytes().first() {
        Some(b'@') if line.starts_with("@@ ") => {
            let mut fields = line.split_ascii_whitespace().skip(1);
            *old = fields.next().and_then(hunk_start).unwrap_or(0);
            *new = fields.next().and_then(hunk_start).unwrap_or(0);
            (None, ' ', line, palette.text_muted())
        }
        Some(b'+') => {
            let number = *new;
            *new = new.saturating_add(1);
            (
                Some(number),
                '+',
                &line[1..],
                Style::new().fg(palette.diff_add),
            )
        }
        Some(b'-') => {
            let number = *old;
            *old = old.saturating_add(1);
            (
                Some(number),
                '−',
                &line[1..],
                Style::new().fg(palette.diff_remove),
            )
        }
        Some(b' ') => {
            let number = *new;
            *old = old.saturating_add(1);
            *new = new.saturating_add(1);
            (Some(number), ' ', &line[1..], palette.text_secondary())
        }
        _ => (None, ' ', line, palette.text_muted()),
    };
    DiffRow {
        number,
        sign,
        text,
        style,
    }
}

fn hunk_start(range: &str) -> Option<usize> {
    range.get(1..)?.split(',').next()?.parse().ok()
}

pub(super) fn visible_controls(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|ch| match ch {
                '\t' => ch,
                '\0'..='\u{1f}' => char::from_u32(0x2400 + u32::from(ch)).unwrap_or('�'),
                '\u{7f}' => '␡',
                ch if ch.is_control() => '�',
                ch => ch,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    #[test]
    fn unified_diff_file_headers_never_render_as_changed_lines() {
        let palette = ThemePalette::default();
        let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n keep\n--- looks like a header\n+added\n";
        for collapsed in [true, false] {
            let (rows, _) = render_diff(diff, 60, collapsed, &palette);
            let text = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!text.contains("a/src/lib.rs"), "{text}");
            assert!(!text.contains("b/src/lib.rs"), "{text}");
        }
        let (expanded, _) = render_diff(diff, 60, false, &palette);
        let expanded = expanded
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("@@ -1,2 +1,3 @@"), "{expanded}");
        assert!(expanded.contains("looks like a header"), "{expanded}");
        assert!(expanded.contains("added"), "{expanded}");
    }

    #[test]
    fn wraps_long_code_with_a_five_row_preview_and_keeps_the_tail() {
        let diff = format!("@@ -0,0 +1 @@\n+\t{}tail\n", "路径".repeat(16));
        let palette = ThemePalette::default();
        let (preview, expandable) = render_diff(&diff, 20, true, &palette);
        let (expanded, _) = render_diff(&diff, 20, false, &palette);
        assert!(expandable);
        assert_eq!(preview.len(), 5);
        assert!(preview[0].to_string().starts_with("  1 + "));
        assert!(expanded.iter().all(|line| line.width() <= 20));
        let body = expanded[2..]
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.fg == Some(palette.diff_add))
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(body.ends_with("tail"));
    }

    #[test]
    fn diff_gutter_has_no_rail_and_code_has_equal_side_margins() {
        let width = 88;
        let diff = format!("@@ -114 +114 @@\n-previous\n+{}\n", "x".repeat(width * 2));
        let (rows, _) = render_diff(&diff, width, false, &ThemePalette::default());
        let first = rows[2].to_string();
        let continuation = rows[3].to_string();

        assert!(first.starts_with("114 + "));
        let code_left = "114 + ".width();
        for row in [first, continuation] {
            let left = row.split('x').next().unwrap_or_default().width();
            assert_eq!(left, code_left);
            assert_eq!(width - row.width(), code_left);
        }
        assert_eq!(width - 2 * code_left, 76);
    }

    #[test]
    fn unnumbered_rows_share_the_numbered_code_column() {
        fn column_of(line: &RenderedLine, marker: char) -> usize {
            line.to_string()
                .chars()
                .take_while(|ch| *ch != marker)
                .collect::<String>()
                .width()
        }

        let width = 60;
        let diff = "@@ -7 +7 @@\n+\u{4e00}\u{6587}\n";
        let (rows, _) = render_diff(diff, width, false, &ThemePalette::default());

        assert!(rows[0].to_string().trim_start().starts_with("@@ -7 +7 @@"));
        assert_eq!(column_of(&rows[0], '@'), 6);
        assert_eq!(column_of(&rows[1], '\u{4e00}'), 6);
    }
}
