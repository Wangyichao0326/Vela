//! CJK-aware column wrapping built on `unicode-width`.

use crate::ui::widgets::selection::RenderedLine;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

struct WrapCursor<'a> {
    limit: usize,
    content_limit: usize,
    cont_prefix: Option<&'a Span<'static>>,
    current_spans: Vec<Span<'static>>,
    current_width: usize,
    lines: Vec<RenderedLine>,
    prefix: usize,
    source: String,
    separator: &'static str,
    column: usize,
}

impl<'a> WrapCursor<'a> {
    fn new(
        max_width: usize,
        first_prefix: Option<Span<'static>>,
        cont_prefix: Option<&'a Span<'static>>,
    ) -> Self {
        let limit = max_width.max(2);
        let cont_width = cont_prefix.map_or(0, |p| p.content.width());
        let content_limit = limit.saturating_sub(cont_width).max(2);
        let mut current_spans = Vec::new();
        let mut current_width = 0_usize;
        if let Some(prefix) = first_prefix {
            current_width = prefix.content.width();
            current_spans.push(prefix);
        }
        Self {
            limit,
            content_limit,
            cont_prefix,
            current_spans,
            current_width,
            lines: Vec::new(),
            prefix: current_width,
            source: String::new(),
            separator: "\n",
            column: 0,
        }
    }

    fn newline(&mut self) {
        self.flush();
        self.separator = "";
        self.prefix = self.cont_prefix.map_or(0, Span::width);
        self.current_width = if let Some(prefix) = self.cont_prefix {
            let w = prefix.content.width();
            self.current_spans.push(prefix.clone());
            w
        } else {
            0
        };
    }

    fn flush(&mut self) {
        let row = RenderedLine::from(std::mem::take(&mut self.current_spans))
            .content(self.prefix, std::mem::take(&mut self.source))
            .wrapped(self.separator, self.column);
        self.lines.push(row);
    }

    fn push_token(&mut self, token: &str, width: usize, style: Style) {
        if token == "\t" {
            let mut spaces = 4 - self.current_width.saturating_sub(self.prefix) % 4;
            if self.current_width + spaces > self.limit && !self.source.is_empty() {
                self.newline();
                spaces = 4;
            }
            append_styled(&mut self.current_spans, style, &"    "[..spaces]);
            self.current_width += spaces;
            self.source.push('\t');
            return;
        }
        if self.current_width + width > self.limit && !self.current_spans.is_empty() {
            self.newline();
            if token == " " {
                self.separator = " ";
                return;
            }
        }
        append_styled(&mut self.current_spans, style, token);
        self.source.push_str(token);
        self.current_width += width;
    }

    fn push_cluster(&mut self, cluster: &[(String, Style)], cluster_w: usize) {
        if cluster.is_empty() {
            return;
        }
        if self.try_append_cluster(cluster, cluster_w) {
            return;
        }
        self.push_oversized_cluster(cluster);
    }

    fn try_append_cluster(&mut self, cluster: &[(String, Style)], cluster_w: usize) -> bool {
        if self.current_width + cluster_w <= self.limit {
            self.append_cluster_spans(cluster, cluster_w);
            return true;
        }
        let cont_w = self.cont_prefix.map_or(0, |p| p.content.width());
        if cluster_w <= self.content_limit
            && cont_w + cluster_w <= self.limit
            && !self.current_spans.is_empty()
        {
            self.newline();
            self.append_cluster_spans(cluster, cluster_w);
            return true;
        }
        false
    }

    fn append_cluster_spans(&mut self, cluster: &[(String, Style)], cluster_w: usize) {
        for (text, style) in cluster {
            self.source.push_str(text);
            append_styled(&mut self.current_spans, *style, text);
        }
        self.current_width += cluster_w;
    }

    fn push_oversized_cluster(&mut self, cluster: &[(String, Style)]) {
        // Fallback for tokens wider than `content_limit`: split by character while still
        // keeping `no_line_start` / `no_line_end` punctuation attached to an adjacent char.
        for (unit_spans, unit_w) in split_kinsoku_units(cluster) {
            if !self.try_append_cluster(&unit_spans, unit_w) {
                for (text, style) in unit_spans {
                    for symbol in text.graphemes(true) {
                        self.push_token(symbol, symbol.width(), style);
                    }
                }
            }
        }
    }

    fn finish(mut self) -> Vec<RenderedLine> {
        if !self.current_spans.is_empty() || self.lines.is_empty() {
            self.flush();
        }
        self.lines
    }
}

/// Wraps a single code line up to `max_rows` without discarding spaces or splitting graphemes.
pub(crate) fn wrap_code_spans(
    spans: &[Span<'_>],
    max_width: usize,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
    max_rows: usize,
) -> Vec<RenderedLine> {
    let mut cursor = WrapCursor::new(max_width, first_prefix, cont_prefix);
    let mut column = 0;
    for span in spans {
        for symbol in span.content.graphemes(true) {
            let width = if symbol == "\t" {
                4 - column % 4
            } else {
                symbol.width()
            };
            if cursor.current_width + width > cursor.limit && !cursor.source.is_empty() {
                cursor.newline();
                cursor.column = column;
                if cursor.lines.len() >= max_rows {
                    return cursor.lines;
                }
            }
            let display = if symbol == "\t" {
                &"    "[..width]
            } else {
                symbol
            };
            append_styled(&mut cursor.current_spans, span.style, display);
            cursor.source.push_str(symbol);
            cursor.current_width += width;
            column += width;
        }
    }
    cursor.finish()
}

/// Wraps a sequence of styled spans to `max_width` terminal columns.
///
/// Preserves `first_prefix` on the first wrapped line and `cont_prefix` on wrapped
/// continuation lines, keeping CJK kinsoku punctuation attached across span boundaries.
#[must_use]
pub fn wrap_styled_spans(
    spans: &[Span<'static>],
    max_width: usize,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
) -> Vec<Line<'static>> {
    mapped_spans(spans, max_width, first_prefix, cont_prefix)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

pub(crate) fn mapped_spans(
    spans: &[Span<'static>],
    max_width: usize,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
) -> Vec<RenderedLine> {
    let mut cursor = WrapCursor::new(max_width, first_prefix, cont_prefix);
    let mut cluster: Vec<(String, Style)> = Vec::new();
    let mut cluster_w = 0_usize;
    let mut prev: Option<(char, usize)> = None;

    for span in spans {
        let style = span.style;
        for symbol in span.content.graphemes(true) {
            let Some(ch) = symbol.chars().next() else {
                continue;
            };
            if symbol == "\n" || symbol == "\r\n" {
                cursor.push_cluster(&cluster, cluster_w);
                cluster.clear();
                cluster_w = 0;
                prev = None;
                cursor.newline();
                cursor.separator = "\n";
                continue;
            }
            let ch_w = symbol.width();
            if ch.is_whitespace() {
                cursor.push_cluster(&cluster, cluster_w);
                cluster.clear();
                cluster_w = 0;
                prev = None;
                cursor.push_token(symbol, ch_w, style);
                continue;
            }
            if let Some((prev_ch, prev_w)) = prev
                && can_break_between(prev_ch, prev_w, ch, ch_w)
            {
                cursor.push_cluster(&cluster, cluster_w);
                cluster.clear();
                cluster_w = 0;
            }
            push_cluster_symbol(&mut cluster, style, symbol);
            cluster_w = cluster_w.saturating_add(ch_w);
            prev = Some((ch, ch_w));
        }
    }
    cursor.push_cluster(&cluster, cluster_w);
    cursor.finish()
}

fn split_kinsoku_units(cluster: &[(String, Style)]) -> Vec<(Vec<(String, Style)>, usize)> {
    let mut units: Vec<(Vec<(String, Style)>, usize)> = Vec::new();
    let mut prev_ch: Option<char> = None;
    for (text, style) in cluster {
        for symbol in text.graphemes(true) {
            let Some(ch) = symbol.chars().next() else {
                continue;
            };
            let ch_w = symbol.width();
            let attach = prev_ch.is_some_and(|p| is_no_line_start(ch) || is_no_line_end(p));
            if !attach || units.is_empty() {
                units.push((Vec::new(), 0));
            }
            if let Some((unit_spans, unit_w)) = units.last_mut() {
                push_cluster_symbol(unit_spans, *style, symbol);
                *unit_w = unit_w.saturating_add(ch_w);
            }
            prev_ch = Some(ch);
        }
    }
    units
}

fn push_cluster_symbol(cluster: &mut Vec<(String, Style)>, style: Style, symbol: &str) {
    if let Some((last_text, last_style)) = cluster.last_mut()
        && *last_style == style
    {
        last_text.push_str(symbol);
        return;
    }
    cluster.push((symbol.to_owned(), style));
}

fn can_break_between(prev_ch: char, prev_w: usize, next_ch: char, next_w: usize) -> bool {
    if is_no_line_start(next_ch) || is_no_line_end(prev_ch) {
        return false;
    }
    prev_w > 1 || next_w > 1
}

const fn is_no_line_start(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '］'
            | '｝'
            | '」'
            | '』'
            | '》'
            | '】'
            | '〉'
            | '”'
            | '’'
            | '…'
            | '—'
            | '·'
            | '～'
            | '.'
            | ','
            | ';'
            | ':'
            | '?'
            | '!'
            | ')'
            | ']'
            | '}'
            | '>'
            | '%'
    )
}

const fn is_no_line_end(ch: char) -> bool {
    matches!(
        ch,
        '（' | '［'
            | '｛'
            | '「'
            | '『'
            | '《'
            | '【'
            | '〈'
            | '“'
            | '‘'
            | '('
            | '['
            | '{'
            | '<'
    )
}

/// Wraps plain text into owned lines constrained to `max_width` columns.
#[must_use]
pub fn wrap_plain_text(text: &str, max_width: usize) -> Vec<String> {
    wrap_plain_text_by(text, max_width, |symbol, _| symbol.width())
}

/// Keep the original bytes while allowing position-dependent widths such as tab stops.
pub(crate) fn wrap_plain_text_by(
    text: &str,
    max_width: usize,
    width: impl Fn(&str, usize) -> usize,
) -> Vec<String> {
    let limit = max_width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0_usize;
        for symbol in raw_line.graphemes(true) {
            let mut cw = width(symbol, cur_w);
            if cur_w + cw > limit && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
                cw = width(symbol, cur_w);
            }
            cur.push_str(symbol);
            cur_w = cur_w.saturating_add(cw);
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Truncates a string to at most `max_width` display columns, appending `…` if clipped.
#[must_use]
pub fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0_usize;
    let target = max_width - 1;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > target {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

fn append_styled(spans: &mut Vec<Span<'static>>, style: Style, text: &str) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_owned(), style));
}
