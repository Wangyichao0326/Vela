//! CommonMark/GFM to Ratatui line conversion.
//!
//! `blocks` handles the block-level tags and composes container prefixes, and
//! `code` paints fenced code with syntax highlighting. This module owns the
//! builder state, the inline flush path and the public entry point.

mod blocks;
mod code;

use crate::contracts::selection::PathLink;
use crate::ui::widgets::selection::{PathSpan, RenderedLine, attach_links};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser};
use ratatui::style::Style;
#[cfg(test)]
use ratatui::text::Line;
use ratatui::text::Span;
use std::path::Path;
use std::sync::Arc;

use crate::ui::theme::ThemePalette;

use super::table::Table;
use super::wrap::mapped_spans;

pub(super) enum Container {
    Quote,
    Item {
        marker: String,
        pending: bool,
        loose: bool,
    },
}

pub(super) struct CodeBlock {
    pub(super) language: String,
    pub(super) text: String,
}

pub(super) struct LinkState {
    pub(super) dest_url: String,
    pub(super) label: String,
    target: Option<Arc<Path>>,
}

#[derive(Default)]
pub(super) struct Inline {
    pub(super) spans: Vec<Span<'static>>,
    links: Vec<PathSpan>,
    bytes: usize,
}

impl Inline {
    fn push(&mut self, span: Span<'static>, target: Option<Arc<Path>>) {
        let start = self.bytes;
        self.bytes += span.content.len();
        if let Some(target) = target
            && start < self.bytes
        {
            self.links.push(PathSpan {
                bytes: start..self.bytes,
                target: PathLink::from_prose(target),
            });
        }
        self.spans.push(span);
    }

    pub(super) fn wrap(
        &self,
        width: usize,
        first: Option<Span<'static>>,
        rest: Option<&Span<'static>>,
    ) -> Vec<RenderedLine> {
        let mut rows = mapped_spans(&self.spans, width, first, rest);
        attach_links(&mut rows, &self.links);
        rows
    }
}

struct MarkdownBuilder<'a> {
    pub(super) palette: &'a ThemePalette,
    pub(super) max_width: usize,
    pub(super) lines: Vec<RenderedLine>,
    inline: Inline,
    pub(super) styles: Vec<Style>,
    pub(super) containers: Vec<Container>,
    pub(super) list_counters: Vec<Option<u64>>,
    pub(super) heading: Option<HeadingLevel>,
    pub(super) link: Option<LinkState>,
    pub(super) code: Option<CodeBlock>,
    pub(super) table: Option<Table>,
    pub(super) pending_blank_line: bool,
}

impl<'a> MarkdownBuilder<'a> {
    fn new(palette: &'a ThemePalette, max_width: usize) -> Self {
        Self {
            palette,
            max_width,
            lines: Vec::new(),
            inline: Inline::default(),
            styles: vec![palette.text_primary()],
            containers: Vec::new(),
            list_counters: Vec::new(),
            heading: None,
            link: None,
            code: None,
            table: None,
            pending_blank_line: false,
        }
    }

    fn current_style(&self) -> Style {
        self.styles
            .last()
            .copied()
            .unwrap_or_else(|| self.palette.text_primary())
    }

    fn process(&mut self, event: Event<'_>, at_stream_end: bool) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag) => self.on_end(tag, at_stream_end),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                self.push_text(&text);
            }
            Event::Code(text) => {
                let style = self.current_style().fg(self.palette.accent_success);
                if let Some(link) = &mut self.link {
                    link.label.push_str(&text);
                    let target = link.target.clone();
                    self.inline
                        .push(Span::styled(text.into_string(), style), target);
                } else {
                    self.push_code(&text, style);
                }
            }
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.flush_inline(),
            Event::Rule => {
                self.flush_inline();
                self.request_blank_line();
                let style = Style::new().fg(self.palette.fg_subtle);
                self.emit_block(|width| {
                    vec![RenderedLine::from(Span::styled("─".repeat(width), style))]
                });
                self.request_blank_line();
            }
            Event::TaskListMarker(checked) => {
                let (mark, color) = if checked {
                    ("[✓] ", self.palette.accent_success)
                } else {
                    ("[ ] ", self.palette.fg_muted)
                };
                self.inline
                    .push(Span::styled(mark, self.current_style().fg(color)), None);
            }
            Event::FootnoteReference(label) => self.push_text(&format!("[^{label}]")),
            Event::InlineMath(math) | Event::DisplayMath(math) => self.push_text(&math),
        }
    }
}

impl MarkdownBuilder<'_> {
    /// Inline code keeps one colour; every path token inside it becomes its own link.
    fn push_code(&mut self, text: &str, style: Style) {
        let mut cursor = 0;
        for link in crate::path_link::inline_links(text) {
            if cursor < link.bytes.start {
                let plain = text[cursor..link.bytes.start].to_owned();
                self.inline.push(Span::styled(plain, style), None);
            }
            let token = text[link.bytes.clone()].to_owned();
            self.inline
                .push(Span::styled(token, style), Some(link.target));
            cursor = link.bytes.end;
        }
        if cursor < text.len() {
            self.inline
                .push(Span::styled(text[cursor..].to_owned(), style), None);
        }
    }

    fn push_text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.text.push_str(text);
        } else {
            if let Some(link) = &mut self.link {
                link.label.push_str(text);
            }
            let target = self.link.as_ref().and_then(|link| link.target.clone());
            self.inline
                .push(Span::styled(text.to_owned(), self.current_style()), target);
        }
    }

    fn request_blank_line(&mut self) {
        if !self.lines.is_empty() {
            self.pending_blank_line = true;
        }
    }

    fn flush_inline(&mut self) {
        if !self.inline.spans.is_empty() {
            let inline = std::mem::take(&mut self.inline);
            self.emit_block(|width| inline.wrap(width, None, None));
        }
    }
    fn finish(mut self) -> Vec<RenderedLine> {
        self.flush_inline();
        while self.lines.last().is_some_and(|line| line.spans.is_empty()) {
            self.lines.pop();
        }
        self.lines
    }
}

/// Parses CommonMark/GFM into Ratatui lines using the available terminal columns.
#[cfg(test)]
#[must_use]
pub fn render_markdown_lines(
    text: &str,
    max_width: usize,
    palette: &ThemePalette,
    streaming: bool,
) -> Vec<Line<'static>> {
    render_mapped_markdown(text, max_width, palette, streaming)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

pub(crate) fn render_mapped_markdown(
    text: &str,
    max_width: usize,
    palette: &ThemePalette,
    streaming: bool,
) -> Vec<RenderedLine> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut builder = MarkdownBuilder::new(palette, max_width.max(2));
    for (event, source) in Parser::new_ext(text, options).into_offset_iter() {
        // A block reaching the live tail can still change on the next chunk.
        // The parser emits End(CodeBlock) even for an unfinished fence at EOF.
        builder.process(event, streaming && source.end == text.len());
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    fn render(text: &str, width: usize, streaming: bool) -> Vec<Line<'static>> {
        let lines = render_markdown_lines(text, width, &ThemePalette::default(), streaming);
        assert!(lines.iter().all(|line| line.width() <= width), "{lines:?}");
        lines
    }

    #[test]
    fn aligns_wrapped_table_cells_with_cjk_and_inline_code() {
        let text =
            "| 文件 | 行 |\n| --- | ---: |\n| `src/very-long-file.rs` | 12 |\n| 已完成 | 2345 |";
        let lines = render(text, 16, false);
        let contents: Vec<_> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(
            contents,
            [
                "文件      │   行",
                "──────────┼─────",
                "src/very- │   12",
                "long-fil  │     ",
                "e.rs      │     ",
                "──────────┼─────",
                "已完成    │ 2345"
            ]
        );
        let palette = ThemePalette::default();
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(palette.accent_primary));
        assert!(lines[0].spans.iter().all(|span| span.style.bg.is_none()));
        assert_eq!(lines[1].spans[0].style, lines[5].spans[0].style);
    }

    #[test]
    fn stacks_table_cells_when_the_columns_do_not_fit() {
        let text = "| 文件 | 状态 | 提交 |\n| --- | --- | --- |\n| `abc.rs` | 完成 | 123 |";
        let lines = render(text, 12, true);
        assert_eq!(
            lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["▸ 文件", "  abc.rs", "▸ 状态", "  完成", "▸ 提交", "  123"]
        );
    }

    #[test]
    fn orders_nested_content_and_uses_each_list_marker_once() {
        let text = "> 9. first  \n>    hard break\n>    - [x] nested\n> 10. second\n>\n>     another paragraph\n>\n>     > quote";
        let lines = render(text, 24, false);
        let nonempty: Vec<_> = lines
            .iter()
            .filter(|line| !line.spans.is_empty())
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            nonempty,
            [
                "▎ 9. first",
                "▎    hard break",
                "▎    • [✓] nested",
                "▎ 10. second",
                "▎     another paragraph",
                "▎     ▎ quote"
            ]
        );
    }

    #[test]
    fn wraps_code_at_the_same_columns_in_preview_and_after_completion() {
        let text = "- sample\n\n  ```rust\n  \tlet n = 12;\n  \n  ```";
        let live = render(text.trim_end_matches("  ```"), 16, true);
        let done = render(text, 16, false);
        assert_eq!(live.len() + 1, done.len());
        assert_eq!(
            live.iter().map(ToString::to_string).collect::<Vec<_>>(),
            done[..live.len()]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(done[2].to_string(), "  ╭─ rust ─────╮");
        assert_eq!(done[3].to_string(), "  │     let n  │");
        assert_eq!(done[4].to_string(), "  │ ↪ = 12;    │");
        assert_eq!(done[5].to_string(), "  │            │");
        assert_eq!(done[6].to_string(), "  ╰────────────╯");
        assert_eq!(live[3].spans, done[3].spans);
    }

    #[test]
    fn closes_narrow_code_frames_with_wide_text_and_optional_language() {
        for (language, header) in [("", "╭──────╮"), ("长语言名", "╭─ 长… ╮")]
        {
            let text = format!("```{language}\n中文文字\n\nA\n```");
            let lines = render(&text, 8, false);
            assert_eq!(
                lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
                [
                    header,
                    "│ 中文 │",
                    "│ 文字 │",
                    "│      │",
                    "│ A    │",
                    "╰──────╯"
                ]
            );
            assert!(lines.iter().all(|line| line.width() == 8));
        }
    }

    #[test]
    fn keeps_cjk_punctuation_attached_across_spans_and_breaks() {
        let text = "调用（它是 `palette`）。";
        for width in 10..=30 {
            let lines = render(text, width, false);
            for line in &lines {
                let s = line.to_string();
                let trimmed = s.trim_start();
                assert!(
                    !trimmed.starts_with(['。', '）', ')']),
                    "width {width}: orphan closing punctuation in {lines:?}"
                );
                assert!(
                    !s.ends_with('（'),
                    "width {width}: orphan opening bracket in {lines:?}"
                );
            }
        }
    }

    #[test]
    fn links_each_path_in_an_inline_code_list() {
        // 一个反引号裹住三个路径、三个反引号各裹一个路径，结果都必须是三条独立链接。
        let texts = [
            "已更新 `scripts/install.sh、README.md、README.zh.md` 三个文件",
            "已更新 `scripts/install.sh`、`README.md`、`README.zh.md` 都已更新",
        ];
        // 宽窄都跑：换行把一条路径拆成两段时，两段的区间仍要各自对准自己那段字符。
        for text in texts {
            for width in [80, 16, 11] {
                let rows = render_mapped_markdown(text, width, &ThemePalette::default(), false);
                let mut pieces = std::collections::BTreeMap::new();
                for row in &rows {
                    let line: String = row
                        .line
                        .spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect();
                    for link in &row.links {
                        let slice = &line[link.bytes.clone()];
                        let target = link.target.path().to_string_lossy().into_owned();
                        assert!(
                            target.contains(slice),
                            "{slice:?} is not part of {target:?}"
                        );
                        pieces
                            .entry(target)
                            .or_insert_with(String::new)
                            .push_str(slice);
                    }
                }
                assert_eq!(
                    pieces,
                    std::collections::BTreeMap::from([
                        ("README.md".to_owned(), "README.md".to_owned()),
                        ("README.zh.md".to_owned(), "README.zh.md".to_owned()),
                        (
                            "scripts/install.sh".to_owned(),
                            "scripts/install.sh".to_owned()
                        ),
                    ]),
                    "width {width} of {text:?}"
                );
            }
        }
    }

    #[test]
    fn renders_distinct_heading_hierarchy_inline_code_chips_and_link_urls() {
        let palette = ThemePalette::default();
        let text = "# 一级\n\n## 二级\n\n### 三级\n\n正文 `code` 与 [文档](https://example.com/a)";
        let lines = render(text, 64, false);
        let contents: Vec<_> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(contents[0], "一级");
        assert_eq!(contents[1], "────");
        assert_eq!(contents[3], "二级");
        assert_eq!(contents[5], "▸ 三级");
        assert!(contents[7].contains("code"));
        assert!(contents[7].contains("文档 (https://example.com/a)"));

        let code_span = lines[7].spans.iter().find(|span| span.content == "code");
        assert!(
            code_span.is_some(),
            "expected inline code span in {:?}",
            lines[7]
        );
        if let Some(code_span) = code_span {
            assert_eq!(code_span.style.fg, Some(palette.accent_success));
            assert_eq!(code_span.style.bg, None);
        }
    }

    #[test]
    fn keeps_loose_list_spacing_symmetric_around_sublists() {
        let text = "1. 第一项：\n\n   - 子项 A\n   - 子项 B\n\n2. 第二项\n\n3. 第三项";
        let lines = render(text, 40, false);
        let contents: Vec<_> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(
            contents,
            [
                "1. 第一项：",
                "   • 子项 A",
                "   • 子项 B",
                "",
                "2. 第二项",
                "",
                "3. 第三项",
            ]
        );
    }
}
