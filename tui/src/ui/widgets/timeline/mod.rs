//! Main timeline renderer with `RenderCache` reuse and viewport clipping.

mod cards;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::contracts::selection::{BlockId, TextBlock, TextMap, TextRow};
use crate::ui::widgets::selection::RenderedLine;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::config::{PathLinkModifier, ReadingAlignment, UiConfig};
use crate::contracts::{HitTarget, RectArea, ScrollExtents};
use crate::state::store::{AppStore, ConfigSlice, SessionState, TimelineItem, ToolCardStatus};
use crate::ui::runtime::{ItemFingerprint, RenderCache};
use crate::ui::theme::ThemePalette;
use vela_protocol::StepIndex;
use vela_protocol::contracts::tool::is_delegate_tool;

use super::{paint_line, rect_to_area};
use cards::{
    CardRenderCtx, SPEAKER_GUTTER_MIN_WIDTH, WorkerGroup, WorkerGroupSummary, assistant_label,
    has_tool_disclosure, item_gutter_label, render_item_lines, render_live_stream,
};

/// Per-frame layout metadata for one archived block (never owns rendered lines).
struct BlockMeta<'a> {
    item: &'a TimelineItem,
    fingerprint: ItemFingerprint,
    line_count: usize,
    show_assistant_label: bool,
    allow_relative: bool,
    worker_group: WorkerGroup,
}

/// Computes the horizontal reading column rectangle inside `area` for timeline prose.
#[must_use]
pub(crate) fn timeline_reading_column(area: Rect, ui_cfg: &UiConfig) -> Rect {
    let side_pad = if area.width >= 24 { 2_u16 } else { 1_u16 };
    let max_usable = area
        .width
        .saturating_sub(side_pad.saturating_mul(2))
        .max(16_u16.min(area.width));
    let reading_w = ui_cfg
        .max_reading_width
        .clamp(40, 120)
        .min(max_usable)
        .min(area.width);
    let left_margin = match ui_cfg.reading_alignment {
        ReadingAlignment::Left => side_pad.min(area.width.saturating_sub(reading_w)),
        ReadingAlignment::Center => area.width.saturating_sub(reading_w) / 2,
    };
    let paint_x = area.x.saturating_add(left_margin);
    let paint_w = reading_w.min(area.right().saturating_sub(paint_x));
    Rect::new(paint_x, area.y, paint_w, area.height)
}

/// Per-frame vertical/horizontal viewport window used to clip and paint blocks.
#[derive(Clone, Copy)]
struct Viewport {
    /// Full timeline area, including the speaker gutter.
    area: Rect,
    /// Reading column where cards and prose are painted.
    column: Rect,
    /// First visible absolute line index.
    start_line: usize,
    /// One past the last visible absolute line index.
    end_line: usize,
}

/// Visible sub-range of one block, in block-local line indices.
#[derive(Clone, Copy)]
struct VisibleSpan {
    from: usize,
    to: usize,
    first_row: usize,
    allow_relative: bool,
}

impl Viewport {
    /// Resolves the visible slice of a block starting at absolute `cursor_line`.
    fn span(self, cursor_line: usize, line_count: usize, allow_relative: bool) -> VisibleSpan {
        let from = self.start_line.saturating_sub(cursor_line);
        let to = (self.end_line - cursor_line).min(line_count);
        let first_row = (cursor_line + from).saturating_sub(self.start_line);
        VisibleSpan {
            from,
            to,
            first_row,
            allow_relative,
        }
    }

    fn terminal_row(self, row: usize) -> u16 {
        self.area.y.saturating_add(u16::try_from(row).unwrap_or(0))
    }

    fn card_hit(
        self,
        meta: &BlockMeta<'_>,
        lines: &[RenderedLine],
        span: VisibleSpan,
        has_gutter: bool,
    ) -> Option<(RectArea, HitTarget)> {
        let id = meta.item.id();
        let is_diff = matches!(
            meta.item.report(),
            Some(vela_protocol::FilesystemReport::Edit { .. })
        );
        if meta.item.command().is_some()
            || meta.item.report().is_some()
            || matches!(
                meta.item,
                TimelineItem::ToolCallCard { status, .. } if status.child().is_some()
            )
        {
            let summary_offset = usize::from(meta.worker_group.summary.is_some());
            let header = summary_offset
                + if meta.show_assistant_label && !has_gutter {
                    2
                } else {
                    0
                };
            let from = span.from.max(header);
            let to = span.to.min(meta.line_count.saturating_sub(1));
            return (from < to
                && lines
                    .get(header)
                    .is_some_and(|row| has_tool_disclosure(row)))
            .then(|| {
                let y = self.terminal_row(span.first_row + from - span.from);
                let height = u16::try_from(to - from).unwrap_or(1);
                let row = u16::try_from(span.first_row).unwrap_or(0);
                let target = if is_diff {
                    HitTarget::TimelineDiff(id, row)
                } else {
                    HitTarget::TimelineToolDetails(id, row)
                };
                (
                    rect_to_area(Rect::new(self.column.x, y, self.column.width, height)),
                    target,
                )
            });
        }
        matches!(
            meta.item,
            TimelineItem::ThinkingBlock { .. }
                | TimelineItem::WebSearch { .. }
                | TimelineItem::ToolCallCard { .. }
                | TimelineItem::ShellCard { .. }
        )
        .then(|| {
            let y = self.terminal_row(span.first_row);
            let height = u16::try_from(span.to - span.from).unwrap_or(1);
            (
                rect_to_area(Rect::new(self.area.x, y, self.area.width, height)),
                HitTarget::TimelineCard(id),
            )
        })
    }
}

pub(crate) struct TimelineSurface<'a> {
    pub area: Rect,
    pub buf: &'a mut Buffer,
    pub text: &'a mut TextMap,
}

struct Painter<'a> {
    viewport: Viewport,
    buf: &'a mut Buffer,
    text: &'a mut TextMap,
    copy_label: Span<'static>,
    path_style: Option<Style>,
}

impl Painter<'_> {
    fn paint_links(&mut self, row: &TextRow, line: &RenderedLine, allow_relative: bool) {
        let Some(style) = self.path_style else { return };
        for link in &line.links {
            if !allow_relative && link.target.path().is_relative() {
                continue;
            }
            let start = row.bytes.start + link.bytes.start;
            let end = row.bytes.start + link.bytes.end;
            let from = row.cells.partition_point(|c| c.bytes.end <= start);
            let to = row.cells.partition_point(|c| c.bytes.start < end);
            if from >= to {
                continue;
            }
            let x = row.cells[from].columns.start;
            let width = row.cells[to - 1].columns.end - x;
            let area = Rect::new(x, row.y, width, 1);
            self.buf.set_style(area, style);
            self.text
                .paths
                .push((rect_to_area(area), link.target.clone()));
        }
    }

    /// Paints the visible lines and gutter tags of one block.
    fn paint(
        &mut self,
        lines: &[RenderedLine],
        span: VisibleSpan,
        block_at: impl Fn(usize) -> (BlockId, usize),
        gutter_labels: impl IntoIterator<Item = (usize, Span<'static>)>,
    ) {
        let Some(slice) = lines.get(span.from..span.to) else {
            return;
        };
        for (row, label) in gutter_labels {
            if !(span.from..span.to).contains(&row) {
                continue;
            }
            let label_w = u16::try_from(label.width()).unwrap_or(0);
            if label_w > 0 && self.viewport.column.x.saturating_sub(self.viewport.area.x) >= label_w
            {
                let y = self.viewport.terminal_row(span.first_row + row - span.from);
                paint_line(
                    self.buf,
                    self.viewport.column.x - label_w,
                    y,
                    label_w,
                    &Line::from(label),
                );
            }
        }
        for (offset, line) in slice.iter().enumerate() {
            let y = self.viewport.terminal_row(span.first_row + offset);
            paint_line(
                self.buf,
                self.viewport.column.x,
                y,
                self.viewport.column.width,
                line,
            );
            let prefix = u16::try_from(line.prefix).unwrap_or(u16::MAX);
            if let Some(bytes) = &line.bytes {
                let block = block_at(span.from + offset);
                let source = TextBlock {
                    id: block.0,
                    order: block.1,
                    text: line.text.clone(),
                };
                let row = source.row(
                    RectArea::new(
                        self.viewport.column.x.saturating_add(prefix),
                        y,
                        self.viewport.column.width.saturating_sub(prefix),
                        1,
                    ),
                    bytes.clone(),
                    line.column,
                    None,
                );
                self.paint_links(&row, line, span.allow_relative);
                self.text.rows.push(row);
            }
            if let Some(code) = line.code.as_ref().filter(|code| !code.is_empty()) {
                let width = u16::try_from(self.copy_label.width()).unwrap_or(u16::MAX);
                let tail = line.spans.last().map_or(0, Span::width);
                if tail >= usize::from(width) + 2 {
                    let x = self.viewport.column.right().saturating_sub(width + 2);
                    paint_line(self.buf, x, y, width, &Line::from(self.copy_label.clone()));
                    self.text
                        .buttons
                        .push((RectArea::new(x, y, width, 1), code.clone()));
                }
            }
        }
    }
}
/// Renders visible timeline items and the live stream tail.
///
/// Returns the visible card hitboxes and timeline scroll limits for the frame.
#[allow(
    clippy::too_many_lines,
    reason = "the render loop and hit-box collection share one set of cursor locals; extracting a function would mean passing a dozen of them"
)]
pub(crate) fn render_timeline(
    surface: TimelineSurface<'_>,
    store: &AppStore,
    cache: &mut RenderCache,
    palette: &ThemePalette,
    now: Instant,
) -> (Vec<(RectArea, HitTarget)>, ScrollExtents) {
    let TimelineSurface { buf, area, text } = surface;
    let mut hits = Vec::new();
    let mut extents = ScrollExtents {
        timeline: Some(0),
        ..ScrollExtents::default()
    };
    if area.width < 8 || area.height == 0 {
        return (hits, extents);
    }

    let Some(ws) = store.sessions.active_session_state() else {
        return (hits, extents);
    };

    let col = timeline_reading_column(area, &store.config.tui_config.ui);
    let ui_cfg = &store.config.tui_config.ui;
    let language = store.config.language();
    let has_gutter = col.x.saturating_sub(area.x) >= SPEAKER_GUTTER_MIN_WIDTH;
    let width = col.width;
    let render_ctx = CardRenderCtx {
        now,
        width: usize::from(width),
        shell_limit: usize::from(ui_cfg.shell_card_collapse_lines),
        language,
        palette,
        has_gutter,
        worker_group: WorkerGroup::default(),
    };
    cache.begin_frame(width);
    // Metadata pass: validates cache entries and records line counts only, so off-screen
    // items never pay for line clones or markdown rebuilds.
    let (metas, stream_starts_run, stream_single_root) =
        layout_archived_blocks(ws, &store.config, width, render_ctx, cache);
    let (live_lines, live_gutter_rows, answer_start) = ws
        .stream
        .as_ref()
        .map_or_default(|stream| render_live_stream(stream, render_ctx, stream_starts_run));

    let archived_lines: usize = metas.iter().map(|meta| meta.line_count).sum();
    let total_lines = archived_lines.saturating_add(live_lines.len());
    if total_lines == 0 {
        // Nothing to paint, but the frame must still be closed so previously cached entries
        // are released instead of lingering until the next non-empty render.
        cache.end_frame();
        return (hits, extents);
    }

    let view_h = usize::from(area.height);
    let max_offset = total_lines.saturating_sub(view_h);
    let anchor_offset = store.ui_view.timeline_card_anchor.and_then(|(id, row)| {
        let mut above = 0_usize;
        for meta in &metas {
            if meta.item.id() == id {
                let mut row = usize::from(row);
                if matches!(
                    meta.item,
                    TimelineItem::ToolCallCard {
                        command: Some(_),
                        collapsed: false,
                        ..
                    }
                ) {
                    // Reveal the expanded shell card from the command down when it cannot fit
                    // below the collapsed row.
                    row = row.min(view_h.saturating_sub(meta.line_count));
                }
                return Some(max_offset.saturating_sub(above.saturating_sub(row)));
            }
            above += meta.line_count;
        }
        None
    });
    extents.timeline = Some(max_offset);
    extents.timeline_answer = ws
        .stream
        .as_ref()
        .filter(|_| answer_start < live_lines.len())
        .map(|stream| (stream.assistant_id, archived_lines + answer_start));
    let view = &store.ui_view;
    extents.timeline_anchor_offset = anchor_offset.or_else(|| {
        let (id, row) = view.timeline_reading?.answer_row?;
        let start = extents
            .timeline_answer
            .filter(|(live, _)| *live == id)
            .map(|(_, start)| start)
            .or_else(|| {
                // On completion the answer keeps its ID, but the thinking
                // preview above it folds. Locate it from the end of history.
                let mut start = archived_lines;
                metas.iter().rev().find_map(|meta| {
                    start -= meta.line_count;
                    (meta.item.id() == id).then_some(start)
                })
            })?;
        Some(max_offset.saturating_sub(start.saturating_add(row)))
    });
    let drag_offset = view
        .selection
        .as_ref()
        .and_then(|selection| selection.viewport)
        .map(|start| max_offset.saturating_sub(start));
    let bottom_offset = drag_offset
        .or(extents.timeline_anchor_offset)
        .unwrap_or_else(|| view.timeline_offset(extents.timeline));
    let end_line = total_lines.saturating_sub(bottom_offset);
    let viewport = Viewport {
        area,
        column: col,
        start_line: end_line.saturating_sub(view_h),
        end_line,
    };

    text.timeline = Some(rect_to_area(area));
    text.path_root.clone_from(&ws.meta.working_directory);
    text.first_line = viewport.start_line;
    let copy = Span::styled(
        crate::i18n::text(language, "selection-copy"),
        ratatui::style::Style::new().fg(palette.accent_primary),
    );
    let mut painter = Painter {
        viewport,
        buf,
        text,
        copy_label: copy,
        path_style: (store.config.tui_config.input.mouse_enabled
            && store.config.tui_config.input.path_link_modifier != PathLinkModifier::Off)
            .then(|| {
                Style::new()
                    .fg(palette.accent_primary)
                    .add_modifier(Modifier::UNDERLINED)
            }),
    };
    let mut cursor_line = 0_usize;
    for (order, meta) in metas.iter().enumerate() {
        let block_end = cursor_line + meta.line_count;
        if block_end <= viewport.start_line {
            cursor_line = block_end;
            continue;
        }
        if cursor_line >= viewport.end_line {
            break;
        }

        let span = viewport.span(cursor_line, meta.line_count, meta.allow_relative);
        let lines = resolved_lines(meta, width, render_ctx, cache);
        let gutter_label = has_gutter
            .then(|| {
                let show_assistant_label = meta.show_assistant_label && meta.line_count > 1;
                item_gutter_label(meta.item, show_assistant_label, language, palette)
            })
            .flatten()
            .map(|label| (0, label));
        painter.paint(
            lines,
            span,
            |_| (BlockId::Item(meta.item.id()), order),
            gutter_label,
        );

        hits.extend(viewport.card_hit(meta, lines, span, has_gutter));
        cursor_line = block_end;
    }

    if !live_lines.is_empty() && cursor_line < viewport.end_line {
        let span = viewport.span(cursor_line, live_lines.len(), stream_single_root);
        let gutter_labels = live_gutter_rows
            .into_iter()
            .flatten()
            .map(|row| (row, assistant_label(palette)));
        let block_at = |row| {
            if let Some(stream) = ws.stream.as_ref().filter(|_| row >= answer_start) {
                (
                    BlockId::Item(stream.assistant_id),
                    metas.len()
                        + usize::from(!stream.thinking_text.is_empty())
                        + usize::from(!stream.web_searches.is_empty()),
                )
            } else {
                (BlockId::Live, metas.len())
            }
        };
        painter.paint(&live_lines, span, block_at, gutter_labels);
    }

    // Release rendered lines for off-screen items while keeping their counts cached.
    cache.end_frame();
    (hits, extents)
}

/// Borrows the freshly validated cached lines for one visible block (no clone).
fn resolved_lines<'c>(
    meta: &BlockMeta<'_>,
    width: u16,
    ctx: CardRenderCtx<'_>,
    cache: &'c mut RenderCache,
) -> &'c [RenderedLine] {
    let item = meta.item;
    if let TimelineItem::ToolCallCard {
        status: ToolCardStatus::Running { started_at, child },
        ..
    } = item
    {
        if let Some(progress) = child.as_deref() {
            if progress.is_running() {
                cache.tool_refresh_at = Some(ctx.now + Duration::from_secs(1));
            }
        } else if started_at.is_some() {
            cache.tool_refresh_at = Some(ctx.now + Duration::from_millis(100));
        }
    }
    let ctx = CardRenderCtx {
        worker_group: meta.worker_group,
        ..ctx
    };
    cache.lines(item.id(), width, meta.fingerprint, || {
        render_item_lines(item, ctx, meta.show_assistant_label)
    })
}

/// Execution status of one worker card for group summaries.
#[derive(Debug, Clone, Copy, Default)]
struct WorkerGroupStats {
    total: u32,
    finished: u32,
}

/// Counts all known worker delegations per parent run and step in one pass.
fn worker_groups(
    ws: &SessionState,
) -> HashMap<(&vela_protocol::RunId, StepIndex), WorkerGroupStats> {
    let mut groups: HashMap<_, WorkerGroupStats> = HashMap::new();
    for item in ws.timeline.iter() {
        let TimelineItem::ToolCallCard {
            run_id,
            step_index,
            tool_name,
            status,
            ..
        } = item
        else {
            continue;
        };
        if !is_delegate_tool(tool_name) {
            continue;
        }
        let entry = groups.entry((run_id, *step_index)).or_default();
        entry.total = entry.total.saturating_add(1);
        let finished = status.child().map_or_else(
            || matches!(status, ToolCardStatus::Finished { .. }),
            |c| !c.is_running(),
        );
        if finished {
            entry.finished = entry.finished.saturating_add(1);
        }
    }
    groups
}

/// Builds one card's group context; the summary is attached to the first card only.
fn worker_group_for<'a>(
    item: &'a TimelineItem,
    groups: &HashMap<(&'a vela_protocol::RunId, StepIndex), WorkerGroupStats>,
    seen: &mut HashSet<(&'a vela_protocol::RunId, StepIndex)>,
) -> WorkerGroup {
    let TimelineItem::ToolCallCard {
        run_id,
        step_index,
        tool_name,
        ..
    } = item
    else {
        return WorkerGroup::default();
    };
    if !is_delegate_tool(tool_name) {
        return WorkerGroup::default();
    }
    let stats = groups
        .get(&(run_id, *step_index))
        .copied()
        .unwrap_or_default();
    let first = seen.insert((run_id, *step_index));
    let unfinished = stats.total.saturating_sub(stats.finished);
    let summary = (first && stats.total >= 2 && unfinished > 0).then_some(WorkerGroupSummary {
        finished: stats.finished,
        total: stats.total,
    });
    WorkerGroup {
        compact: unfinished > 1,
        summary,
    }
}

/// Collects per-block layout metadata (line counts only) for archived items.
fn layout_archived_blocks<'a>(
    ws: &'a SessionState,
    config: &ConfigSlice,
    width: u16,
    ctx: CardRenderCtx<'_>,
    cache: &mut RenderCache,
) -> (Vec<BlockMeta<'a>>, bool, bool) {
    let ui_cfg = &config.tui_config.ui;
    let mut metas = Vec::with_capacity(ws.timeline.len());
    let mut runs_with_output = HashSet::new();
    let mut multi_root = HashSet::new();
    let worker_groups = worker_groups(ws);
    let mut seen_worker_groups = HashSet::new();
    for item in ws.timeline.iter() {
        let run = match item {
            TimelineItem::AssistantTurn { run_id, .. }
            | TimelineItem::ThinkingBlock { run_id, .. }
            | TimelineItem::WebSearch { run_id, .. }
            | TimelineItem::ToolCallCard { run_id, .. } => Some(run_id),
            _ => None,
        };
        // Reports contain relative paths but no root ID. After a workspace
        // addition, never guess between two files with the same name.
        if let Some(id) = run
            && matches!(
                item.report(),
                Some(vela_protocol::FilesystemReport::WorkspaceAdded)
            )
        {
            multi_root.insert(id);
        }
        let run_without_output = run.filter(|run_id| !runs_with_output.contains(run_id));
        let show_assistant_label =
            run_without_output.is_some() || matches!(item, TimelineItem::AssistantTurn { .. });
        let worker_group = worker_group_for(item, &worker_groups, &mut seen_worker_groups);
        let item_ctx = CardRenderCtx {
            worker_group,
            ..ctx
        };
        let summary_key = worker_group
            .summary
            .map(|summary| (summary.finished, summary.total));
        let fingerprint = ItemFingerprint::compute(
            item,
            ui_cfg.reading_alignment,
            ctx.language,
            ctx.has_gutter,
            ctx.now,
        )
        .with_assistant_label(show_assistant_label)
        .with_worker_group(worker_group.compact, summary_key);
        let line_count = cache.line_count(item.id(), width, fingerprint, || {
            render_item_lines(item, item_ctx, show_assistant_label)
        });
        // The trailing blank line alone does not count as output.
        if let Some(run_id) = run_without_output.filter(|_| line_count > 1) {
            runs_with_output.insert(run_id);
        }
        metas.push(BlockMeta {
            item,
            fingerprint,
            line_count,
            show_assistant_label,
            allow_relative: run.is_none_or(|id| !multi_root.contains(id)),
            worker_group,
        });
    }
    let stream_starts_run = ws
        .stream
        .as_ref()
        .is_some_and(|stream| !runs_with_output.contains(&stream.run_id));
    let stream_single_root = ws
        .stream
        .as_ref()
        .is_none_or(|stream| !multi_root.contains(&stream.run_id));
    (metas, stream_starts_run, stream_single_root)
}
