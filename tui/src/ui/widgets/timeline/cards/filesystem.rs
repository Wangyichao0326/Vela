//! Filesystem summaries and inline operation details. Never parse model text.

use super::CardRenderCtx;
use super::diff::{render_diff, visible_controls};
use super::tool::{ToolHeader, disclosure_label, render_header};
use crate::contracts::selection::PathLink;
use crate::i18n;
use crate::ui::widgets::markdown::mapped_spans;
use crate::ui::widgets::selection::{PathSpan, RenderedLine, attach_links};
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use std::borrow::Cow;
use std::fmt::Write as _;
use unicode_width::UnicodeWidthStr;
use vela_protocol::{
    CommitState, EditKind, EditResult, FileChange, FilesystemReport, FilesystemResult,
    FilesystemStats, FilesystemStatus,
};

fn label(ctx: CardRenderCtx<'_>, key: &'static str) -> Cow<'static, str> {
    i18n::text(ctx.language, key)
}

pub(super) fn render(
    mut header: ToolHeader<'_>,
    report: &FilesystemReport,
    collapsed: bool,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let mut disclosure = String::new();
    let mut details = false;
    let summary = match report {
        FilesystemReport::WorkspaceAdded => "workspace root added".into(),
        FilesystemReport::Failed => String::new(),
        FilesystemReport::Unknown => {
            header.status = (
                ctx.palette.accent_approval,
                label(ctx, "timeline-tool-unknown").into_owned(),
            );
            label(ctx, "timeline-tool-verify").into_owned()
        }
        FilesystemReport::Resume {
            shell,
            bytes,
            truncated,
        } => {
            let source = if *shell { "shell" } else { "files" };
            let mut info = format!("resume {source} · {bytes} B");
            if *truncated {
                let _ = write!(info, " · {}", label(ctx, "timeline-tool-continued"));
            }
            info
        }
        FilesystemReport::Operations { ops } => {
            details = ops.len() > 1;
            filesystem_summary(&mut rows, ops, &mut header, collapsed, ctx)
        }
        FilesystemReport::Edit {
            ops,
            files,
            failed_at,
        } => {
            details = ops.len() > 1;
            if ops.len() == 1
                && let Some(diff) = files.first().and_then(|f| f.diff.as_deref())
            {
                let (preview, more) = render_diff(diff, ctx.width, collapsed, ctx.palette);
                rows = preview;
                if more {
                    disclosure = disclosure_label(
                        collapsed,
                        ctx,
                        "timeline-diff-expand",
                        "timeline-diff-collapse",
                    );
                }
            }
            if details && !collapsed {
                append_edits(&mut rows, ops, files, *failed_at, ctx);
            }
            edit_summary(ops, files, &mut header.status, ctx)
        }
    };
    if details {
        disclosure = disclosure_label(
            collapsed,
            ctx,
            "timeline-tool-expand",
            "timeline-tool-collapse",
        );
    }
    let path = match report {
        FilesystemReport::Operations { ops } if ops.len() == 1 => ops[0].path.as_deref(),
        FilesystemReport::Edit { ops, .. } if ops.len() == 1 => Some(ops[0].path.as_str()),
        _ => None,
    };
    let link = operation_link(&summary, path);
    rows.insert(0, render_header(header, &summary, link, disclosure, ctx));
    rows
}

/// The renderer writes "<operation> <literal path>" before the stats.
/// Only the structured report supplies the target, never the summary text.
fn operation_link(text: &str, path: Option<&str>) -> Option<PathSpan> {
    let path = path?;
    let start = text.find(' ')? + 1;
    if !text[start..].starts_with(path) {
        return None;
    }
    Some(PathSpan {
        bytes: start..start + path.len(),
        target: PathLink::Exact(crate::path_link::literal(path)?),
    })
}

fn operation_rows(
    index: usize,
    text: &str,
    path: Option<&str>,
    color: Color,
    ctx: CardRenderCtx<'_>,
) -> Vec<RenderedLine> {
    let prefix = Span::styled(format!("    {:>2}  ", index + 1), Style::new().fg(color));
    let continuation = Span::raw("        ");
    let mut wrapped = mapped_spans(
        &[Span::styled(
            visible_controls(text).into_owned(),
            ctx.palette.text_secondary(),
        )],
        ctx.width,
        Some(prefix),
        Some(&continuation),
    );
    attach_links(&mut wrapped, operation_link(text, path).as_slice());
    wrapped
}

fn op_name(stats: &FilesystemStats) -> &'static str {
    match stats {
        FilesystemStats::List { .. } => "list",
        FilesystemStats::Read { .. } => "read",
        FilesystemStats::Search { .. } => "search",
        FilesystemStats::Context { .. } => "context",
    }
}

fn search_preview(op: &FilesystemResult) -> Option<&str> {
    match &op.stats {
        FilesystemStats::Search { preview, .. } => preview.as_deref(),
        _ => None,
    }
}

fn filesystem(op: &FilesystemResult, preview: Option<&str>, ctx: CardRenderCtx<'_>) -> String {
    let mut info = op_name(&op.stats).to_owned();
    if let Some(path) = &op.path {
        let _ = write!(info, " {path}");
    }
    if let Some(preview) = preview {
        let _ = write!(info, " · {preview}");
    }
    if let FilesystemStats::Context { search, .. } = op.stats {
        let _ = write!(info, " #{}", search + 1);
    }
    match op.status {
        FilesystemStatus::Ok | FilesystemStatus::Incomplete => match op.stats {
            FilesystemStats::List { entries } => {
                let _ = write!(info, " · {entries} {}", label(ctx, "timeline-tool-entries"));
            }
            FilesystemStats::Search { files, hits, .. } => {
                if let Some(n) = hits {
                    let _ = write!(info, " · {n} {}", label(ctx, "timeline-tool-hits"));
                }
                let _ = write!(info, " · {files} {}", label(ctx, "timeline-tool-files"));
            }
            FilesystemStats::Read { lines } | FilesystemStats::Context { lines, .. } => {
                let _ = write!(info, " · {lines} {}", label(ctx, "timeline-tool-lines"));
            }
        },
        _ => {}
    }
    let key = match op.status {
        FilesystemStatus::Ok => None,
        FilesystemStatus::Incomplete => Some("timeline-tool-incomplete"),
        FilesystemStatus::Skipped => Some("timeline-tool-skipped"),
        FilesystemStatus::NonText => Some("timeline-tool-binary"),
        FilesystemStatus::Unavailable => Some("timeline-tool-unavailable"),
    };
    if let Some(key) = key {
        let _ = write!(info, " · {}", label(ctx, key));
    }
    if op.continued {
        let _ = write!(info, " · {}", label(ctx, "timeline-tool-continued"));
    }
    if op.capture_limit {
        let _ = write!(info, " · {}", label(ctx, "timeline-tool-limit"));
    }
    if let Some(n) = op.next_start_line {
        let _ = write!(info, " · {} {n}", label(ctx, "timeline-tool-next"));
    }
    info
}

fn edit(op: &EditResult, file: Option<&FileChange>, ctx: CardRenderCtx<'_>) -> String {
    let mode = match op.op {
        EditKind::Create => "create",
        EditKind::Overwrite => "overwrite",
        EditKind::Sequence => "sequence",
        EditKind::Anchor => "anchor",
    };
    let mut info = format!("{mode} {}", op.path);
    if let Some(file) = file {
        if file.diff.as_deref() == Some("") && op.op != EditKind::Create {
            let _ = write!(info, " · {}", label(ctx, "timeline-diff-empty"));
        }
        if let Some(lines) = file.lines {
            let _ = write!(info, " · +{} −{}", lines.added, lines.removed);
        }
        let _ = write!(info, " · {} B", file.bytes);
        if file.truncated {
            let _ = write!(info, " · {}", label(ctx, "timeline-tool-preview"));
        }
    } else {
        let key = match op.status {
            CommitState::Committed => "timeline-tool-committed",
            CommitState::Unknown => "timeline-tool-verify",
            CommitState::Uncommitted => "timeline-tool-uncommitted",
        };
        let _ = write!(info, " · {}", label(ctx, key));
    }
    info
}

fn append_edits(
    rows: &mut Vec<RenderedLine>,
    ops: &[EditResult],
    files: &[FileChange],
    failed_at: Option<usize>,
    ctx: CardRenderCtx<'_>,
) {
    for (i, op) in ops.iter().enumerate() {
        let file = files.iter().find(|f| f.first_op == i);
        let mut info = edit(op, file, ctx);
        let color = match op.status {
            CommitState::Committed => ctx.palette.accent_success,
            CommitState::Unknown => ctx.palette.accent_approval,
            CommitState::Uncommitted => ctx.palette.accent_error,
        };
        if Some(i) == failed_at {
            let _ = write!(info, " · {}", label(ctx, "timeline-tool-failed"));
        }
        if op.status == CommitState::Unknown {
            let _ = write!(info, " · {}", label(ctx, "timeline-tool-unknown"));
        }
        rows.extend(operation_rows(i, &info, Some(&op.path), color, ctx));
        if let Some(diff) = file.and_then(|f| f.diff.as_deref()) {
            rows.extend(render_diff(diff, ctx.width, false, ctx.palette).0);
        }
    }
}
fn filesystem_summary(
    rows: &mut Vec<RenderedLine>,
    ops: &[FilesystemResult],
    header: &mut ToolHeader<'_>,
    collapsed: bool,
    ctx: CardRenderCtx<'_>,
) -> String {
    let done = ops
        .iter()
        .filter(|op| op.status == FilesystemStatus::Ok)
        .count();
    let limited = ops.iter().any(|op| op.capture_limit || op.continued);
    if done < ops.len()
        && (done > 0
            || ops
                .iter()
                .any(|op| op.status == FilesystemStatus::Incomplete))
        || limited
    {
        header.status = (
            ctx.palette.accent_approval,
            label(ctx, "timeline-tool-partial").into_owned(),
        );
    }

    if ops.len() > 1 && !collapsed {
        for (i, op) in ops.iter().enumerate() {
            let color = match op.status {
                FilesystemStatus::Ok if !op.continued && !op.capture_limit => {
                    ctx.palette.accent_success
                }
                FilesystemStatus::Unavailable | FilesystemStatus::NonText => {
                    ctx.palette.accent_error
                }
                _ => ctx.palette.accent_approval,
            };
            rows.extend(operation_rows(
                i,
                &filesystem(op, search_preview(op), ctx),
                op.path.as_deref(),
                color,
                ctx,
            ));
        }
    }
    if let [op] = ops {
        let preview = search_preview(op);
        let summary = filesystem(op, preview, ctx);
        // Single searches have no disclosure. Keep the query visible even with a long path.
        if let Some(preview) = preview
            && summary.width() > header.summary_width(ctx.width)
        {
            let indent = Span::raw("    ");
            rows.extend(mapped_spans(
                &[Span::styled(
                    preview.to_owned(),
                    ctx.palette.text_secondary(),
                )],
                ctx.width,
                Some(indent.clone()),
                Some(&indent),
            ));
            return filesystem(op, None, ctx);
        }
        summary
    } else {
        let mut summary = format!("{done}/{} {}", ops.len(), label(ctx, "timeline-tool-ops"));
        for kind in ["search", "list", "read", "context"] {
            let count = ops.iter().filter(|o| op_name(&o.stats) == kind).count();
            if count > 0 {
                let _ = write!(summary, " · {kind} ×{count}");
            }
            if kind == "search" && collapsed {
                for preview in ops.iter().filter_map(search_preview) {
                    let _ = write!(summary, " {preview}");
                }
            }
        }
        summary
    }
}
fn edit_summary(
    ops: &[EditResult],
    files: &[FileChange],
    status: &mut (Color, String),
    ctx: CardRenderCtx<'_>,
) -> String {
    let committed = ops
        .iter()
        .filter(|o| o.status == CommitState::Committed)
        .count();
    let unknown = ops
        .iter()
        .filter(|o| o.status == CommitState::Unknown)
        .count();
    if unknown > 0 || (committed > 0 && committed < ops.len()) {
        *status = (
            ctx.palette.accent_approval,
            label(
                ctx,
                if unknown > 0 {
                    "timeline-tool-unknown"
                } else {
                    "timeline-tool-partial"
                },
            )
            .into_owned(),
        );
    }
    if let [op] = ops {
        edit(op, files.first(), ctx)
    } else {
        let mut summary = format!(
            "{committed}/{} {} · {} {}",
            ops.len(),
            label(ctx, "timeline-tool-committed"),
            files.len(),
            label(ctx, "timeline-tool-files")
        );
        if unknown > 0 {
            let _ = write!(
                summary,
                " · {unknown} {}",
                label(ctx, "timeline-tool-unknown")
            );
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::super::WorkerGroup;
    use super::*;
    use crate::config::UiLanguage;
    use crate::ui::theme::ThemePalette;

    #[test]
    fn partial_edit_displays_each_confirmed_file_once_and_marks_unknown_writes() {
        let palette = ThemePalette::default();
        let ctx = CardRenderCtx {
            now: std::time::Instant::now(),
            width: 90,
            language: UiLanguage::English,
            shell_limit: 6,
            palette: &palette,
            has_gutter: true,
            worker_group: WorkerGroup::default(),
        };
        let change = |first_op, text: &str| FileChange {
            first_op,
            bytes: 7,
            lines: None,
            truncated: false,
            diff: Some(format!("@@ -0,0 +1 @@\n+{text}\n")),
        };
        let report = FilesystemReport::Edit {
            ops: [
                ("a", CommitState::Committed),
                ("b", CommitState::Committed),
                ("a", CommitState::Committed),
                ("c", CommitState::Unknown),
                ("d", CommitState::Uncommitted),
            ]
            .into_iter()
            .map(|(path, status)| EditResult {
                path: path.into(),
                status,
                op: EditKind::Anchor,
            })
            .collect(),
            files: vec![change(0, "first"), change(1, "second")],
            failed_at: Some(3),
        };
        let card = |collapsed| {
            render(
                ToolHeader {
                    name: "edit",
                    status: (palette.accent_error, String::new()),
                    duration: Some("1.25s".to_owned()),
                },
                &report,
                collapsed,
                ctx,
            )
            .into_iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join("\n")
        };
        let summary = card(true);
        assert!(
            summary.contains("3/5 committed")
                && summary.contains("unknown")
                && !summary.contains("first")
        );
        let details = card(false);
        assert_eq!(details.matches("+ first").count(), 1);
        assert_eq!(details.matches("+ second").count(), 1);
        assert!(details.contains("Inspect before retry") && details.contains("not committed"));
        assert!(details.contains("unknown · 1.25s"));
    }
}
