//! Individual timeline item renderers and live streaming tail preview.
//!
//! `conversation` renders user messages, assistant turns and thinking blocks, and
//! `tool` renders tool and shell cards. This module keeps the dispatch, the live
//! tail, the speaker gutters and the small shared formatting helpers.

mod conversation;
mod diff;
mod filesystem;
mod tool;
mod web;
mod worker;

use crate::ui::widgets::selection::RenderedLine;

use crate::ui::widgets::selection::index_lines;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::{ActiveStreamBuffer, NoticeLevel, TimelineItem};
use crate::ui::theme::ThemePalette;

use super::super::markdown::{mapped_spans, wrap_plain_text};

use conversation::{
    render_assistant_body, render_assistant_turn, render_run_metrics, render_thinking_block,
    render_user_message,
};
use tool::{render_shell_card, render_tool_card_item};

pub(super) use tool::has_tool_disclosure;

pub(super) const SPEAKER_GUTTER_MIN_WIDTH: u16 = 5;
pub(super) const SPEAKER_RAIL: &str = "▌ ";

/// Parallel worker summary shown before the first card of a run+step group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WorkerGroupSummary {
    pub(super) finished: u32,
    pub(super) total: u32,
}

/// Worker group context attached to one timeline card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct WorkerGroup {
    /// `true` while more than one worker in the group is still in progress.
    pub(super) compact: bool,
    /// Present only on the first card while a multi-worker group is still active.
    pub(super) summary: Option<WorkerGroupSummary>,
}

/// Shared rendering parameters for timeline blocks.
#[derive(Clone, Copy)]
pub(super) struct CardRenderCtx<'a> {
    pub(super) now: std::time::Instant,
    pub(super) width: usize,
    pub(super) shell_limit: usize,
    pub(super) language: UiLanguage,
    pub(super) palette: &'a ThemePalette,
    pub(super) has_gutter: bool,
    /// Parallel worker group context for this card, if any.
    pub(super) worker_group: WorkerGroup,
}

/// Renders an archived [`TimelineItem`] into wrapped lines followed by one breathing blank line.
pub(super) fn render_item_lines(
    item: &TimelineItem,
    ctx: CardRenderCtx<'_>,
    show_assistant_label: bool,
) -> Vec<RenderedLine> {
    let mut out = match item {
        TimelineItem::UserMessage { text, .. } => {
            render_user_message(text, ctx.width, ctx.language, ctx.palette, ctx.has_gutter)
        }
        TimelineItem::AssistantTurn {
            text,
            citations,
            truncated,
            ..
        } => render_assistant_turn(text, citations, *truncated, ctx),
        TimelineItem::ThinkingBlock { .. } => {
            render_thinking_block(item, ctx.width, ctx.language, ctx.palette)
        }
        TimelineItem::WebSearch {
            calls, collapsed, ..
        } => web::render(calls, Some(*collapsed), ctx),
        TimelineItem::ToolCallCard { .. } => {
            let mut rows = render_tool_card_item(item, ctx);
            if let Some(summary) = ctx.worker_group.summary {
                rows.insert(0, worker::summary_line(summary, ctx));
            }
            rows
        }
        TimelineItem::ShellCard { card, .. } => {
            render_shell_card(card, ctx.width, ctx.shell_limit, ctx.language, ctx.palette)
        }
        TimelineItem::SystemNotice { level, text, .. } => {
            render_system_notice(*level, &text.display(ctx.language), ctx.width, ctx.palette)
        }
        TimelineItem::RunMetrics { metrics, .. } => render_run_metrics(metrics, ctx),
    };
    if show_assistant_label {
        decorate_assistant_start(&mut out, ctx);
    }
    out.push(RenderedLine::default());
    index_lines(&mut out);
    out
}

/// Returns the outdented speaker tag rendered in the left margin of row 0 when `has_gutter` holds.
pub(super) fn item_gutter_label(
    item: &TimelineItem,
    show_assistant_label: bool,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Option<Span<'static>> {
    match item {
        TimelineItem::UserMessage { .. } => Some(Span::styled(
            format!("{} ", i18n::text(language, "timeline-user")),
            Style::new().fg(palette.fg_secondary),
        )),
        _ if show_assistant_label => Some(assistant_label(palette)),
        _ => None,
    }
}

/// Returns the assistant speaker tag.
pub(super) fn assistant_label(palette: &ThemePalette) -> Span<'static> {
    Span::styled(
        "Vela ",
        Style::new()
            .fg(palette.fg_primary)
            .add_modifier(Modifier::BOLD),
    )
}

/// Renders the live tail and returns the gutter rows for its first block and prose.
pub(super) fn render_live_stream(
    stream: &ActiveStreamBuffer,
    ctx: CardRenderCtx<'_>,
    starts_run: bool,
) -> (Vec<RenderedLine>, [Option<usize>; 2], usize) {
    let CardRenderCtx {
        width,
        language,
        palette,
        ..
    } = ctx;
    let mut lines = Vec::new();

    if !stream.thinking_text.is_empty() {
        let label = i18n::text(language, "timeline-thinking");
        let first_prefix = format!("  ✦ {label} · ");
        let continuation = " ".repeat(first_prefix.width());
        let wrapped = wrap_plain_text(
            &stream.thinking_text,
            width.saturating_sub(first_prefix.width()).max(16),
        );
        let tail_start = wrapped.len().saturating_sub(3);
        for (idx, seg) in wrapped.iter().skip(tail_start).enumerate() {
            if idx == 0 {
                lines.push(
                    RenderedLine::from(vec![
                        Span::styled("  ✦ ", Style::new().fg(palette.accent_thinking)),
                        Span::styled(format!("{label} · "), palette.text_muted()),
                        Span::styled(seg.clone(), palette.text_muted()),
                    ])
                    .content(first_prefix.width(), seg.clone()),
                );
            } else {
                lines.push(
                    RenderedLine::from(Span::styled(
                        format!("{continuation}{seg}"),
                        palette.text_muted(),
                    ))
                    .content(first_prefix.width(), seg.clone()),
                );
            }
        }
    }

    lines.extend(web::render(&stream.web_searches, None, ctx));
    let mut body = render_assistant_body(&stream.assistant_text, &stream.citations, ctx, true);
    let body_row = (!body.is_empty()).then_some(lines.len());
    decorate_assistant_start(&mut body, ctx);
    lines.extend(body);

    for tc in stream.visible_tool_calls() {
        let fallback = i18n::text(language, "timeline-tool");
        let name = tc.tool_name.as_deref().unwrap_or(&fallback);
        lines.push(RenderedLine::from(vec![
            Span::styled("  ● ", Style::new().fg(palette.accent_thinking)),
            Span::styled(
                i18n::format(language, "timeline-tool-preparing", &[("tool", name)]),
                palette.text_muted(),
            ),
        ]));
    }

    let first_row = (starts_run && !lines.is_empty() && body_row != Some(0)).then_some(0);
    if first_row.is_some() {
        decorate_assistant_start(&mut lines, ctx);
    }
    let gutter_rows = if ctx.has_gutter {
        [first_row, body_row]
    } else {
        [None; 2]
    };
    let split = body_row.map_or(lines.len(), |start| {
        start
            + if first_row.is_some() && !ctx.has_gutter {
                2
            } else {
                0
            }
    });
    let (thinking, answer) = lines.split_at_mut(split);
    index_lines(thinking);
    index_lines(answer);
    (lines, gutter_rows, split)
}

fn decorate_assistant_start(lines: &mut Vec<RenderedLine>, ctx: CardRenderCtx<'_>) {
    if lines.is_empty() {
        return;
    }
    if ctx.has_gutter {
        attach_gutter_rail(lines, ctx.palette.fg_secondary);
        return;
    }
    lines.splice(
        ..0,
        [
            RenderedLine::from(vec![
                Span::styled(SPEAKER_RAIL, Style::new().fg(ctx.palette.fg_secondary)),
                assistant_label(ctx.palette),
            ]),
            RenderedLine::default(),
        ],
    );
}

pub(super) fn attach_gutter_rail(lines: &mut [RenderedLine], rail_color: Color) {
    let rail = Span::styled(SPEAKER_RAIL, Style::new().fg(rail_color));
    let Some(first) = lines.first_mut() else {
        return;
    };
    if first.spans.first().is_some_and(|s| s.content == "  ") {
        first.spans[0] = rail;
    } else if let Some(s) = first.spans.first_mut()
        && let Some(rest) = s.content.strip_prefix("  ")
    {
        let rest_owned = rest.to_owned();
        let style = s.style;
        *s = Span::styled(rest_owned, style);
        first.spans.insert(0, rail);
    } else {
        first.prefix += rail.width();
        first.spans.insert(0, rail);
    }
}

fn render_system_notice(
    level: NoticeLevel,
    text: &str,
    width: usize,
    palette: &ThemePalette,
) -> Vec<RenderedLine> {
    let color = match level {
        NoticeLevel::Info => palette.fg_muted,
        NoticeLevel::Warn => palette.accent_approval,
        NoticeLevel::Error => palette.accent_error,
    };
    let prefix = Span::styled("  ● ", Style::new().fg(color));
    let cont = Span::styled("    ", Style::new().fg(color));
    mapped_spans(
        &[Span::styled(text.to_owned(), Style::new().fg(color))],
        width,
        Some(prefix),
        Some(&cont),
    )
}

pub(super) fn format_duration_1dp(ms: u64) -> String {
    format!("{}.{}s", ms / 1000, (ms % 1000) / 100)
}

pub(super) fn format_duration_2dp(ms: u64) -> String {
    format!("{}.{:02}s", ms / 1000, (ms % 1000) / 10)
}

#[cfg(test)]
mod tests {

    use crate::state::store::ToolCardStatus;

    use super::*;

    #[test]
    fn running_tool_card_times_only_live_calls() -> Result<(), Box<dyn std::error::Error>> {
        let palette = ThemePalette::default();
        let start = std::time::Instant::now();
        let mut item = TimelineItem::ToolCallCard {
            id: crate::contracts::TimelineItemId::next(),
            run_id: vela_protocol::RunId::new("run-elapsed")?,
            step_index: vela_protocol::StepIndex::FIRST,
            tool_call_id: vela_protocol::ToolCallId::new("call-elapsed")?,
            tool_name: "shell".to_owned(),
            risk_level: vela_protocol::ToolRiskLevel::Destructive,
            args_summary: "cargo build".to_owned(),
            command: None,
            task: None,
            detail_output: None,
            status: ToolCardStatus::Running {
                started_at: Some(start),
                child: None,
            },
            collapsed: true,
        };

        let ctx = CardRenderCtx {
            now: start + std::time::Duration::from_millis(1250),
            width: 80,
            shell_limit: 6,
            language: UiLanguage::English,
            palette: &palette,
            has_gutter: true,
            worker_group: WorkerGroup::default(),
        };
        let header = |item: &TimelineItem| render_tool_card_item(item, ctx)[0].to_string();
        assert!(header(&item).ends_with("running · 1.2s"));
        if let TimelineItem::ToolCallCard {
            status: ToolCardStatus::Running { started_at, .. },
            ..
        } = &mut item
        {
            *started_at = None;
        }
        assert!(header(&item).ends_with("running"));
        Ok(())
    }

    #[test]
    fn expanded_tool_detail_sanitizes_controls_and_keeps_lines()
    -> Result<(), Box<dyn std::error::Error>> {
        let palette = ThemePalette::default();
        let item = TimelineItem::ToolCallCard {
            id: crate::contracts::TimelineItemId::next(),
            run_id: vela_protocol::RunId::new("run-ctrl")?,
            step_index: vela_protocol::StepIndex::FIRST,
            tool_call_id: vela_protocol::ToolCallId::new("call-ctrl")?,
            tool_name: "custom_tool".to_owned(),
            risk_level: vela_protocol::ToolRiskLevel::ReadOnly,
            args_summary: "inspect".to_owned(),
            command: None,
            task: None,
            detail_output: Some("ok\x1b[2J\r\nnext".to_owned()),
            status: ToolCardStatus::Finished {
                success: true,
                duration: None,
                report: None,
                output_summary: String::new(),
                error_code: None,
                advisory: None,
                child: None,
            },
            collapsed: false,
        };
        let ctx = CardRenderCtx {
            now: std::time::Instant::now(),
            width: 80,
            shell_limit: 6,
            language: UiLanguage::English,
            palette: &palette,
            has_gutter: true,
            worker_group: WorkerGroup::default(),
        };
        let lines = render_tool_card_item(&item, ctx);
        assert_eq!(lines.len(), 3);
        let first_detail = lines[1].to_string();
        assert!(!first_detail.contains('\x1b'));
        assert!(!first_detail.contains('\r'));
        assert!(first_detail.contains("ok␛[2J"));
        assert!(lines[2].to_string().contains("next"));
        Ok(())
    }

    #[test]
    fn renders_user_file_references_with_composer_badge_style() {
        let palette = ThemePalette::default();
        let lines = render_user_message(
            r"@tui 和 @src/你好\ world.rs 以及 foo@bar.com 与 @",
            80,
            UiLanguage::Chinese,
            &palette,
            false,
        );
        let body = &lines[1];
        assert_eq!(
            body.to_string(),
            "  tui 和 src/你好 world.rs 以及 foo@bar.com 与 @"
        );
        let tui_span = body.spans.iter().find(|s| s.content == "tui");
        assert!(tui_span.is_some());
        if let Some(span) = tui_span {
            assert_eq!(span.style.fg, Some(palette.accent_primary));
        }
        let path_span = body.spans.iter().find(|s| s.content == "src/你好 world.rs");
        assert!(path_span.is_some());
        if let Some(span) = path_span {
            assert_eq!(span.style.fg, Some(palette.accent_primary));
        }
    }

    #[test]
    fn renders_same_row_gutter_rail_while_preserving_body_alignment() {
        let palette = ThemePalette::default();
        let user_lines =
            render_user_message("hello\nworld", 40, UiLanguage::English, &palette, true);
        assert_eq!(user_lines[0].to_string(), "▌ hello");
        assert_eq!(user_lines[1].to_string(), "  world");

        let ctx = CardRenderCtx {
            now: std::time::Instant::now(),
            width: 40,
            shell_limit: 6,
            language: UiLanguage::English,
            palette: &palette,
            has_gutter: true,
            worker_group: WorkerGroup::default(),
        };
        let mut assistant_lines = render_assistant_turn("line 1\n\nline 2", &[], false, ctx);
        decorate_assistant_start(&mut assistant_lines, ctx);
        assert_eq!(assistant_lines[0].to_string(), "▌ line 1");
        assert_eq!(assistant_lines[2].to_string(), "  line 2");
    }
}
