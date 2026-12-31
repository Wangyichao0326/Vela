//! Live worker card section rendering (static preview, history, failure, and footer).

use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::{
    ChildActivity, ChildActivityDetail, ChildActivityOutcome, ChildFileOperation, ChildOutcome,
    ChildPhase, ChildProgress,
};
use crate::ui::widgets::markdown::{mapped_spans, truncate_with_ellipsis};
use crate::ui::widgets::selection::RenderedLine;

use super::diff::visible_controls;
use super::tool::{ToolHeader, disclosure_label, render_header};
use super::{CardRenderCtx, WorkerGroupSummary};

/// Show the automatic recent-activity preview after this much worker runtime.
const WORKER_PREVIEW_DELAY: Duration = Duration::from_secs(3);
/// Completed activities shown while only the collapsed preview is visible.
const PREVIEW_ACTIVITY_LIMIT: usize = 2;
/// Faint structural bar shared by every worker body row.
const WEAK_PREFIX: &str = "    │ ";

/// Borrowed fields needed to render one worker delegation card.
pub(super) struct WorkerRender<'a> {
    pub(super) header: ToolHeader<'a>,
    pub(super) args_summary: &'a str,
    pub(super) task: Option<&'a str>,
    pub(super) detail_output: Option<&'a str>,
    pub(super) collapsed: bool,
    pub(super) child: &'a ChildProgress,
}

/// Formats worker elapsed time with whole-second readability.
pub(super) fn format_worker_seconds(ms: u64) -> String {
    let secs = ms / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let minutes = secs / 60;
        let rest = secs % 60;
        if rest == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {rest}s")
        }
    } else {
        let hours = secs / 3_600;
        let minutes = (secs % 3_600) / 60;
        if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {minutes}m")
        }
    }
}

/// Faint group heading prepended before the first card of a running worker group.
pub(super) fn summary_line(summary: WorkerGroupSummary, ctx: CardRenderCtx<'_>) -> RenderedLine {
    let finished = summary.finished.to_string();
    let total = summary.total.to_string();
    let text = i18n::format(
        ctx.language,
        "timeline-worker-group-summary",
        &[("finished", &finished), ("total", &total)],
    );
    let text = truncate_with_ellipsis(&text, ctx.width.saturating_sub(2));
    RenderedLine::from(vec![
        Span::raw("  "),
        Span::styled(text, ctx.palette.text_muted()),
    ])
}

pub(super) fn render(worker: WorkerRender<'_>, ctx: CardRenderCtx<'_>) -> Vec<RenderedLine> {
    let WorkerRender {
        mut header,
        args_summary,
        task,
        detail_output,
        collapsed,
        child,
    } = worker;
    let running = child.is_running();
    let preview = collapsed && running && preview_ready(child, ctx);
    if running && (preview || !collapsed) {
        // The body carries phase and elapsed time, so the header drops its duplicate progress text.
        header.status.1.clear();
    }
    let disclosure = disclosure_label(
        collapsed,
        ctx,
        "timeline-tool-expand",
        "timeline-tool-collapse",
    );
    let mut rows = vec![render_header(header, args_summary, None, disclosure, ctx)];
    if !collapsed {
        push_task(&mut rows, task, ctx);
        push_activities(&mut rows, child, ctx, usize::MAX);
        if running {
            push_current(&mut rows, child, ctx);
        } else {
            push_terminal(&mut rows, child, ctx);
            push_result(&mut rows, detail_output, ctx);
        }
        push_footer(&mut rows, child, ctx);
    } else if preview {
        push_activities(&mut rows, child, ctx, PREVIEW_ACTIVITY_LIMIT);
        push_current(&mut rows, child, ctx);
        push_footer(&mut rows, child, ctx);
    } else if !running {
        push_terminal(&mut rows, child, ctx);
    }
    rows
}

fn preview_ready(child: &ChildProgress, ctx: CardRenderCtx<'_>) -> bool {
    if ctx.worker_group.compact || child.auto_preview_suppressed {
        return false;
    }
    child
        .started_at
        .is_some_and(|start| ctx.now.saturating_duration_since(start) >= WORKER_PREVIEW_DELAY)
}

/// Wraps expanded result lines using the shared ordinary-detail helper.
fn push_weak(rows: &mut Vec<RenderedLine>, spans: &[Span<'static>], ctx: CardRenderCtx<'_>) {
    let prefix = Span::styled(WEAK_PREFIX, Style::new().fg(ctx.palette.fg_subtle));
    let continuation = Span::styled("      ", Style::new().fg(ctx.palette.fg_subtle));
    rows.extend(mapped_spans(
        spans,
        ctx.width,
        Some(prefix),
        Some(&continuation),
    ));
}

/// Appends one fixed-height worker row, truncating instead of wrapping on narrow screens.
fn push_weak_line(
    rows: &mut Vec<RenderedLine>,
    symbol: Option<(&str, Color)>,
    text: &str,
    muted: bool,
    ctx: CardRenderCtx<'_>,
) {
    let symbol_width = symbol.map_or(0, |(glyph, _)| glyph.width());
    let available = ctx.width.saturating_sub(WEAK_PREFIX.width() + symbol_width);
    let text = truncate_with_ellipsis(text, available);
    let mut spans = vec![Span::styled(
        WEAK_PREFIX,
        Style::new().fg(ctx.palette.fg_subtle),
    )];
    if let Some((glyph, color)) = symbol {
        spans.push(Span::styled(glyph.to_owned(), Style::new().fg(color)));
    }
    let style = if muted {
        ctx.palette.text_muted()
    } else {
        ctx.palette.text_secondary()
    };
    spans.push(Span::styled(text, style));
    rows.push(RenderedLine::from(spans));
}

fn push_activities(
    rows: &mut Vec<RenderedLine>,
    child: &ChildProgress,
    ctx: CardRenderCtx<'_>,
    limit: usize,
) {
    let relevant: Vec<&ChildActivity> = child
        .activities
        .iter()
        .filter(|activity| matches!(activity.phase, ChildPhase::Tool(_) | ChildPhase::WebSearch))
        .collect();
    let skip = relevant.len().saturating_sub(limit);
    for activity in relevant.into_iter().skip(skip) {
        let mut text = activity
            .detail
            .as_ref()
            .map(|detail| detail_label(detail, ctx.language))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| phase_label(&activity.phase, ctx.language));
        if activity.count > 1 {
            let count = activity.count.to_string();
            text = i18n::format(
                ctx.language,
                "timeline-worker-repeat",
                &[("label", &text), ("count", &count)],
            )
            .into_owned();
        }
        let (symbol, color) = match activity.outcome {
            ChildActivityOutcome::Succeeded => ("✓ ", ctx.palette.accent_success),
            ChildActivityOutcome::Failed => ("× ", ctx.palette.accent_error),
            ChildActivityOutcome::Cancelled => ("× ", ctx.palette.fg_subtle),
        };
        push_weak_line(rows, Some((symbol, color)), &text, false, ctx);
    }
}

fn push_current(rows: &mut Vec<RenderedLine>, child: &ChildProgress, ctx: CardRenderCtx<'_>) {
    let mut text = phase_label(&child.phase, ctx.language);
    if let Some(start) = child.phase_started_at {
        let ms =
            u64::try_from(ctx.now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX);
        text.push_str(" · ");
        text.push_str(&format_worker_seconds(ms));
    }
    if child.active_tools.len() > 1 {
        let extra = (child.active_tools.len() - 1).to_string();
        text.push_str(" · ");
        text.push_str(&i18n::format(
            ctx.language,
            "timeline-worker-active-more",
            &[("count", &extra)],
        ));
    }
    push_weak_line(
        rows,
        Some(("› ", ctx.palette.accent_primary)),
        &text,
        false,
        ctx,
    );
}

fn push_terminal(rows: &mut Vec<RenderedLine>, child: &ChildProgress, ctx: CardRenderCtx<'_>) {
    match child.outcome {
        ChildOutcome::Failed => {
            let mut text = i18n::text(ctx.language, "timeline-worker-failed").into_owned();
            if let Some(tool) = last_failed_tool(child) {
                text.push_str(" · ");
                text.push_str(tool);
            }
            push_weak_line(
                rows,
                Some(("× ", ctx.palette.accent_error)),
                &text,
                false,
                ctx,
            );
        }
        ChildOutcome::Cancelled => {
            let text = i18n::text(ctx.language, "timeline-tool-cancelled");
            push_weak_line(
                rows,
                Some(("× ", ctx.palette.fg_subtle)),
                text.as_ref(),
                true,
                ctx,
            );
        }
        ChildOutcome::Running | ChildOutcome::Completed => {}
    }
}

fn last_failed_tool(child: &ChildProgress) -> Option<&str> {
    child.activities.iter().rev().find_map(|activity| {
        if activity.outcome != ChildActivityOutcome::Failed {
            return None;
        }
        match &activity.phase {
            ChildPhase::Tool(name) => Some(name.as_str()),
            _ => None,
        }
    })
}

/// Shows the full delegation task on expanded cards, keeping source line breaks.
pub(super) fn push_task(rows: &mut Vec<RenderedLine>, task: Option<&str>, ctx: CardRenderCtx<'_>) {
    let Some(task) = task.filter(|task| !task.is_empty()) else {
        return;
    };
    let label = i18n::text(ctx.language, "timeline-worker-task");
    let label_prefix = format!("{label}  ");
    let gutter = Span::styled(WEAK_PREFIX, Style::new().fg(ctx.palette.fg_subtle));
    let body_prefix = Span::styled(
        format!("{WEAK_PREFIX}{}", " ".repeat(label_prefix.width())),
        Style::new().fg(ctx.palette.fg_subtle),
    );
    for (index, line) in task.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut spans = Vec::new();
        if index == 0 {
            spans.push(Span::styled(label_prefix.clone(), ctx.palette.text_muted()));
        }
        spans.push(Span::styled(
            visible_controls(line).into_owned(),
            ctx.palette.text_secondary(),
        ));
        let first_prefix = if index == 0 {
            gutter.clone()
        } else {
            body_prefix.clone()
        };
        rows.extend(mapped_spans(
            &spans,
            ctx.width,
            Some(first_prefix),
            Some(&body_prefix),
        ));
    }
}

fn push_result(rows: &mut Vec<RenderedLine>, detail_output: Option<&str>, ctx: CardRenderCtx<'_>) {
    let Some(detail) = detail_output.filter(|detail| !detail.is_empty()) else {
        return;
    };
    for line in detail.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        push_weak(
            rows,
            &[Span::styled(
                visible_controls(line).into_owned(),
                ctx.palette.text_secondary(),
            )],
            ctx,
        );
    }
}

fn push_footer(rows: &mut Vec<RenderedLine>, child: &ChildProgress, ctx: CardRenderCtx<'_>) {
    let mut parts = Vec::new();
    if let Some(step) = child.step_index {
        let step = step.as_u32().to_string();
        parts.push(
            i18n::format(ctx.language, "timeline-worker-step", &[("step", &step)]).into_owned(),
        );
    }
    if child.tool_count > 0 {
        let count = child.tool_count.to_string();
        parts.push(
            i18n::format(ctx.language, "timeline-worker-tools", &[("count", &count)]).into_owned(),
        );
    }
    if let Some(usage) = child.usage {
        let total = usage.input_tokens.saturating_add(usage.output_tokens);
        let tokens = format_token_count(total);
        parts.push(
            i18n::format(
                ctx.language,
                "timeline-worker-tokens",
                &[("tokens", &tokens)],
            )
            .into_owned(),
        );
    }
    if parts.is_empty() {
        return;
    }
    push_weak_line(rows, None, &parts.join(" · "), true, ctx);
}

fn phase_label(phase: &ChildPhase, language: UiLanguage) -> String {
    match phase {
        ChildPhase::Running => i18n::text(language, "timeline-running").into_owned(),
        ChildPhase::Thinking => i18n::text(language, "timeline-thinking").into_owned(),
        ChildPhase::Writing => i18n::text(language, "timeline-delegate-writing").into_owned(),
        ChildPhase::WebSearch => i18n::text(language, "timeline-web-search").into_owned(),
        ChildPhase::Tool(name) => name.clone(),
    }
}

fn detail_label(detail: &ChildActivityDetail, language: UiLanguage) -> String {
    match detail {
        ChildActivityDetail::Files(ops) => ops
            .iter()
            .map(|op| {
                let (key, count) = match op {
                    ChildFileOperation::Read { count } => ("timeline-worker-op-read", *count),
                    ChildFileOperation::Search { count } => ("timeline-worker-op-search", *count),
                    ChildFileOperation::List { count } => ("timeline-worker-op-list", *count),
                    ChildFileOperation::Context { count } => ("timeline-worker-op-context", *count),
                };
                let label = i18n::text(language, key).into_owned();
                if count > 1 {
                    format!("{label} {count}")
                } else {
                    label
                }
            })
            .collect::<Vec<_>>()
            .join(" · "),
        ChildActivityDetail::Edit { count, failed } => {
            let label = i18n::text(language, "timeline-worker-op-edit").into_owned();
            let mut text = if *count > 1 {
                format!("{label} {count}")
            } else {
                label
            };
            if *failed {
                text.push_str(" · ");
                text.push_str(&i18n::text(language, "timeline-tool-failed"));
            }
            text
        }
        ChildActivityDetail::WorkspaceAdded => {
            i18n::text(language, "timeline-worker-op-workspace").into_owned()
        }
        ChildActivityDetail::Page => i18n::text(language, "timeline-worker-op-page").into_owned(),
        ChildActivityDetail::Failed => i18n::text(language, "timeline-tool-failed").into_owned(),
        ChildActivityDetail::Unknown => i18n::text(language, "timeline-tool-unknown").into_owned(),
    }
}

fn format_token_count(total: u64) -> String {
    if total < 1_000 {
        total.to_string()
    } else if total < 1_000_000 {
        format!("{}.{}k", total / 1_000, (total % 1_000) / 100)
    } else {
        format!("{}.{}M", total / 1_000_000, (total % 1_000_000) / 100_000)
    }
}
