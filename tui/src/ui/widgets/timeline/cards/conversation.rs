//! User messages, assistant turns and thinking blocks.

use crate::ui::widgets::selection::RenderedLine;
use ratatui::style::Style;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::composer::{decode_file_prefix, file_reference_ranges};
use crate::state::store::{RunCompletionMetrics, TimelineItem};
use crate::ui::theme::ThemePalette;

use super::super::super::markdown::{mapped_spans, render_mapped_markdown, truncate_with_ellipsis};
use super::{CardRenderCtx, SPEAKER_RAIL, attach_gutter_rail, format_duration_1dp};

pub(super) fn render_user_message(
    text: &str,
    width: usize,
    language: UiLanguage,
    palette: &ThemePalette,
    has_gutter: bool,
) -> Vec<RenderedLine> {
    let mut lines = if has_gutter {
        Vec::new()
    } else {
        vec![RenderedLine::from(vec![
            Span::styled(SPEAKER_RAIL, Style::new().fg(palette.accent_primary)),
            Span::styled(
                i18n::text(language, "timeline-user"),
                Style::new().fg(palette.fg_secondary),
            ),
        ])]
    };
    let indent = Span::styled("  ", palette.text_primary());
    let spans = user_message_spans(text, palette);
    let mut wrapped = mapped_spans(&spans, width, Some(indent.clone()), Some(&indent));
    if has_gutter {
        attach_gutter_rail(&mut wrapped, palette.accent_primary);
    }
    lines.extend(wrapped);
    lines
}

fn user_message_spans(text: &str, palette: &ThemePalette) -> Vec<Span<'static>> {
    let ref_style = Style::new().fg(palette.accent_primary);
    let mut spans = Vec::new();
    let mut prev_end = 0;

    for range in file_reference_ranges(text, 0) {
        let body = &text[range.start + 1..range.end];
        if body.is_empty() || body.starts_with('@') {
            continue;
        }
        if range.start > prev_end {
            spans.push(Span::styled(
                text[prev_end..range.start].to_owned(),
                palette.text_primary(),
            ));
        }
        spans.push(Span::styled(decode_file_prefix(body), ref_style));
        prev_end = range.end;
    }

    if prev_end < text.len() || spans.is_empty() {
        spans.push(Span::styled(
            text[prev_end..].to_owned(),
            palette.text_primary(),
        ));
    }
    spans
}

pub(super) fn render_assistant_turn(
    text: &str,
    citations: &[vela_protocol::WebCitation],
    truncated: bool,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let mut body = render_assistant_body(text, citations, ctx, false);
    if truncated {
        body.push(RenderedLine::from(Span::styled(
            format!("  {}", i18n::text(ctx.language, "timeline-truncated")),
            Style::new().fg(ctx.palette.accent_approval),
        )));
    }
    body
}

pub(super) fn render_assistant_body(
    text: &str,
    citations: &[vela_protocol::WebCitation],
    ctx: CardRenderCtx<'_>,
    streaming: bool,
) -> Vec<RenderedLine> {
    if text.is_empty() && citations.is_empty() {
        return Vec::new();
    }
    let inner_w = ctx.width.saturating_sub(2);
    let annotated = super::web::annotate(text, citations);
    let mut body = render_mapped_markdown(&annotated, inner_w, ctx.palette, streaming);
    body.extend(super::web::sources(citations, inner_w, ctx));
    for line in &mut body {
        line.prefix += 2;
        line.spans
            .insert(0, Span::styled("  ", ctx.palette.text_primary()));
    }
    body
}

pub(super) fn render_thinking_block(
    item: &TimelineItem,
    width: usize,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Vec<RenderedLine> {
    let TimelineItem::ThinkingBlock {
        text,
        duration_ms,
        collapsed,
        ..
    } = item
    else {
        return Vec::new();
    };
    let dur = duration_ms.map_or_default(|ms| format!(" · {}", format_duration_1dp(ms)));
    let thought = i18n::text(language, "timeline-thought");
    if *collapsed {
        return vec![RenderedLine::from(vec![
            Span::styled("  ✦ ", Style::new().fg(palette.accent_thinking)),
            Span::styled(thought.into_owned(), palette.text_muted()),
            Span::styled(format!("{dur} ▸"), Style::new().fg(palette.fg_subtle)),
        ])];
    }
    let mut lines = vec![RenderedLine::from(vec![
        Span::styled("  ✦ ", Style::new().fg(palette.accent_thinking)),
        Span::styled(thought.into_owned(), palette.text_muted()),
        Span::styled(format!("{dur} ▾"), Style::new().fg(palette.fg_subtle)),
    ])];
    let prefix = Span::styled("    ", palette.text_muted());
    let wrapped = mapped_spans(
        &[Span::styled(text.to_owned(), palette.text_muted())],
        width,
        Some(prefix.clone()),
        Some(&prefix),
    );
    lines.extend(wrapped);
    lines
}

pub(super) fn render_run_metrics(
    metrics: &RunCompletionMetrics,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let badge = "✓ ";
    let left_margin = 2.min(ctx.width);
    let budget = ctx.width.saturating_sub(left_margin + badge.width());
    if budget == 0 {
        return Vec::new();
    }
    let duration = format_run_duration(metrics.total_duration_ms);
    let duration_text = i18n::format(
        ctx.language,
        "timeline-run-duration",
        &[("duration", &duration)],
    );
    let tps_text = metrics.tps().map(|tps| {
        let formatted = format!("{tps:.1}");
        i18n::format(ctx.language, "timeline-run-tps", &[("tps", &formatted)]).into_owned()
    });
    let sep = " · ";
    let duration_w = duration_text.width();
    let (body_spans, body_w) = if let Some(tps_text) = tps_text
        && duration_w + sep.width() + tps_text.width() <= budget
    {
        let width = duration_w + sep.width() + tps_text.width();
        (
            vec![
                Span::styled(duration_text.into_owned(), ctx.palette.text_muted()),
                Span::styled(sep, Style::new().fg(ctx.palette.fg_subtle)),
                Span::styled(tps_text, ctx.palette.text_muted()),
            ],
            width,
        )
    } else {
        let clipped = truncate_with_ellipsis(&duration_text, budget);
        let width = clipped.width();
        (vec![Span::styled(clipped, ctx.palette.text_muted())], width)
    };
    let pad = ctx.width.saturating_sub(badge.width() + body_w);
    let mut spans = Vec::with_capacity(2 + body_spans.len());
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(
        badge,
        Style::new().fg(ctx.palette.accent_success),
    ));
    spans.extend(body_spans);
    vec![RenderedLine::from(spans)]
}

fn format_run_duration(ms: u64) -> String {
    match ms {
        0 => "<1ms".to_owned(),
        1..=999 => format!("{ms}ms"),
        1_000..=59_999 => format_duration_1dp(ms),
        60_000..=3_599_999 => {
            let secs = ms / 1000;
            format!("{}m {}s", secs / 60, secs % 60)
        }
        _ => {
            let secs = ms / 1000;
            format!("{}h {}m {}s", secs / 3600, (secs % 3600) / 60, secs % 60)
        }
    }
}
