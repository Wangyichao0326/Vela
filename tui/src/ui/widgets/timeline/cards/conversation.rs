//! User messages, assistant turns and thinking blocks.

use std::borrow::Cow;

use crate::ui::widgets::selection::RenderedLine;
use ratatui::style::Style;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::composer::{decode_file_prefix, file_reference_ranges};
use crate::state::store::{RunCompletionMetrics, TimelineItem};
use crate::ui::theme::ThemePalette;
use crate::ui::widgets::format_k;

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
    let extras = collect_run_metric_extras(metrics, ctx.language);
    let (body_spans, body_w) = layout_run_metric_segments(&duration_text, extras, budget, ctx);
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

fn collect_run_metric_extras(
    metrics: &RunCompletionMetrics,
    language: UiLanguage,
) -> Vec<Cow<'static, str>> {
    let mut segments = Vec::with_capacity(5);
    if let Some(tps) = metrics.tps() {
        let formatted = format!("{tps:.1}");
        segments.push(i18n::format(
            language,
            "timeline-run-tps",
            &[("tps", &formatted)],
        ));
    }
    if let Some(child_cost) = metrics.llm.child_cost_micros {
        let main_cost = metrics.llm.cost_micros.unwrap_or(0);
        let total = format_usd(
            main_cost.saturating_add(child_cost),
            metrics.llm.cost_partial || metrics.llm.child_cost_partial,
        );
        let main = format_usd(main_cost, metrics.llm.cost_partial);
        let child = format_usd(child_cost, metrics.llm.child_cost_partial);
        segments.push(i18n::format(
            language,
            "timeline-run-cost-split",
            &[("total", &total), ("main", &main), ("child", &child)],
        ));
    } else if let Some(cost_micros) = metrics.llm.cost_micros {
        segments.push(Cow::Owned(format_usd(
            cost_micros,
            metrics.llm.cost_partial || metrics.llm.child_cost_partial,
        )));
    }
    let usage = &metrics.llm.usage;
    if let Some(ratio) = usage.cache_hit_ratio().filter(|&ratio| ratio > 0.0) {
        let rate = format!("{:.0}", ratio * 100.0);
        segments.push(i18n::format(
            language,
            "timeline-run-cache",
            &[("rate", &rate)],
        ));
    }
    if let Some(write_tokens) = usage.cache_write_tokens.filter(|&tokens| tokens > 0) {
        let tokens = format_k(write_tokens);
        segments.push(i18n::format(
            language,
            "timeline-run-cache-write",
            &[("tokens", &tokens)],
        ));
    }
    if let Some(reasoning) = usage.reasoning_tokens.filter(|&tokens| tokens > 0) {
        let tokens = format_k(reasoning);
        let text = if let Some(ratio) = usage.reasoning_ratio() {
            let rate = format!("{:.0}", ratio * 100.0);
            i18n::format(
                language,
                "timeline-run-reasoning",
                &[("tokens", &tokens), ("rate", &rate)],
            )
        } else {
            i18n::format(
                language,
                "timeline-run-reasoning-no-ratio",
                &[("tokens", &tokens)],
            )
        };
        segments.push(text);
    }
    segments
}

/// Formats micro-USD as a compact dollar amount with trailing zeros trimmed,
/// so values around `$0.01` and `$1` keep a stable width.
///
/// Rates originate from models.dev in USD, so the currency symbol is not localized.
fn format_usd(micros: u64, partial: bool) -> String {
    let prefix = if partial { "~" } else { "" };
    if micros == 0 {
        return format!("{prefix}$0");
    }
    if micros < 100 {
        return format!("{prefix}<$0.0001");
    }
    #[allow(clippy::cast_precision_loss)]
    let usd = format!("{:.4}", (micros as f64) / 1_000_000.0);
    let trimmed = usd.trim_end_matches('0').trim_end_matches('.');
    format!("{prefix}${trimmed}")
}

fn layout_run_metric_segments(
    duration_text: &str,
    extras: Vec<Cow<'static, str>>,
    budget: usize,
    ctx: CardRenderCtx<'_>,
) -> (Vec<Span<'static>>, usize) {
    let duration_w = duration_text.width();
    if duration_w > budget {
        let clipped = truncate_with_ellipsis(duration_text, budget);
        let width = clipped.width();
        return (vec![Span::styled(clipped, ctx.palette.text_muted())], width);
    }
    let sep = " · ";
    let sep_w = sep.width();
    let mut spans = vec![Span::styled(
        duration_text.to_owned(),
        ctx.palette.text_muted(),
    )];
    let mut width = duration_w;
    for segment in extras {
        let next_w = width + sep_w + segment.width();
        if next_w > budget {
            break;
        }
        spans.push(Span::styled(sep, Style::new().fg(ctx.palette.fg_subtle)));
        spans.push(Span::styled(segment.into_owned(), ctx.palette.text_muted()));
        width = next_w;
    }
    (spans, width)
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
