//! Compact web activity shared by live generation and session history.

use ratatui::style::Style;
use ratatui::text::Span;
use std::fmt::Write as _;
use vela_protocol::{WebCitation, WebSearchAction, WebSearchCall, WebSearchStatus};

use super::{CardRenderCtx, RenderedLine, i18n, mapped_spans};
use crate::ui::widgets::markdown::truncate_with_ellipsis;

const PREVIEW: usize = 3;

pub(super) fn render(
    calls: &[WebSearchCall],
    collapsed: Option<bool>,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let mut lines = Vec::new();
    let hidden = if collapsed == Some(false) {
        0
    } else {
        calls.len().saturating_sub(PREVIEW)
    };
    if hidden > 0 {
        let label = i18n::format(
            ctx.language,
            "timeline-web-more",
            &[("count", &hidden.to_string())],
        );
        lines.push(RenderedLine::from(Span::styled(
            format!("    … {label}"),
            ctx.palette.text_muted(),
        )));
    }
    for (index, call) in calls[hidden..].iter().enumerate() {
        let (label, target) = match &call.action {
            WebSearchAction::Search(queries) => ("timeline-web-search", queries.join(" · ")),
            WebSearchAction::OpenPage(url) => ("timeline-web-open", url.clone()),
            WebSearchAction::FindInPage { url, pattern } => {
                ("timeline-web-find", format!("{pattern} · {url}"))
            }
        };
        let (status, color) = match call.status {
            WebSearchStatus::Running => ("timeline-web-running", ctx.palette.accent_primary),
            WebSearchStatus::Completed => ("timeline-web-done", ctx.palette.accent_success),
            WebSearchStatus::Failed => ("timeline-web-failed", ctx.palette.accent_error),
            WebSearchStatus::Incomplete => ("timeline-web-incomplete", ctx.palette.fg_muted),
        };
        let marker = match (index, collapsed) {
            (0, Some(true)) => "▸",
            (0, Some(false)) => "▾",
            _ => "●",
        };
        let prefix = Span::styled(format!("  {marker} "), Style::new().fg(color));
        let label = i18n::text(ctx.language, label);
        let status = i18n::text(ctx.language, status);
        let title = Span::styled(
            format!("{label} · {status}  "),
            ctx.palette.text_secondary(),
        );
        let target = target.replace(char::is_control, " ");
        if collapsed == Some(false) {
            let indent = Span::raw("    ");
            lines.extend(mapped_spans(
                &[title, Span::styled(target, ctx.palette.text_muted())],
                ctx.width,
                Some(prefix),
                Some(&indent),
            ));
        } else {
            let room = ctx.width.saturating_sub(prefix.width() + title.width());
            let text = truncate_with_ellipsis(&target, room);
            lines.push(RenderedLine::from(vec![
                prefix,
                title,
                Span::styled(text, ctx.palette.text_muted()),
            ]));
        }
    }
    lines
}

/// Insert display-only reference numbers at valid UTF-8 boundaries.
pub(super) fn annotate<'a>(text: &'a str, citations: &[WebCitation]) -> std::borrow::Cow<'a, str> {
    let mut markers = Vec::new();
    for (index, source) in citations.iter().enumerate() {
        for span in &source.spans {
            if !span.is_empty() && text.get(span.clone()).is_some() {
                markers.push((span.end, index + 1));
            }
        }
    }
    if markers.is_empty() {
        return text.into();
    }
    markers.sort_unstable();
    markers.dedup();
    let mut answer = String::with_capacity(text.len());
    let mut start = 0;
    for (end, number) in markers {
        answer.push_str(&text[start..end]);
        let _ = write!(answer, "〔{number}〕");
        start = end;
    }
    answer.push_str(&text[start..]);
    answer.into()
}

pub(super) fn sources(
    citations: &[WebCitation],
    width: usize,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    if citations.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        RenderedLine::default(),
        RenderedLine::from(Span::styled(
            i18n::text(ctx.language, "timeline-web-sources"),
            ctx.palette.text_secondary(),
        )),
    ];
    for (index, source) in citations.iter().enumerate() {
        let mut spans = Vec::new();
        if let Some(title) = &source.title {
            spans.push(Span::styled(
                format!("{}  ", title.replace(char::is_control, " ")),
                ctx.palette.text_secondary(),
            ));
        }
        spans.push(Span::styled(
            source.url.replace(char::is_control, " "),
            ctx.palette.text_muted(),
        ));
        let prefix = Span::styled(format!("〔{}〕 ", index + 1), ctx.palette.text_muted());
        let indent = Span::raw(" ".repeat(prefix.width()));
        lines.extend(mapped_spans(&spans, width, Some(prefix), Some(&indent)));
    }
    lines
}
