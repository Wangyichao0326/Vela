//! Inline approval prompt rendered in place of the workspace composer.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use vela_protocol::contracts::policy::PendingApprovalItem;

use crate::config::UiLanguage;
use crate::contracts::{ApprovalEvent, RectArea};
use crate::i18n;
use crate::state::store::{ApprovalChoice, ApprovalPromptState, TextBuffer, format_approval_scope};
use crate::ui::theme::ThemePalette;

use super::super::markdown::{truncate_with_ellipsis, wrap_plain_text};
use super::super::{paint_line, rect_to_area};

const MAX_PAYLOAD_LINES: usize = 2;

/// Read-only render inputs for [`render_approval_bar`].
#[derive(Clone, Copy)]
pub struct ApprovalBarCtx<'a> {
    /// Active pending approval payload.
    pub approval: &'a PendingApprovalItem,
    /// Number of queued approvals behind the active one.
    pub queued_count: usize,
    /// Focus and inline denial-reason UI state.
    pub prompt: &'a ApprovalPromptState,
    /// Active UI language.
    pub language: UiLanguage,
    /// Active theme palette.
    pub palette: &'a ThemePalette,
}

struct ActionButtonSpec {
    choice: ApprovalChoice,
    key: &'static str,
    label: String,
    event: ApprovalEvent,
}

/// Body height for the command preview and its single row of actions.
#[must_use]
pub fn desired_approval_bar_height(approval: &PendingApprovalItem, composer_width: u16) -> u16 {
    let rows = wrapped_payload_lines(approval, usize::from(composer_width.saturating_sub(2))).len();
    if rows == 0 {
        2
    } else {
        u16::try_from(rows).unwrap_or(0) + 3
    }
}

fn centered(area: Rect, width: usize) -> Rect {
    let w = u16::try_from(width).unwrap_or(u16::MAX).min(area.width);
    Rect::new(area.x + (area.width - w) / 2, area.y, w, area.height)
}

/// Renders the centered approval prompt beneath the workspace divider.
pub fn render_approval_bar(
    buf: &mut Buffer,
    lane: Rect,
    ctx: ApprovalBarCtx<'_>,
) -> (Vec<(RectArea, ApprovalEvent)>, Option<Position>) {
    if lane.height == 0 || lane.width < 10 {
        return (Vec::new(), None);
    }
    let lines = wrapped_payload_lines(ctx.approval, usize::from(lane.width.saturating_sub(2)));
    let line_count = u16::try_from(lines.len()).unwrap_or(0);
    let command_h = line_count.min(lane.height - 1);
    let spare = lane.height - 1 - command_h;
    let show_meta = ctx.queued_count > 0 || ctx.approval.tool_name != "shell" || lines.is_empty();
    let mut top_pad = spare / 2;
    if show_meta && spare > 0 {
        paint_approval_meta(buf, lane, ctx);
        top_pad = top_pad.max(1);
    }
    let command_w = lines.iter().map(|line| line.width()).max().unwrap_or(0) + 2;
    let command = centered(lane, command_w);
    for (idx, text) in lines.iter().take(usize::from(command_h)).enumerate() {
        let y = lane.y + top_pad + u16::try_from(idx).unwrap_or(0);
        paint_payload_row(
            buf,
            Rect::new(command.x, y, command.width, 1),
            (ctx.approval.tool_name == "shell", idx == 0, text),
            ctx.palette,
        );
    }
    let actions = Rect::new(lane.x, lane.bottom() - 1, lane.width, 1);
    render_bottom_row(buf, actions, ctx)
}

/// Renders the approval action bar inside the `DetailPreview` modal footer.
pub(crate) fn render_modal_approval_actions(
    buf: &mut Buffer,
    row: Rect,
    approval: &PendingApprovalItem,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Vec<(RectArea, ApprovalEvent)> {
    let close_hint = i18n::text(language, "approval-modal-close");
    let close_w = u16::try_from(close_hint.width()).unwrap_or(0);
    let reserve_close = if row.width > close_w + 30 {
        close_w + 2
    } else {
        0
    };
    let actions = Rect::new(row.x, row.y, row.width.saturating_sub(reserve_close), 1);
    let specs = build_action_specs(approval, language, usize::from(actions.width), false);
    let hits = paint_action_bar(buf, actions, &specs, palette, None);

    if reserve_close > 0 {
        let close_x = row.right().saturating_sub(close_w);
        paint_line(
            buf,
            close_x,
            row.y,
            close_w,
            &Line::from(Span::styled(
                close_hint,
                Style::new()
                    .fg(palette.fg_muted)
                    .bg(palette.surface_overlay),
            )),
        );
    }
    hits
}

fn paint_approval_meta(buf: &mut Buffer, area: Rect, ctx: ApprovalBarCtx<'_>) {
    let queue = if ctx.queued_count > 0 {
        format!("1/{}", ctx.queued_count + 1)
    } else {
        String::new()
    };
    let tool = &ctx.approval.tool_name;
    let meta = if queue.is_empty() {
        tool.clone()
    } else if tool == "shell" {
        queue
    } else {
        format!("{tool}  ·  {queue}")
    };
    let label = truncate_with_ellipsis(&meta, usize::from(area.width));
    let rect = centered(area, label.width());
    paint_line(
        buf,
        rect.x,
        rect.y,
        rect.width,
        &Line::styled(label, ctx.palette.text_muted()),
    );
}

fn paint_payload_row(
    buf: &mut Buffer,
    row: Rect,
    payload: (bool, bool, &str),
    palette: &ThemePalette,
) {
    let (is_shell, is_first, text) = payload;
    let prefix = if !is_first {
        Span::raw("  ")
    } else if is_shell {
        Span::styled(
            "$ ",
            Style::new()
                .fg(palette.accent_shell)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("› ", Style::new().fg(palette.fg_subtle))
    };
    let line = Line::from(vec![
        prefix,
        Span::styled(text.to_owned(), palette.text_primary()),
    ]);
    paint_line(buf, row.x, row.y, row.width, &line);
}

fn render_bottom_row(
    buf: &mut Buffer,
    row: Rect,
    ctx: ApprovalBarCtx<'_>,
) -> (Vec<(RectArea, ApprovalEvent)>, Option<Position>) {
    let ApprovalBarCtx {
        approval,
        prompt,
        language,
        palette,
        ..
    } = ctx;
    if prompt.is_editing_note_for(approval) {
        let field = centered(row, 60);
        let pos = paint_deny_note_row(buf, field, &prompt.note_buffer, language, palette);
        return (Vec::new(), Some(pos));
    }

    let selected = prompt.resolved_selected(approval);
    let specs = build_action_specs(approval, language, usize::from(row.width), true);
    let hits = paint_action_bar(buf, row, &specs, palette, Some(selected));
    (hits, None)
}

fn paint_action_bar(
    buf: &mut Buffer,
    area: Rect,
    specs: &[ActionButtonSpec],
    palette: &ThemePalette,
    selected: Option<usize>,
) -> Vec<(RectArea, ApprovalEvent)> {
    let width = usize::from(area.width);
    let gap = action_gap(width);
    let mut first = selected.unwrap_or(0);
    let mut used = specs[first].width().min(width);
    while first > 0 && used + gap + specs[first - 1].width() <= width {
        first -= 1;
        used += gap + specs[first].width();
    }
    let mut end = selected.unwrap_or(0) + 1;
    while end < specs.len() && used + gap + specs[end].width() <= width {
        used += gap + specs[end].width();
        end += 1;
    }

    let mut x = centered(area, used).x;
    let mut hits = Vec::new();
    for (offset, spec) in specs[first..end].iter().enumerate() {
        let focused = selected == Some(first + offset);
        let w = spec.width().min(width);
        let label = truncate_with_ellipsis(&spec.label, w.saturating_sub(4));
        let style = if focused {
            Style::new()
                .fg(match spec.choice {
                    ApprovalChoice::AllowOnce => palette.accent_success,
                    ApprovalChoice::AllowForSession | ApprovalChoice::DenyWithNote => {
                        palette.accent_approval
                    }
                    ApprovalChoice::Deny => palette.accent_error,
                    ApprovalChoice::InspectDetail => palette.accent_primary,
                })
                .add_modifier(Modifier::BOLD)
        } else {
            palette.text_secondary()
        };
        let line = Line::styled(format!("{label} [{}]", spec.key), style);
        let button = Rect::new(
            x,
            area.y,
            u16::try_from(line.width())
                .unwrap_or(area.width)
                .min(area.width),
            1,
        );
        paint_line(buf, x, area.y, button.width, &line);
        hits.push((rect_to_area(button), spec.event));
        x = button
            .right()
            .saturating_add(u16::try_from(gap).unwrap_or(1));
    }
    hits
}

fn paint_deny_note_row(
    buf: &mut Buffer,
    area: Rect,
    buffer: &TextBuffer,
    language: UiLanguage,
    palette: &ThemePalette,
) -> Position {
    let prompt_label = format!("{} ", i18n::text(language, "approval-note-prompt"));
    let hint = i18n::text(language, "approval-note-hint");
    let prefix_w = prompt_label.width();
    let hint_w = hint.width();
    let show_hint = usize::from(area.width) >= prefix_w + hint_w + 14;
    let input_budget = if show_hint {
        usize::from(area.width).saturating_sub(prefix_w + hint_w + 2)
    } else {
        usize::from(area.width).saturating_sub(prefix_w)
    }
    .max(4);

    let (visible, cursor_col) =
        visible_note_slice(buffer.as_str(), buffer.cursor_byte(), input_budget);
    let mut spans = vec![Span::styled(prompt_label, palette.text_secondary())];
    let byte_at_col = visible_cursor_split(&visible, cursor_col);
    let (before, after) = visible.split_at(byte_at_col);
    if !before.is_empty() {
        spans.push(Span::styled(before.to_owned(), palette.text_primary()));
    }
    spans.push(Span::styled(
        "│",
        Style::new()
            .fg(palette.fg_primary)
            .add_modifier(Modifier::BOLD),
    ));
    if !after.is_empty() {
        spans.push(Span::styled(after.to_owned(), palette.text_primary()));
    }

    let left_w = u16::try_from(prefix_w + input_budget)
        .unwrap_or(area.width)
        .min(area.width);
    paint_line(buf, area.x, area.y, left_w, &Line::from(spans));

    if show_hint {
        let hint_u16 = u16::try_from(hint_w).unwrap_or(0);
        let hint_x = area.right().saturating_sub(hint_u16);
        paint_line(
            buf,
            hint_x,
            area.y,
            hint_u16,
            &Line::from(Span::styled(hint, palette.text_muted())),
        );
    }

    let cursor_x = area
        .x
        .saturating_add(u16::try_from(prefix_w + cursor_col).unwrap_or(0))
        .min(area.right().saturating_sub(1));
    Position::new(cursor_x, area.y)
}

impl ActionButtonSpec {
    fn width(&self) -> usize {
        self.label.width() + 4
    }
}

const fn action_gap(width: usize) -> usize {
    if width >= 48 { 4 } else { 2 }
}

fn build_action_specs(
    approval: &PendingApprovalItem,
    language: UiLanguage,
    max_width: usize,
    include_details: bool,
) -> Vec<ActionButtonSpec> {
    let has_scopes = !approval.suggested_scopes.is_empty();
    let scope_raw = approval
        .suggested_scopes
        .first()
        .map_or_default(format_approval_scope);
    let scope_cap = if max_width >= 76 { 22 } else { 14 };
    let scope_short = truncate_with_ellipsis(&scope_raw, scope_cap);

    let mut specs: Vec<_> = ApprovalPromptState::choices(has_scopes)
        .iter()
        .copied()
        .filter(|choice| include_details || *choice != ApprovalChoice::InspectDetail)
        .map(|choice| match choice {
            ApprovalChoice::AllowOnce => ActionButtonSpec {
                choice,
                key: "y",
                label: i18n::text(language, "approval-allow").into_owned(),
                event: ApprovalEvent::AllowOnce,
            },
            ApprovalChoice::AllowForSession => ActionButtonSpec {
                choice,
                key: "a",
                label: i18n::format(language, "approval-session", &[("scope", &scope_short)])
                    .into_owned(),
                event: ApprovalEvent::AllowForSession,
            },
            ApprovalChoice::Deny => ActionButtonSpec {
                choice,
                key: "n",
                label: i18n::text(language, "approval-deny").into_owned(),
                event: ApprovalEvent::Deny,
            },
            ApprovalChoice::DenyWithNote => ActionButtonSpec {
                choice,
                key: "r",
                label: i18n::text(language, "approval-note").into_owned(),
                event: ApprovalEvent::BeginDenyNote,
            },
            ApprovalChoice::InspectDetail => ActionButtonSpec {
                choice,
                key: "d",
                label: i18n::text(language, "approval-details").into_owned(),
                event: ApprovalEvent::InspectDetail,
            },
        })
        .collect();
    fit_action_specs(&mut specs, approval, language, max_width);
    specs
}

fn fit_action_specs(
    specs: &mut [ActionButtonSpec],
    approval: &PendingApprovalItem,
    language: UiLanguage,
    max_width: usize,
) {
    let total_width = specs.iter().map(ActionButtonSpec::width).sum::<usize>()
        + specs.len().saturating_sub(1) * action_gap(max_width);
    if total_width <= max_width {
        return;
    }

    if let Some(idx) = specs
        .iter()
        .position(|s| s.choice == ApprovalChoice::AllowForSession)
        && let Some(scope) = approval.suggested_scopes.first()
    {
        let others_w = total_width.saturating_sub(specs[idx].label.width());
        let session_prefix = i18n::format(language, "approval-session", &[("scope", "")]);
        let budget = max_width.saturating_sub(others_w + session_prefix.width());
        if budget >= 5 {
            let short = truncate_with_ellipsis(&format_approval_scope(scope), budget);
            specs[idx].label =
                i18n::format(language, "approval-session", &[("scope", &short)]).into_owned();
        } else {
            specs[idx].label = i18n::text(language, "approval-session-short").into_owned();
        }
    }
}

fn wrapped_payload_lines(approval: &PendingApprovalItem, max_w: usize) -> Vec<String> {
    let raw = approval.args_summary.trim();
    if raw.is_empty() || max_w == 0 {
        return Vec::new();
    }
    let normalized = if approval.tool_name == "shell" {
        raw.strip_prefix("$ ").unwrap_or(raw)
    } else {
        raw
    };
    let mut all = Vec::new();
    for line in normalized.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        all.extend(wrap_plain_text(trimmed, max_w));
    }
    if all.is_empty() {
        return Vec::new();
    }
    let truncated = all.len() > MAX_PAYLOAD_LINES;
    all.truncate(MAX_PAYLOAD_LINES);
    if truncated && let Some(last) = all.last_mut() {
        let clipped = truncate_with_ellipsis(last, max_w.saturating_sub(1));
        *last = if clipped.ends_with('…') {
            clipped
        } else {
            format!("{clipped}…")
        };
    }
    all
}

fn visible_note_slice(text: &str, cursor_byte: usize, width: usize) -> (String, usize) {
    let cursor = cursor_byte.min(text.len());
    let mut start = cursor;
    let mut before_w = 0;
    let reserve_right = usize::from(cursor < text.len() && width > 1) + 1;
    for (idx, ch) in text[..cursor].char_indices().rev() {
        let cw = ch.width().unwrap_or(0);
        if before_w + cw > width.saturating_sub(reserve_right) {
            break;
        }
        before_w += cw;
        start = idx;
    }
    let mut end = start;
    let mut total_w = 0;
    for (off, ch) in text[start..].char_indices() {
        let cw = ch.width().unwrap_or(0);
        if total_w + cw > width.saturating_sub(1) {
            break;
        }
        total_w += cw;
        end = start + off + ch.len_utf8();
    }
    (text[start..end].to_owned(), before_w)
}

fn visible_cursor_split(visible: &str, target_col: usize) -> usize {
    let mut col = 0;
    for (idx, ch) in visible.char_indices() {
        if col >= target_col {
            return idx;
        }
        col += ch.width().unwrap_or(0);
    }
    visible.len()
}
