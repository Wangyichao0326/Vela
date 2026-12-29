//! Scrollable detail preview modal for diffs and pending approval payloads.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::contracts::{HitTarget, RectArea};
use crate::i18n;
use crate::state::store::{ActiveOverlay, AppStore, DetailSource, SessionActivity};
use crate::ui::theme::ThemePalette;

use super::{
    paint_line, paint_model_text, render_modal_approval_actions, style_diff_or_preview_line,
    wrap_plain_text,
};

pub(super) fn render_detail_preview(
    buf: &mut Buffer,
    inner: Rect,
    overlay: &ActiveOverlay,
    store: &AppStore,
    palette: &ThemePalette,
) -> (Option<usize>, Vec<(RectArea, HitTarget)>) {
    let ActiveOverlay::DetailPreview {
        title,
        source,
        content,
        scroll_offset,
    } = overlay
    else {
        return (None, Vec::new());
    };
    let language = store.config.language();
    let sub_key = match source {
        DetailSource::PendingApproval { .. } => "detail-approval",
    };
    let pending_approval = matches!(source, DetailSource::PendingApproval { .. })
        .then(|| {
            store
                .sessions
                .active_session_state()
                .and_then(|ws| match &ws.activity {
                    SessionActivity::WaitingApproval { approval, .. } => Some(approval),
                    _ => None,
                })
        })
        .flatten();
    let show_footer = pending_approval.is_some() && inner.height >= 6;
    let sub = if show_footer {
        i18n::text(language, sub_key).into_owned()
    } else {
        format!(
            "{} · {}",
            i18n::text(language, sub_key),
            i18n::text(language, "close-overlay")
        )
    };
    paint_preview_header(buf, inner, &title.display(language), &sub, palette);

    let body_w = usize::from(inner.width).saturating_sub(6).max(10);
    let mut wrapped_lines = Vec::new();
    for raw in content.display(language).split('\n') {
        for seg in wrap_plain_text(raw, body_w) {
            wrapped_lines.push(seg);
        }
    }

    let footer_rows = u16::from(show_footer) * 2;
    let body_y = inner.y + if inner.height < 5 { 2 } else { 3 };
    let list_rows = usize::from(inner.bottom().saturating_sub(body_y + footer_rows));
    let max_offset = wrapped_lines.len().saturating_sub(list_rows);
    let start = (*scroll_offset).min(max_offset);
    for (idx, line_text) in wrapped_lines.iter().skip(start).take(list_rows).enumerate() {
        let line_no = start + idx + 1;
        let styled = style_diff_or_preview_line(line_text, palette);
        let mut spans = vec![Span::styled(
            format!("{line_no:>4} "),
            Style::new()
                .fg(palette.fg_subtle)
                .bg(palette.surface_overlay),
        )];
        spans.extend(styled.spans);
        let y = body_y.saturating_add(u16::try_from(idx).unwrap_or(0));
        paint_line(buf, inner.x, y, inner.width, &Line::from(spans));
    }

    let mut hits = Vec::new();
    if show_footer && let Some(approval) = pending_approval {
        let footer_y = inner.bottom().saturating_sub(1);
        let action_hits = render_modal_approval_actions(
            buf,
            Rect::new(inner.x, footer_y, inner.width, 1),
            approval,
            language,
            palette,
        );
        for (rect, ev) in action_hits {
            hits.push((rect, HitTarget::ApprovalButton(ev)));
        }
    }

    (Some(max_offset), hits)
}

fn paint_preview_header(
    buf: &mut Buffer,
    inner: Rect,
    title: &str,
    subtitle: &str,
    palette: &ThemePalette,
) {
    paint_model_text(
        buf,
        inner,
        inner.y,
        title,
        palette.text_primary().add_modifier(Modifier::BOLD),
    );
    paint_model_text(buf, inner, inner.y + 1, subtitle, palette.text_muted());

    if inner.height >= 5 {
        let rule_y = inner.y.saturating_add(2);
        let w_f = f32::from(inner.width.max(1));
        for col_off in 0..inner.width {
            let falloff = 1.0 - 0.80 * (f32::from(col_off) / w_f);
            let fg = palette.blend_color(palette.surface_overlay, palette.fg_subtle, falloff);
            if let Some(cell) = buf.cell_mut((inner.x.saturating_add(col_off), rule_y)) {
                cell.set_char('─');
                cell.set_fg(fg);
                cell.set_bg(palette.surface_overlay);
            }
        }
    }
}
