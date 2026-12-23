//! Shared completion popup and modal overlay layout.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::config::{CompletionKeymapConfig, UiLanguage};
use crate::contracts::HitTarget;
use crate::i18n;
use crate::state::store::{
    ActiveOverlay, AppStore, CompletionState, MAX_COMPLETION_VISIBLE, SessionActivity,
};
use crate::ui::theme::apply_dim_scrim;
use crate::ui::widgets::overlays::{
    CompletionRenderCtx, command_panel_size, compact_picker_size, desired_completion_width,
    is_list_overlay, render_completion_popup, render_modal,
};
use crate::ui::widgets::{fill_surface, paint_line, rect_to_area};

use super::SceneCtx;

pub(super) const MIN_MODAL_HEIGHT: u16 = 5;

pub(super) fn centered_completion_rect(
    area: Rect,
    max_width: u16,
    completion: &CompletionState,
    language: UiLanguage,
) -> Rect {
    let width = desired_completion_width(completion, language, max_width.min(area.width));
    let x = area.x + (area.width - width) / 2;
    Rect::new(x, area.y, width, area.height)
}

pub(super) fn render_completion(
    buf: &mut Buffer,
    mut area: Rect,
    completion: &CompletionState,
    activity: Option<&SessionActivity>,
    ctx: &mut SceneCtx<'_>,
) {
    ctx.hit_map
        .push(rect_to_area(area), HitTarget::CompletionPopup);
    if completion.is_file_picker() && area.height > 1 {
        let language = ctx.store.config.language();
        let mut header = Line::from(vec![
            Span::raw("    "),
            Span::styled(
                i18n::text(language, "completion-open-file"),
                ctx.palette.text_primary(),
            ),
            Span::styled(
                format!("  {}/{}", completion.selected + 1, completion.items.len()),
                ctx.palette.text_muted(),
            ),
        ]);
        let help = Span::styled(
            i18n::text(language, "session-action-help"),
            ctx.palette.text_muted(),
        );
        // The header floats over the timeline, so it needs its own opaque row.
        fill_surface(
            buf,
            Rect::new(area.x, area.y, area.width, 1),
            Style::new().bg(ctx.palette.bg),
        );
        let gap = usize::from(area.width).saturating_sub(header.width() + help.width() + 2);
        if gap >= 2
            && ctx.store.config.tui_config.input.keymap.completion
                == CompletionKeymapConfig::default()
        {
            header.push_span(" ".repeat(gap));
            header.push_span(help);
        }
        paint_line(buf, area.x, area.y, area.width, &header);
        area.y += 1;
        area.height -= 1;
    }
    let max_vis = usize::from(area.height).min(MAX_COMPLETION_VISIBLE);
    let fx = ctx.visual.step_completion_fx(
        completion,
        max_vis,
        ctx.store.config.tui_config.ui.animations,
        ctx.now,
    );
    let item_hits = render_completion_popup(
        buf,
        area,
        &CompletionRenderCtx {
            completion,
            language: ctx.store.config.language(),
            palette: ctx.palette,
            activity,
            fx,
        },
    );
    for (row_area, idx) in item_hits {
        ctx.hit_map.push(row_area, HitTarget::CompletionItem(idx));
    }
}

/// Sizes an overlay above the workspace divider or centered on the welcome screen.
pub(super) fn overlay_rect(
    area: Rect,
    popup_area: Option<Rect>,
    overlay: &ActiveOverlay,
    store: &AppStore,
) -> Option<Rect> {
    if area.width < 20 || area.height < 8 {
        return None;
    }

    let min_height = if is_list_overlay(overlay) {
        3
    } else {
        MIN_MODAL_HEIGHT
    };
    let bounds = popup_area.map_or(area, |bounds| {
        let height_with_header = bounds.bottom().saturating_sub(area.y);
        if bounds.height < min_height && height_with_header >= min_height {
            Rect::new(bounds.x, area.y, bounds.width, height_with_header)
        } else {
            bounds
        }
    });
    // Use the reading column for width and cap height at the divider after sizing the content.
    let sizing_area = Rect::new(
        area.x,
        area.y,
        area.width.min(bounds.width.saturating_add(2)),
        area.height,
    );
    let (width, height) = command_panel_size(overlay, store.config.language(), sizing_area)
        .or_else(|| compact_picker_size(overlay, store, sizing_area, bounds.height))
        .unwrap_or_else(|| default_modal_size(sizing_area));
    let modal_w = width.min(bounds.width);
    let modal_h = height.min(bounds.height);
    if modal_w < 16 || modal_h < min_height {
        return None;
    }
    let modal_x = bounds.x + (bounds.width - modal_w) / 2;
    let modal_y = if popup_area.is_some() {
        bounds.bottom() - modal_h
    } else {
        bounds.y + (bounds.height - modal_h) / 2
    };
    Some(Rect::new(modal_x, modal_y, modal_w, modal_h))
}

pub(super) fn render_overlay_layer(
    buf: &mut Buffer,
    area: Rect,
    modal_rect: Rect,
    overlay: &ActiveOverlay,
    ctx: &mut SceneCtx<'_>,
) -> Option<Position> {
    if !is_list_overlay(overlay) {
        apply_dim_scrim(buf, area, ctx.palette);
    }
    ctx.hit_map
        .push(rect_to_area(area), HitTarget::ModalBackdrop);
    ctx.hit_map
        .push(rect_to_area(modal_rect), HitTarget::OverlayBody);
    let (cursor_pos, overlay_max, hits) =
        render_modal(buf, modal_rect, ctx.store, overlay, ctx.palette);
    for (rect, target) in hits {
        ctx.hit_map.push(rect, target);
    }
    ctx.hit_map.scroll_extents_mut().overlay = overlay_max;
    cursor_pos
}

fn default_modal_size(area: Rect) -> (u16, u16) {
    let width = u16::try_from((usize::from(area.width) * 74 / 100).clamp(32, 96))
        .unwrap_or(area.width)
        .min(area.width.saturating_sub(4));
    let height = u16::try_from((usize::from(area.height) * 68 / 100).clamp(10, 30))
        .unwrap_or(area.height)
        .min(area.height.saturating_sub(4));
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PickerState;
    use crate::state::store::extensions::{Entry, Section};
    use crate::ui::theme::{ColorDepth, ThemePalette};
    use unicode_width::UnicodeWidthStr;

    fn render_picker(
        store: &AppStore,
        overlay: &ActiveOverlay,
        width: u16,
        bounds: Option<Rect>,
    ) -> (Buffer, Rect, Position) {
        let area = Rect::new(0, 0, width, 39);
        let rect = overlay_rect(area, bounds, overlay, store).unwrap_or_default();
        let mut buf = Buffer::empty(area);
        let palette = ThemePalette::new(ColorDepth::TrueColor);
        let (cursor, _, _) = render_modal(&mut buf, rect, store, overlay, &palette);
        (buf, rect, cursor.unwrap_or_default())
    }

    fn assert_centered(buf: &Buffer, y: u16, expected: &str) {
        let mut text = String::new();
        let mut x = 0;
        while x < buf.area.width {
            let symbol = buf[(x, y)].symbol();
            text.push_str(symbol);
            x += u16::try_from(symbol.width()).unwrap_or(1).max(1);
        }
        let left = text.len() - text.trim_start().len();
        let right = text.len() - text.trim_end().len();
        assert!(left.abs_diff(right) <= 1, "{text:?}");
        assert_eq!(text.trim(), expected);
    }

    #[test]
    fn extension_empty_state_and_filtered_results_recenter_on_resize() {
        let store = AppStore::default();
        for (section, query, message) in [
            (Section::Servers, "", "No MCP servers configured"),
            (Section::Skills, "空", "(no matches)"),
        ] {
            let overlay = ActiveOverlay::Extensions {
                section,
                picker: PickerState {
                    query: query.into(),
                    selected: 0,
                },
            };
            for width in [75, 140] {
                let (buf, rect, cursor) = render_picker(&store, &overlay, width, None);
                assert_eq!((rect.y, rect.height), (18, 3));
                assert_centered(&buf, rect.y + 2, message);
                assert_eq!(usize::from(cursor.x - rect.x), 6 + query.width());
            }
        }
    }

    #[test]
    fn skill_description_uses_free_columns_and_shrinks_with_the_window() {
        let mut store = AppStore::default();
        store.config.extensions.skills = vec![Entry {
            name: "shuorenhua".into(),
            description: "按用户要求审稿或去 AI 味".into(),
            status: None,
            insert: None,
        }]
        .into();
        let overlay = ActiveOverlay::Extensions {
            section: Section::Skills,
            picker: PickerState::default(),
        };
        let (buf, rect, _) = render_picker(&store, &overlay, 140, None);
        assert_eq!(rect.height, 4);
        assert_centered(&buf, rect.y + 2, "┃ $shuorenhua  按用户要求审稿或去 AI 味");
        let (buf, rect, _) = render_picker(&store, &overlay, 31, None);
        assert_centered(&buf, rect.y + 2, "┃ $shuorenhua  按用户要…");
    }

    #[test]
    fn short_workspace_measures_only_the_visible_mcp_server_and_status() {
        let mut store = AppStore::default();
        let server = |name: &str| Entry {
            name: name.into(),
            description: "2 tools".into(),
            status: Some(vela_core::McpServerState::Online),
            insert: None,
        };
        store.config.extensions.servers = vec![
            server("long-server-name-outside-the-window"),
            server("docs"),
        ]
        .into();
        let overlay = ActiveOverlay::Extensions {
            section: Section::Servers,
            picker: PickerState {
                selected: 1,
                ..PickerState::default()
            },
        };
        let bounds = Rect::new(20, 1, 60, 3);
        let (buf, rect, _) = render_picker(&store, &overlay, 100, Some(bounds));
        assert_eq!(rect.bottom(), bounds.bottom());
        assert_centered(&buf, rect.y + 2, "┃ docs  Online · 2 tools");
    }
}
