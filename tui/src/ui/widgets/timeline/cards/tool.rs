//! Tool call and shell cards.

use crate::ui::widgets::selection::{PathSpan, RenderedLine};
use std::borrow::Cow;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;
use vela_protocol::contracts::tool::{WORKER_TOOL, is_delegate_tool};

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::{
    ChildOutcome, ChildPhase, ChildProgress, ShellCardState, ShellCardStatus, ShellStreamKind,
    TimelineItem, ToolCardStatus,
};
use crate::ui::theme::ThemePalette;

use super::super::super::markdown::{mapped_spans, truncate_with_ellipsis, wrap_code_spans};
use super::diff::visible_controls;
use super::worker::{self, WorkerRender, format_worker_seconds};
use super::{CardRenderCtx, format_duration_1dp, format_duration_2dp};

const DIFF_EXPAND: &str = "▸";
const DIFF_COLLAPSE: &str = "▾";

pub(in crate::ui::widgets::timeline) fn has_tool_disclosure(header: &Line<'_>) -> bool {
    // Every tool header ends with three spans for the disclosure, gap and status.
    header
        .spans
        .iter()
        .rev()
        .nth(2)
        .is_some_and(|span| !span.content.is_empty())
}

pub(super) struct ToolHeader<'a> {
    pub name: &'a str,
    pub status: (Color, String),
    pub duration: Option<String>,
}

impl ToolHeader<'_> {
    /// Columns left for arguments before reserving room for an optional disclosure.
    pub(super) fn summary_width(&self, width: usize) -> usize {
        let duration = self.duration.as_deref().map_or(0, |d| 3 + d.width());
        width.saturating_sub(self.name.width() + self.status.1.width() + duration + 8)
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the tool card header and worker/file/shell/plain dispatch share one duration pass"
)]
pub(super) fn render_tool_card_item(
    item: &TimelineItem,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let TimelineItem::ToolCallCard {
        tool_name,
        args_summary,
        task,
        detail_output,
        status,
        collapsed,
        ..
    } = item
    else {
        return Vec::new();
    };
    let CardRenderCtx {
        width,
        language,
        palette,
        ..
    } = ctx;
    let child = status.child();
    let duration = match status {
        ToolCardStatus::Running { started_at, .. } => started_at.map(|start| {
            let end = child
                .and_then(|progress| progress.finished_at)
                .unwrap_or(ctx.now);
            let ms = end.saturating_duration_since(start).as_millis();
            if child.is_some() {
                format_worker_seconds(u64::try_from(ms).unwrap_or(u64::MAX))
            } else {
                format_duration_1dp(u64::try_from(ms).unwrap_or(u64::MAX))
            }
        }),
        ToolCardStatus::Finished { duration, .. } => duration.map(|elapsed| {
            if child.is_some() {
                format_worker_seconds(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            } else {
                match elapsed.as_millis() {
                    0 => "<1ms".to_owned(),
                    ms @ 1..=9 => format!("{ms}ms"),
                    ms => format_duration_2dp(u64::try_from(ms).unwrap_or(u64::MAX)),
                }
            }
        }),
    };
    let header = ToolHeader {
        name: tool_name,
        status: tool_status(status, tool_name, child, language, palette),
        duration,
    };
    if let Some(child) = child {
        return worker::render(
            WorkerRender {
                header,
                args_summary,
                task: task.as_deref(),
                detail_output: detail_output.as_deref(),
                collapsed: *collapsed,
                child,
            },
            ctx,
        );
    }
    if let Some(report) = item.report() {
        return super::filesystem::render(header, report, *collapsed, ctx);
    }
    let command = item.command();
    let disclosure = command.map_or_else(String::new, |_| {
        disclosure_label(
            *collapsed,
            ctx,
            "timeline-tool-expand",
            "timeline-tool-collapse",
        )
    });
    let mut lines = vec![render_header(header, args_summary, None, disclosure, ctx)];
    if !collapsed && is_delegate_tool(tool_name) {
        worker::push_task(&mut lines, task.as_deref(), ctx);
    }
    if !collapsed && let Some(command) = command {
        append_shell_details(&mut lines, command, detail_output.as_deref(), ctx);
        return lines;
    }
    if !collapsed && let Some(detail) = detail_output {
        let prefix = Span::styled("    │ ", Style::new().fg(palette.fg_subtle));
        for line in detail.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            lines.extend(mapped_spans(
                &[Span::styled(
                    visible_controls(line).into_owned(),
                    palette.text_secondary(),
                )],
                width,
                Some(prefix.clone()),
                Some(&prefix),
            ));
        }
    }
    lines
}

fn running_label<'a>(
    language: UiLanguage,
    tool_name: &str,
    child: Option<&'a ChildProgress>,
) -> Cow<'a, str> {
    let Some(progress) = child else {
        return i18n::text(
            language,
            if is_delegate_tool(tool_name) {
                "timeline-delegate-waiting"
            } else {
                "timeline-running"
            },
        );
    };
    let phase = match &progress.phase {
        ChildPhase::Running => i18n::text(language, "timeline-running"),
        ChildPhase::Thinking => i18n::text(language, "timeline-thinking"),
        ChildPhase::WebSearch => i18n::text(language, "timeline-web-search"),
        ChildPhase::Writing => i18n::text(language, "timeline-delegate-writing"),
        ChildPhase::Tool(name) => Cow::Borrowed(name.as_str()),
    };
    if let Some(idx) = progress.step_index {
        i18n::format(
            language,
            "timeline-delegate-step",
            &[("step", &idx.as_u32().to_string()), ("phase", &phase)],
        )
    } else {
        phase
    }
}

fn tool_status(
    status: &ToolCardStatus,
    tool_name: &str,
    child: Option<&ChildProgress>,
    language: UiLanguage,
    palette: &ThemePalette,
) -> (Color, String) {
    match child.map(|progress| progress.outcome) {
        Some(ChildOutcome::Failed) => (palette.accent_error, safe_error_label(status, language)),
        Some(ChildOutcome::Cancelled) => (
            palette.fg_subtle,
            i18n::text(language, "timeline-tool-cancelled").into_owned(),
        ),
        Some(ChildOutcome::Completed) => match status {
            ToolCardStatus::Finished {
                success: true,
                advisory: Some(_),
                ..
            } => (
                palette.accent_approval,
                i18n::text(language, "timeline-tool-advisory").into_owned(),
            ),
            _ => (
                palette.accent_success,
                i18n::text(language, "timeline-tool-done").into_owned(),
            ),
        },
        Some(ChildOutcome::Running) | None => match status {
            ToolCardStatus::Running { .. } => (
                if tool_name == WORKER_TOOL {
                    palette.accent_approval
                } else {
                    palette.accent_primary
                },
                running_label(language, tool_name, child).into_owned(),
            ),
            ToolCardStatus::Finished {
                success: true,
                advisory: Some(_),
                ..
            } => (
                palette.accent_approval,
                i18n::text(language, "timeline-tool-advisory").into_owned(),
            ),
            ToolCardStatus::Finished { success: true, .. } => (
                palette.accent_success,
                i18n::text(language, "timeline-tool-done").into_owned(),
            ),
            ToolCardStatus::Finished {
                error_code: Some(vela_protocol::ModelErrorCode::ToolCancelled),
                ..
            } => (
                palette.fg_subtle,
                i18n::text(language, "timeline-tool-cancelled").into_owned(),
            ),
            ToolCardStatus::Finished { error_code, .. } => (
                palette.accent_error,
                error_code.map_or_else(
                    || i18n::text(language, "timeline-tool-error").into_owned(),
                    |code| code.to_string(),
                ),
            ),
        },
    }
}

fn safe_error_label(status: &ToolCardStatus, language: UiLanguage) -> String {
    match status {
        ToolCardStatus::Finished {
            error_code: Some(code),
            ..
        } if *code != vela_protocol::ModelErrorCode::ToolCancelled => code.to_string(),
        _ => i18n::text(language, "timeline-tool-error").into_owned(),
    }
}

pub(super) fn render_header(
    header: ToolHeader<'_>,
    args_summary: &str,
    path: Option<PathSpan>,
    disclosure: String,
    CardRenderCtx { width, palette, .. }: CardRenderCtx<'_>,
) -> RenderedLine {
    let summary_width = header.summary_width(width);
    let ToolHeader {
        name: tool_name,
        status: (dot_color, mut suffix),
        duration,
    } = header;
    if let Some(duration) = duration {
        suffix.push_str(if suffix.is_empty() { "" } else { " · " });
        suffix.push_str(&duration);
    }
    let available = width.saturating_sub(6 + disclosure.width());
    let title = truncate_with_ellipsis(tool_name, available);
    let suffix_budget =
        available.saturating_sub(title.width() + 2 * usize::from(!disclosure.is_empty()));
    let suffix = truncate_with_ellipsis(&suffix, suffix_budget);
    let args_summary = if matches!(tool_name, "files" | "edit") {
        visible_controls(args_summary)
    } else {
        Cow::Borrowed(args_summary)
    };
    let disclosure_gap = if disclosure.is_empty() || suffix.is_empty() {
        ""
    } else {
        "  "
    };
    let disclosure_width = disclosure.width() + disclosure_gap.len();
    let arg_budget = summary_width.saturating_sub(disclosure_width);
    let short_args = truncate_with_ellipsis(&args_summary, arg_budget);
    let path = path.and_then(|mut link| {
        let clipped = short_args != *args_summary;
        let shown = if clipped {
            short_args.strip_suffix('…').unwrap_or(&short_args)
        } else {
            &short_args
        };
        if link.bytes.start >= shown.len() {
            return None;
        }
        let offset = title.len() + 2;
        let end = if link.bytes.end > shown.len() {
            short_args.len()
        } else {
            link.bytes.end
        };
        link.bytes = offset + link.bytes.start..offset + end;
        Some(link)
    });
    let title_color = if tool_name == WORKER_TOOL {
        palette.accent_approval
    } else if is_delegate_tool(tool_name) {
        palette.accent_primary
    } else {
        palette.fg_primary
    };
    let mut used_w = 4 + title.width() + suffix.width() + disclosure_width;
    let mut header_spans = vec![
        Span::styled("  ● ", Style::new().fg(dot_color)),
        Span::styled(
            title,
            Style::new().fg(title_color).add_modifier(Modifier::BOLD),
        ),
    ];
    if !short_args.is_empty() {
        header_spans.push(Span::raw("  "));
        used_w += 2 + short_args.width();
        header_spans.push(Span::styled(short_args, palette.text_secondary()));
    }
    header_spans.extend([
        Span::raw(" ".repeat(width.saturating_sub(used_w))),
        Span::styled(disclosure, Style::new().fg(palette.accent_primary)),
        Span::raw(disclosure_gap),
        Span::styled(suffix, Style::new().fg(palette.fg_subtle)),
    ]);
    let text = header_spans[1..header_spans.len() - 4]
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    let mut row = RenderedLine::from(header_spans).content(4, text);
    row.links.extend(path);
    row
}

fn append_shell_details(
    rows: &mut Vec<RenderedLine>,
    command: &str,
    output: Option<&str>,
    ctx: CardRenderCtx<'_>,
) {
    let label = |key| {
        RenderedLine::from(vec![
            Span::raw("    "),
            Span::styled(i18n::text(ctx.language, key), ctx.palette.text_muted()),
        ])
    };
    rows.push(label("timeline-tool-command"));
    let prefix = Span::raw("      ");
    for line in command.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        rows.extend(wrap_code_spans(
            &[Span::styled(
                visible_controls(line),
                ctx.palette.text_primary(),
            )],
            ctx.width,
            Some(prefix.clone()),
            Some(&prefix),
            usize::MAX,
        ));
    }
    if let Some(output) = output.filter(|output| !output.is_empty()) {
        rows.push(label("timeline-tool-output"));
        rows.extend(mapped_spans(
            &[Span::styled(
                output.to_owned(),
                ctx.palette.text_secondary(),
            )],
            ctx.width,
            Some(prefix.clone()),
            Some(&prefix),
        ));
    }
}

pub(super) fn disclosure_label(
    collapsed: bool,
    ctx: CardRenderCtx<'_>,
    expand: &'static str,
    collapse: &'static str,
) -> String {
    let (marker, key) = if collapsed {
        (DIFF_EXPAND, expand)
    } else {
        (DIFF_COLLAPSE, collapse)
    };
    if ctx.width >= 42 {
        format!("{marker} {}", i18n::text(ctx.language, key))
    } else {
        marker.to_owned()
    }
}

pub(super) fn render_shell_card(
    card: &ShellCardState,
    width: usize,
    collapse_limit: usize,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Vec<RenderedLine> {
    let (badge, color) = shell_status_badge(&card.status, language, palette);
    let cmd_budget = width.saturating_sub(badge.width() + 6);
    let cmd = truncate_with_ellipsis(&card.command, cmd_budget);
    let used_w = 4 + cmd.width() + badge.width();
    let gap = width.saturating_sub(used_w).max(2);
    let mut lines = vec![
        RenderedLine::from(vec![
            Span::styled(
                "  ! ",
                Style::new()
                    .fg(palette.accent_shell)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(cmd.clone(), palette.text_primary()),
            Span::raw(" ".repeat(gap)),
            Span::styled(badge, Style::new().fg(color)),
        ])
        .content(4, cmd),
    ];

    if card.collapsed || (card.lines.is_empty() && card.pending_line.is_none()) {
        return lines;
    }

    let limit = collapse_limit.max(2);
    let total = card.lines.len() + usize::from(card.pending_line.is_some());
    let skip = total.saturating_sub(limit);
    if skip > 0 || card.evicted_lines > 0 {
        let omitted = skip + card.evicted_lines;
        lines.push(RenderedLine::from(Span::styled(
            format!(
                "    {}",
                i18n::format(
                    language,
                    "timeline-shell-omitted",
                    &[("count", &omitted.to_string())]
                )
            ),
            palette.text_muted(),
        )));
    }
    for out_line in card.lines.iter().chain(card.pending_line.iter()).skip(skip) {
        let style = match out_line.stream {
            ShellStreamKind::Stdout => palette.text_secondary(),
            ShellStreamKind::Stderr => Style::new().fg(palette.accent_error),
        };
        let prefix = Span::styled("    │ ", Style::new().fg(palette.fg_subtle));
        lines.extend(wrap_code_spans(
            &[Span::styled(out_line.text.as_str(), style)],
            width,
            Some(prefix.clone()),
            Some(&prefix),
            usize::MAX,
        ));
    }
    lines
}

fn shell_status_badge(
    status: &ShellCardStatus,
    language: UiLanguage,
    palette: &ThemePalette,
) -> (Cow<'static, str>, Color) {
    match status {
        ShellCardStatus::Running { .. } => (
            i18n::text(language, "timeline-running"),
            palette.accent_shell,
        ),
        ShellCardStatus::Exited {
            exit_code,
            duration_ms,
        } => {
            let code = exit_code.map_or_else(
                || i18n::text(language, "timeline-shell-signal"),
                |c| Cow::Owned(c.to_string()),
            );
            let c_color = if *exit_code == Some(0) {
                palette.accent_success
            } else {
                palette.accent_error
            };
            (
                i18n::format(
                    language,
                    "timeline-shell-exit",
                    &[
                        ("code", &code),
                        ("duration", &format_duration_2dp(*duration_ms)),
                    ],
                ),
                c_color,
            )
        }
        ShellCardStatus::Cancelled { duration_ms } => (
            i18n::format(
                language,
                "timeline-shell-cancelled",
                &[("duration", &format_duration_2dp(*duration_ms))],
            ),
            palette.fg_muted,
        ),
        ShellCardStatus::SpawnFailed { error } => (
            i18n::format(language, "timeline-shell-failed", &[("error", error)]),
            palette.accent_error,
        ),
    }
}
