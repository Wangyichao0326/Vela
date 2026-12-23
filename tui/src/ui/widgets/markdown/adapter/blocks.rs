//! Block-level tags, list state and container prefix composition.

use crate::ui::widgets::selection::RenderedLine;
use pulldown_cmark::{CodeBlockKind, HeadingLevel, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::super::table::Table;
use super::super::wrap::truncate_with_ellipsis;
use super::{CodeBlock, Container, LinkState, MarkdownBuilder};

impl MarkdownBuilder<'_> {
    pub(super) fn on_start(&mut self, tag: Tag<'_>) {
        let style = self.current_style();
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_inline();
                self.request_blank_line();
                self.heading = Some(level);
                let color = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => self.palette.accent_primary,
                    HeadingLevel::H3 => self.palette.fg_primary,
                    _ => self.palette.fg_secondary,
                };
                self.styles
                    .push(style.fg(color).add_modifier(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.request_blank_line();
                self.containers.push(Container::Quote);
                self.styles.push(style.fg(self.palette.fg_secondary));
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                self.request_blank_line();
                self.code = Some(CodeBlock {
                    language: match kind {
                        CodeBlockKind::Fenced(info) => {
                            info.split_whitespace().next().unwrap_or("").to_owned()
                        }
                        CodeBlockKind::Indented => String::new(),
                    },
                    text: String::new(),
                });
            }
            Tag::List(start) => self.start_list(start),
            Tag::Item => self.start_item(),
            Tag::Paragraph => self.mark_current_item_loose(),
            Tag::Emphasis => self.styles.push(style.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(style.add_modifier(Modifier::BOLD)),
            Tag::TableHead => self.styles.push(
                style
                    .fg(self.palette.accent_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Tag::Strikethrough => self.styles.push(style.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                let target = crate::path_link::markdown(&dest_url);
                // Local links are styled when painted, alongside their active hit areas.
                let style = if target.is_some() {
                    style
                } else {
                    style
                        .fg(self.palette.accent_primary)
                        .add_modifier(Modifier::UNDERLINED)
                };
                self.link = Some(LinkState {
                    target,
                    dest_url: dest_url.into_string(),
                    label: String::new(),
                });
                self.styles.push(style);
            }
            Tag::Table(alignments) => {
                self.flush_inline();
                self.request_blank_line();
                self.table = Some(Table::new(alignments));
            }
            _ => {}
        }
    }

    pub(super) fn on_end(&mut self, tag: TagEnd, at_stream_end: bool) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => {
                self.flush_inline();
                self.request_blank_line();
            }
            TagEnd::Heading(_) => {
                self.flush_heading();
                self.styles.pop();
                self.request_blank_line();
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.styles.pop();
                self.containers.pop();
                self.request_blank_line();
            }
            TagEnd::CodeBlock => self.flush_code(at_stream_end),
            TagEnd::List(_) => {
                self.list_counters.pop();
                if self.list_counters.is_empty() {
                    self.request_blank_line();
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                self.emit_empty_item();
                let is_loose = matches!(
                    self.containers.pop(),
                    Some(Container::Item { loose: true, .. })
                );
                if is_loose {
                    self.request_blank_line();
                } else {
                    self.pending_blank_line = false;
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some(link) = self.link.take()
                    && !link.dest_url.is_empty()
                    && !link.dest_url.starts_with('#')
                    && !link.label.contains(&link.dest_url)
                {
                    let short = truncate_with_ellipsis(&link.dest_url, 42);
                    let muted = Style::new().fg(self.palette.fg_muted);
                    self.inline.push(Span::styled(" (", muted), None);
                    self.inline.push(Span::styled(short, muted), link.target);
                    self.inline.push(Span::styled(")", muted), None);
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.push_cell(std::mem::take(&mut self.inline));
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    table.finish_row();
                }
                if tag == TagEnd::TableHead {
                    self.styles.pop();
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    let palette = self.palette;
                    self.emit_block(|width| table.render(width, palette));
                    self.request_blank_line();
                }
            }
            _ => {}
        }
    }

    fn start_list(&mut self, start: Option<u64>) {
        self.flush_inline();
        self.emit_empty_item();
        if self.list_counters.is_empty() {
            self.request_blank_line();
        } else {
            // Keep an item's lead-in text attached to its immediate sub-list.
            self.pending_blank_line = false;
        }
        self.list_counters.push(start);
    }

    fn start_item(&mut self) {
        let marker = if let Some(Some(number)) = self.list_counters.last_mut() {
            let marker = format!("{number}. ");
            *number += 1;
            marker
        } else {
            "• ".to_owned()
        };
        self.containers.push(Container::Item {
            marker,
            pending: true,
            loose: false,
        });
    }

    fn mark_current_item_loose(&mut self) {
        if let Some(Container::Item { loose, .. }) = self
            .containers
            .iter_mut()
            .rev()
            .find(|c| matches!(c, Container::Item { .. }))
        {
            *loose = true;
        }
    }
    fn flush_heading(&mut self) {
        let level = self.heading.take();
        let inline = std::mem::take(&mut self.inline);
        if inline.spans.is_empty() {
            return;
        }
        let palette = self.palette;
        self.emit_block(|width| match level {
            Some(HeadingLevel::H1) => {
                let mut lines = inline.wrap(width, None, None);
                let max_w = lines.iter().map(|row| row.width()).max().unwrap_or(0);
                if max_w > 0 {
                    let rule_color = palette.void_blend(palette.accent_primary, 0.55);
                    lines.push(RenderedLine::from(Span::styled(
                        "─".repeat(max_w.clamp(4, width)),
                        Style::new().fg(rule_color),
                    )));
                }
                lines
            }
            Some(HeadingLevel::H2) => inline.wrap(width, None, None),
            Some(HeadingLevel::H3) => {
                let mark = Span::styled("▸ ", Style::new().fg(palette.accent_thinking));
                let cont = Span::raw("  ");
                inline.wrap(width, Some(mark), Some(&cont))
            }
            _ => {
                let mark = Span::styled("· ", Style::new().fg(palette.fg_muted));
                let cont = Span::raw("  ");
                inline.wrap(width, Some(mark), Some(&cont))
            }
        });
    }

    fn emit_empty_item(&mut self) {
        if matches!(
            self.containers.last(),
            Some(Container::Item { pending: true, .. })
        ) {
            self.emit_block(|_| vec![RenderedLine::default()]);
        }
    }

    pub(super) fn emit_block(&mut self, render: impl FnOnce(usize) -> Vec<RenderedLine>) {
        if self.pending_blank_line {
            if self.lines.last().is_some_and(|line| !line.spans.is_empty()) {
                self.lines.push(RenderedLine::blank());
            }
            self.pending_blank_line = false;
        }

        let mut first_spans = Vec::new();
        let mut cont_spans = Vec::new();
        let quote_style = Style::new().fg(self.palette.accent_thinking);
        let item_style = Style::new().fg(self.palette.fg_muted);

        for container in &mut self.containers {
            match container {
                Container::Quote => {
                    first_spans.push(Span::styled("▎ ", quote_style));
                    cont_spans.push(Span::styled("▎ ", quote_style));
                }
                Container::Item {
                    marker, pending, ..
                } => {
                    let indent = " ".repeat(marker.width());
                    if *pending {
                        first_spans.push(Span::styled(marker.clone(), item_style));
                    } else {
                        first_spans.push(Span::raw(indent.clone()));
                    }
                    cont_spans.push(Span::raw(indent));
                    *pending = false;
                }
            }
        }

        // Keep the closest container markers when a deep nest reaches the right margin.
        let total_cont_w: usize = cont_spans.iter().map(Span::width).sum();
        let skip = total_cont_w.saturating_sub(self.max_width.saturating_sub(2));
        let prefix = trim_prefix_spans(first_spans, skip);
        let rest = trim_prefix_spans(cont_spans, skip);
        let rest_w: usize = rest.iter().map(Span::width).sum();
        let width = self.max_width - rest_w;

        let mut lines = render(width);
        if rest_w > 0 {
            for (index, line) in lines.iter_mut().enumerate() {
                let prepend = if index == 0 { &prefix } else { &rest };
                if index == 0 || !line.spans.is_empty() {
                    line.prefix += prepend.iter().map(Span::width).sum::<usize>();
                    let mut combined = prepend.clone();
                    combined.extend(std::mem::take(&mut line.spans));
                    line.spans = combined;
                }
            }
        }
        self.lines.extend(lines);
    }
}

fn trim_prefix_spans(spans: Vec<Span<'static>>, mut skip: usize) -> Vec<Span<'static>> {
    if skip == 0 {
        return spans;
    }
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if skip == 0 {
            out.push(span);
            continue;
        }
        let mut kept = String::new();
        for ch in span.content.chars() {
            let cw = ch.width().unwrap_or(0);
            if skip > 0 {
                skip = skip.saturating_sub(cw.max(1));
            } else {
                kept.push(ch);
            }
        }
        if !kept.is_empty() {
            out.push(Span::styled(kept, span.style));
        }
    }
    out
}
