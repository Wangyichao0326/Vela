//! Divider-anchored completion popup and queue pill.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::contracts::{QueueEvent, RectArea};
use crate::i18n;
use crate::state::commands::CommandRegistry;
use crate::state::fuzzy::FileMatcher;
use crate::state::store::{
    CompletionItem, CompletionState, CompletionTrigger, MAX_COMPLETION_VISIBLE, QueuedTurn,
    SessionActivity, TurnQueueState,
};
use crate::ui::runtime::CompletionFrameFx;
use crate::ui::theme::ThemePalette;

use super::super::markdown::truncate_with_ellipsis;
use super::super::{paint_line, rect_to_area};
use super::{COMMAND_PREFIX_WIDTH, list_rail, paint_list_surface, rail_prefix};

const MIN_COMMAND_COLUMN_WIDTH: usize = 9;
const MAX_COMMAND_COLUMN_WIDTH: usize = 14;
const COMMAND_DESCRIPTION_GAP: usize = 2;
const SHORTCUT_COLUMN_GAP: usize = 3;
const MIN_WIDTH_FOR_SHORTCUTS: u16 = 44;
const MIN_DESC_BUDGET_FOR_SHORTCUTS: usize = 12;

/// Read-only rendering context for [`render_completion_popup`].
pub struct CompletionRenderCtx<'a> {
    /// Active completion popup state.
    pub completion: &'a CompletionState,
    /// Active UI language.
    pub language: UiLanguage,
    /// Active theme palette.
    pub palette: &'a ThemePalette,
    /// Active workspace activity used to dim busy-locked commands.
    pub activity: Option<&'a SessionActivity>,
    /// Per-frame interpolation snapshot from `VisualRuntime`.
    pub fx: CompletionFrameFx,
}

/// Computes desired row height for the divider-anchored inline completion popup.
#[must_use]
pub fn desired_completion_height(completion: &CompletionState) -> u16 {
    let rows = completion.items.len().clamp(1, MAX_COMPLETION_VISIBLE);
    u16::try_from(rows).unwrap_or(1) + u16::from(completion.is_file_picker())
}

/// Computes the compact command column width tailored to the active slash candidates.
#[must_use]
pub fn completion_command_column_width(completion: &CompletionState) -> usize {
    let max_cmd_w = completion
        .items
        .iter()
        .filter_map(|item| match item {
            CompletionItem::SlashCommand { name, .. } => Some(1 + name.width()),
            CompletionItem::FilePath { .. }
            | CompletionItem::ShellWord { .. }
            | CompletionItem::Skill { .. } => None,
        })
        .max()
        .unwrap_or(8);
    max_cmd_w
        .saturating_add(2)
        .clamp(MIN_COMMAND_COLUMN_WIDTH, MAX_COMMAND_COLUMN_WIDTH)
}

/// Computes a compact, content-fitted width for slash, file, and shell completion popups.
#[must_use]
pub fn desired_completion_width(
    completion: &CompletionState,
    language: UiLanguage,
    max_width: u16,
) -> u16 {
    if !matches!(completion.trigger, CompletionTrigger::Slash) {
        let item_w = completion
            .items
            .iter()
            .filter_map(|item| match item {
                CompletionItem::FilePath {
                    relative_path,
                    is_dir: true,
                } => Some(relative_path.width() + 1),
                CompletionItem::FilePath { relative_path, .. } => Some(relative_path.width()),
                CompletionItem::Skill { label, .. } => Some(label.width()),
                CompletionItem::ShellWord { word, .. } => Some(word.width()),
                CompletionItem::SlashCommand { .. } => None,
            })
            .max()
            .unwrap_or_else(|| i18n::text(language, "completion-empty").width());
        let min_width = if completion.is_file_picker() { 60 } else { 32 };
        let width = (COMMAND_PREFIX_WIDTH + item_w + 2).max(min_width);
        return u16::try_from(width).unwrap_or(max_width).min(max_width);
    }

    let cmd_col_w = completion_command_column_width(completion);
    let description_width = completion
        .items
        .iter()
        .filter_map(|item| match item {
            CompletionItem::SlashCommand {
                description_key, ..
            } => Some(i18n::text(language, description_key).width()),
            CompletionItem::FilePath { .. }
            | CompletionItem::ShellWord { .. }
            | CompletionItem::Skill { .. } => None,
        })
        .max()
        .unwrap_or_else(|| i18n::text(language, "completion-empty").width());

    let shortcut_w = max_shortcut_width(completion);
    let shortcut_extra = if shortcut_w > 0 && max_width >= MIN_WIDTH_FOR_SHORTCUTS {
        SHORTCUT_COLUMN_GAP + shortcut_w
    } else {
        0
    };
    let width = COMMAND_PREFIX_WIDTH
        + cmd_col_w
        + COMMAND_DESCRIPTION_GAP
        + description_width
        + shortcut_extra;
    u16::try_from(width).unwrap_or(max_width).min(max_width)
}

/// Renders the borderless left-ruled (`│`/`┃`) completion popup and returns row hit areas.
pub fn render_completion_popup(
    buf: &mut Buffer,
    area: Rect,
    ctx: &CompletionRenderCtx<'_>,
) -> Vec<(RectArea, usize)> {
    let mut hits = Vec::new();
    if area.width < 12 || area.height == 0 {
        return hits;
    }

    paint_list_surface(buf, area, ctx.palette);

    let completion = ctx.completion;
    if completion.items.is_empty() {
        let no_matches = i18n::text(ctx.language, "completion-empty");
        let mut spans = list_rail(false, ctx.palette);
        spans.push(Span::styled(no_matches, ctx.palette.text_muted()));
        paint_line(buf, area.x, area.y, area.width, &Line::from(spans));
        return hits;
    }

    let total = completion.items.len();
    let vis = usize::from(area.height)
        .min(MAX_COMPLETION_VISIBLE)
        .min(total);
    let is_circular = total > vis && vis > 0;
    let center_slot = vis / 2;
    let center_item = ctx.fx.display_center % total;
    let thumb = is_circular
        .then(|| compute_scroll_thumb(total, vis, center_item))
        .flatten();
    let cmd_col_w = completion_command_column_width(completion);
    let shortcut_w = if area.width >= MIN_WIDTH_FOR_SHORTCUTS {
        max_shortcut_width(completion)
    } else {
        0
    };

    // Built on the first file row so slash-only popups never pay for nucleo's scratch space.
    let mut matcher = None;
    for row_idx in 0..vis {
        let abs_idx = if is_circular {
            (center_item + total + row_idx - center_slot) % total
        } else {
            row_idx
        };
        let Some(item) = completion.items.get(abs_idx) else {
            continue;
        };
        let y = area.y.saturating_add(u16::try_from(row_idx).unwrap_or(0));
        let weights = RowAnimWeights::compute(
            abs_idx,
            row_idx,
            vis,
            is_circular,
            completion.selected,
            ctx.fx,
        );
        let row_meta = CompletionRowLayout {
            item_idx: abs_idx,
            row_idx,
            thumb,
            area_width: area.width,
            cmd_col_w,
            shortcut_w,
            weights,
        };
        let mut spans = build_rail_spans(row_meta, ctx.palette);
        append_item_spans(&mut spans, item, row_meta, ctx, &mut matcher);
        paint_line(buf, area.x, y, area.width, &Line::from(spans));
        hits.push((rect_to_area(Rect::new(area.x, y, area.width, 1)), abs_idx));
    }
    hits
}

#[derive(Clone, Copy)]
struct CompletionRowLayout {
    item_idx: usize,
    row_idx: usize,
    thumb: Option<(usize, usize)>,
    area_width: u16,
    cmd_col_w: usize,
    shortcut_w: usize,
    weights: RowAnimWeights,
}

#[derive(Clone, Copy)]
struct RowAnimWeights {
    sel_weight: f32,
    enter_alpha: f32,
    rim_fade: f32,
}

impl RowAnimWeights {
    #[allow(clippy::too_many_arguments)]
    fn compute(
        abs_idx: usize,
        row_idx: usize,
        vis: usize,
        is_circular: bool,
        selected: usize,
        fx: CompletionFrameFx,
    ) -> Self {
        let center_slot = vis / 2;
        let sel_weight = if is_circular {
            if row_idx == center_slot {
                if fx.select_progress >= 0.999 {
                    1.0
                } else {
                    0.45 + 0.55 * fx.select_progress
                }
            } else {
                0.0
            }
        } else if abs_idx == selected {
            fx.select_progress
        } else if fx.fading_from == Some(abs_idx) {
            1.0 - fx.select_progress
        } else {
            0.0
        };

        let is_entering_row = is_circular
            && fx.scroll_progress < 1.0
            && ((fx.scroll_dir > 0 && row_idx + 1 == vis) || (fx.scroll_dir < 0 && row_idx == 0));
        let enter_alpha = if is_entering_row {
            fx.scroll_progress
        } else {
            1.0
        };
        let rim_fade = if is_circular && row_idx.abs_diff(center_slot) >= 2 {
            0.35
        } else {
            0.0
        };
        Self {
            sel_weight,
            enter_alpha,
            rim_fade,
        }
    }

    fn apply_enter(self, palette: &ThemePalette, target: Color) -> Color {
        let rim_adjusted = if self.rim_fade > 0.0 {
            palette.blend_color(target, palette.fg_subtle, self.rim_fade)
        } else {
            target
        };
        if self.enter_alpha >= 0.999 {
            return rim_adjusted;
        }
        let dim_start = palette.adapt_rgb(32, 36, 46);
        palette.blend_color(dim_start, rim_adjusted, self.enter_alpha)
    }
}

fn max_shortcut_width(completion: &CompletionState) -> usize {
    let registry = CommandRegistry::builtin();
    completion
        .items
        .iter()
        .filter_map(|item| match item {
            CompletionItem::SlashCommand { id, .. } => {
                registry.find_by_id(*id).and_then(|spec| spec.shortcut_hint)
            }
            CompletionItem::FilePath { .. }
            | CompletionItem::ShellWord { .. }
            | CompletionItem::Skill { .. } => None,
        })
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0)
}

fn compute_scroll_thumb(total: usize, vis: usize, center_item: usize) -> Option<(usize, usize)> {
    if total <= vis || vis == 0 {
        return None;
    }
    let thumb_len = (vis * vis / total).clamp(1, vis.saturating_sub(1).max(1));
    let max_pos = total.saturating_sub(1).max(1);
    let max_thumb = vis.saturating_sub(thumb_len);
    let thumb_start = (center_item * max_thumb + max_pos / 2) / max_pos;
    Some((thumb_start, thumb_start + thumb_len))
}

fn build_rail_spans(layout: CompletionRowLayout, palette: &ThemePalette) -> Vec<Span<'static>> {
    let in_thumb = layout
        .thumb
        .is_some_and(|(lo, hi)| layout.row_idx >= lo && layout.row_idx < hi);
    let base_rail_fg = if in_thumb {
        palette.fg_muted
    } else {
        palette.fg_subtle
    };
    let rail_fg = layout.weights.apply_enter(
        palette,
        palette.blend_color(
            base_rail_fg,
            palette.accent_primary,
            layout.weights.sel_weight,
        ),
    );
    rail_prefix(layout.weights.sel_weight > 0.35 || in_thumb, rail_fg)
}

fn append_item_spans(
    spans: &mut Vec<Span<'static>>,
    item: &CompletionItem,
    layout: CompletionRowLayout,
    ctx: &CompletionRenderCtx<'_>,
    matcher: &mut Option<FileMatcher>,
) {
    let palette = ctx.palette;
    let query = ctx.completion.query.as_str();
    match item {
        CompletionItem::SlashCommand {
            id,
            name,
            description_key,
            ..
        } => {
            let spec = CommandRegistry::builtin().find_by_id(*id);
            let allowed = spec.is_none_or(|s| ctx.activity.is_none_or(|a| s.is_allowed_in(a)));
            let shortcut = spec.and_then(|s| s.shortcut_hint);
            append_slash_item_spans(
                spans,
                &SlashRowRender {
                    name,
                    description: &i18n::text(ctx.language, description_key),
                    shortcut,
                    allowed,
                    query,
                    area_width: layout.area_width,
                    cmd_col_w: layout.cmd_col_w,
                    shortcut_w: layout.shortcut_w,
                    weights: layout.weights,
                    palette,
                },
            );
        }
        item => {
            let display = match item {
                CompletionItem::FilePath {
                    relative_path,
                    is_dir: true,
                } => Cow::Owned(format!("{relative_path}/")),
                CompletionItem::FilePath { relative_path, .. } => {
                    Cow::Borrowed(relative_path.as_str())
                }
                CompletionItem::Skill { label, .. } => Cow::Borrowed(label.as_str()),
                CompletionItem::ShellWord { word, .. } => Cow::Borrowed(word.as_str()),
                CompletionItem::SlashCommand { .. } => return,
            };
            let clipped = clip_candidate(&display, layout, ctx.completion);
            let base_fg = palette.blend_color(
                palette.fg_secondary,
                palette.accent_primary,
                layout.weights.sel_weight,
            );
            let fg = layout.weights.apply_enter(palette, base_fg);
            let match_fg = layout.weights.apply_enter(
                palette,
                if layout.weights.sel_weight >= 0.5 {
                    palette.fg_primary
                } else {
                    palette.accent_primary
                },
            );
            let mut base_style = Style::new().fg(fg);
            let mut match_style = Style::new().fg(match_fg);
            if layout.weights.sel_weight >= 0.45 {
                base_style = base_style.add_modifier(Modifier::BOLD);
                match_style = match_style.add_modifier(Modifier::BOLD);
            }
            match item {
                CompletionItem::FilePath { .. } => {
                    let matcher = matcher.get_or_insert_with(|| FileMatcher::new(query));
                    push_fuzzy_highlighted_text(spans, &clipped, matcher, base_style, match_style);
                }
                _ => push_highlighted_text(spans, &clipped, query, base_style, match_style),
            }
        }
    }
}

fn clip_candidate(text: &str, row: CompletionRowLayout, completion: &CompletionState) -> String {
    let width = usize::from(row.area_width).saturating_sub(6);
    if completion.is_file_picker() && text.width() > width {
        // The longest common prefix in a sorted list is shared with a neighbour.
        // Hide shared directories first so the user can see which path differs.
        let start = [row.item_idx.checked_sub(1), Some(row.item_idx + 1)]
            .into_iter()
            .flatten()
            .filter_map(|i| match completion.items.get(i)? {
                CompletionItem::FilePath { relative_path, .. } => Some(relative_path),
                _ => None,
            })
            .filter_map(|other| {
                let common = text
                    .bytes()
                    .zip(other.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                text.as_bytes()[..common]
                    .iter()
                    .rposition(|&byte| byte == b'/')
            })
            .max();
        if let Some(slash) = start {
            return format!(
                "…{}",
                truncate_with_ellipsis(&text[slash..], width.saturating_sub(1))
            );
        }
    }
    truncate_with_ellipsis(text, width)
}

struct SlashRowRender<'a> {
    name: &'static str,
    description: &'a str,
    shortcut: Option<&'static str>,
    allowed: bool,
    query: &'a str,
    area_width: u16,
    cmd_col_w: usize,
    shortcut_w: usize,
    weights: RowAnimWeights,
    palette: &'a ThemePalette,
}

fn append_slash_item_spans(spans: &mut Vec<Span<'static>>, row: &SlashRowRender<'_>) {
    let (unselected_cmd, active_cmd, unselected_desc, active_desc) = if row.allowed {
        (
            row.palette.fg_secondary,
            row.palette.accent_primary,
            row.palette.fg_muted,
            row.palette.fg_primary,
        )
    } else {
        (
            row.palette.fg_subtle,
            row.palette.fg_muted,
            row.palette.fg_subtle,
            row.palette.fg_secondary,
        )
    };
    let cmd_fg = row.weights.apply_enter(
        row.palette,
        row.palette
            .blend_color(unselected_cmd, active_cmd, row.weights.sel_weight),
    );
    let desc_fg = row.weights.apply_enter(
        row.palette,
        row.palette
            .blend_color(unselected_desc, active_desc, row.weights.sel_weight),
    );
    let match_target = if !row.allowed {
        row.palette.fg_secondary
    } else if row.weights.sel_weight >= 0.5 {
        row.palette.fg_primary
    } else {
        row.palette.accent_primary
    };
    let match_fg = row.weights.apply_enter(row.palette, match_target);

    let mut cmd_style = Style::new().fg(cmd_fg);
    let mut match_style = Style::new().fg(match_fg);
    if row.weights.sel_weight >= 0.45 {
        cmd_style = cmd_style.add_modifier(Modifier::BOLD);
        match_style = match_style.add_modifier(Modifier::BOLD);
    }

    spans.push(Span::styled("/", cmd_style));
    push_highlighted_text(spans, row.name, row.query, cmd_style, match_style);
    let cmd_w = 1 + row.name.width();
    let pad_after_cmd = row.cmd_col_w.saturating_sub(cmd_w) + COMMAND_DESCRIPTION_GAP;
    spans.push(Span::raw(" ".repeat(pad_after_cmd)));

    let base_used = COMMAND_PREFIX_WIDTH + row.cmd_col_w + COMMAND_DESCRIPTION_GAP;
    let avail_after_cmd = usize::from(row.area_width).saturating_sub(base_used);
    let reserve_shortcut = if row.shortcut_w > 0
        && avail_after_cmd >= SHORTCUT_COLUMN_GAP + row.shortcut_w + MIN_DESC_BUDGET_FOR_SHORTCUTS
    {
        SHORTCUT_COLUMN_GAP + row.shortcut_w
    } else {
        0
    };
    let desc_budget = avail_after_cmd.saturating_sub(reserve_shortcut);
    let clipped_desc = truncate_with_ellipsis(row.description, desc_budget);
    let desc_w = clipped_desc.width();
    spans.push(Span::styled(clipped_desc, Style::new().fg(desc_fg)));

    if reserve_shortcut > 0
        && let Some(hint) = row.shortcut
    {
        let pad_before_shortcut = desc_budget.saturating_sub(desc_w)
            + SHORTCUT_COLUMN_GAP
            + row.shortcut_w.saturating_sub(hint.width());
        let hint_fg = row.weights.apply_enter(
            row.palette,
            row.palette.blend_color(
                row.palette.fg_subtle,
                row.palette.fg_muted,
                row.weights.sel_weight,
            ),
        );
        spans.push(Span::raw(" ".repeat(pad_before_shortcut)));
        spans.push(Span::styled(hint, Style::new().fg(hint_fg)));
    }
}

/// Highlights every unit the fuzzy query matched, including non-contiguous hits.
///
/// Painting walks grapheme clusters because that is the unit `nucleo` indexes, so a decomposed
/// accent or an emoji sequence highlights as one block instead of splitting mid-cluster.
fn push_fuzzy_highlighted_text(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    matcher: &mut FileMatcher,
    base_style: Style,
    match_style: Style,
) {
    let positions = matcher.positions(text);
    if positions.is_empty() {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    }
    let style_of = |matched: bool| if matched { match_style } else { base_style };
    let mut buf = String::new();
    let mut buf_matched = false;
    let mut started = false;
    for (idx, (_, grapheme)) in text.grapheme_indices(true).enumerate() {
        let unit = u32::try_from(idx).unwrap_or(u32::MAX);
        let is_match = positions.binary_search(&unit).is_ok();
        if started && is_match != buf_matched {
            spans.push(Span::styled(
                std::mem::take(&mut buf),
                style_of(buf_matched),
            ));
        }
        started = true;
        buf_matched = is_match;
        buf.push_str(grapheme);
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, style_of(buf_matched)));
    }
}

fn push_highlighted_text(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    query: &str,
    base_style: Style,
    match_style: Style,
) {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() || !text.is_ascii() {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    }
    let hay = text.to_ascii_lowercase();
    let Some(idx) = hay.find(&needle) else {
        spans.push(Span::styled(text.to_owned(), base_style));
        return;
    };
    let end = idx + needle.len();
    if idx > 0 {
        spans.push(Span::styled(text[..idx].to_owned(), base_style));
    }
    spans.push(Span::styled(text[idx..end].to_owned(), match_style));
    if end < text.len() {
        spans.push(Span::styled(text[end..].to_owned(), base_style));
    }
}

/// Renders the queued turn preview and any queue actions above the divider.
pub fn render_queue_pill(
    buf: &mut Buffer,
    area: Rect,
    queue: &TurnQueueState,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Vec<(RectArea, QueueEvent)> {
    if area.height == 0 || area.width < 16 || queue.pending.is_empty() {
        return Vec::new();
    }

    let count = queue.pending.len().to_string();
    let head_preview = match queue.pending.front() {
        Some(QueuedTurn::Prompt { input }) => input.display_text().replace('\n', " "),
        Some(QueuedTurn::InlineShell { command }) => format!("!{command}"),
        None => String::new(),
    };

    if !queue.paused {
        let budget = usize::from(area.width);
        let fixed = i18n::format(
            language,
            "queue-next",
            &[("count", &count), ("preview", "")],
        )
        .width();
        let short = truncate_with_ellipsis(&head_preview, budget.saturating_sub(fixed));
        let label = i18n::format(
            language,
            "queue-next",
            &[("count", &count), ("preview", &short)],
        );
        let label = truncate_with_ellipsis(&label, budget);
        let w = u16::try_from(label.width()).unwrap_or(0);
        let x = area.right().saturating_sub(w).max(area.x);
        paint_line(
            buf,
            x,
            area.y,
            w,
            &Line::from(Span::styled(label, Style::new().fg(palette.accent_shell))),
        );
        return Vec::new();
    }

    render_paused_queue_pill(buf, area, (&count, &head_preview), language, palette)
}

fn render_paused_queue_pill(
    buf: &mut Buffer,
    area: Rect,
    queue_preview: (&str, &str),
    language: UiLanguage,
    palette: &ThemePalette,
) -> Vec<(RectArea, QueueEvent)> {
    let mut hits = Vec::new();
    let resume_lbl = i18n::text(language, "queue-resume");
    let clear_lbl = i18n::text(language, "queue-clear");
    let (count, head_preview) = queue_preview;
    let fixed = i18n::format(
        language,
        "queue-paused",
        &[("count", count), ("preview", "")],
    )
    .width()
        + resume_lbl.width()
        + clear_lbl.width()
        + 6;
    let short = truncate_with_ellipsis(head_preview, usize::from(area.width).saturating_sub(fixed));
    let prefix = format!(
        "{} · ",
        i18n::format(
            language,
            "queue-paused",
            &[("count", count), ("preview", &short)]
        )
    );
    let total_w = prefix.width() + resume_lbl.width() + 3 + clear_lbl.width();
    let draw_w = u16::try_from(total_w).unwrap_or(area.width).min(area.width);
    let mut x = area.right().saturating_sub(draw_w).max(area.x);

    let pre_w = u16::try_from(prefix.width())
        .unwrap_or(0)
        .min(area.right().saturating_sub(x));
    paint_line(
        buf,
        x,
        area.y,
        pre_w,
        &Line::from(Span::styled(
            prefix,
            Style::new().fg(palette.accent_approval),
        )),
    );
    x += pre_w;

    for (separator, label, color, event) in [
        (
            "",
            resume_lbl,
            palette.accent_success,
            QueueEvent::ResumePaused,
        ),
        (
            " / ",
            clear_lbl,
            palette.accent_error,
            QueueEvent::ClearPaused,
        ),
    ] {
        let sep_w = u16::try_from(separator.width()).unwrap_or(0);
        let label_w = u16::try_from(label.width()).unwrap_or(0);
        if x.saturating_add(sep_w).saturating_add(label_w) > area.right() {
            break;
        }
        paint_line(
            buf,
            x,
            area.y,
            sep_w,
            &Line::from(Span::styled(separator, palette.text_muted())),
        );
        x += sep_w;
        let style = Style::new().fg(color).add_modifier(Modifier::BOLD);
        paint_line(
            buf,
            x,
            area.y,
            label_w,
            &Line::from(Span::styled(label, style)),
        );
        hits.push((rect_to_area(Rect::new(x, area.y, label_w, 1)), event));
        x += label_w;
    }
    hits
}
