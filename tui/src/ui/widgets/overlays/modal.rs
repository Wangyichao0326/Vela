//! Picker lists, confirmation dialogs, and detail previews.

mod extensions;
mod model_manager;
mod models;
mod preview;
mod providers;
mod session_panel;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::contracts::{HitTarget, RectArea};
use crate::i18n;
use crate::state::store::config::{POLICY_MODES, policy_mode_label};
use crate::state::store::model_menu::Page;
use crate::state::store::{ActiveOverlay, AppStore};
use crate::ui::theme::ThemePalette;

use super::super::composer::render_modal_approval_actions;
use super::super::markdown::{
    style_diff_or_preview_line, truncate_with_ellipsis, wrap_plain_text, wrap_styled_spans,
};
use super::super::{fill_surface, paint_line, rect_to_area};
use super::command_panel::CommandPanel;
use super::{
    COMMAND_PREFIX_WIDTH, is_list_overlay, list_content_area, list_label, list_rail,
    paint_list_search, paint_list_surface,
};
use extensions::ExtensionPicker;
use model_manager::{model_context_lines, render_model_manager};
use models::ModelPanel;
use preview::render_detail_preview;
use providers::{PresetPanel, ProviderPanel};
use session_panel::SessionPanel;

pub(crate) fn compact_picker_size(
    overlay: &ActiveOverlay,
    store: &AppStore,
    area: Rect,
    available_height: u16,
) -> Option<(u16, u16)> {
    if matches!(overlay, ActiveOverlay::PolicyPicker { .. }) {
        return Some((
            48.min(area.width.saturating_sub(2)),
            5.min(area.height.saturating_sub(1)),
        ));
    }
    let width = 68.min(area.width.saturating_sub(2));
    let height_limit = area.height.saturating_sub(2).min(24).min(available_height);
    let (rows, header) = match overlay {
        ActiveOverlay::Extensions { section, picker } => {
            let panel = ExtensionPicker::new(store, *section, picker, height_limit);
            return Some(panel.size(width));
        }
        ActiveOverlay::SessionActions(dialog) => {
            let panel = SessionPanel::new(dialog, store, width);
            (dialog.choices().len(), 3 + panel.warning.len())
        }
        ActiveOverlay::ModelPicker { picker } => {
            let panel = ModelPanel::new(&store.config, picker);
            return Some((width, panel.height().min(height_limit)));
        }
        ActiveOverlay::ModelManager(menu) => {
            let frame = menu.pages.last()?;
            if matches!(frame.page, Page::Manage) {
                let panel = ProviderPanel::new(&store.config, &frame.picker, width, height_limit);
                return Some((width, panel.height().min(height_limit)));
            }
            if matches!(frame.page, Page::Presets) {
                let panel = PresetPanel::new(&store.config, &frame.picker);
                return Some((width, panel.height().min(height_limit)));
            }
            let text_width = usize::from(width).saturating_sub(COMMAND_PREFIX_WIDTH);
            let context = model_context_lines(menu, store, text_width);
            (
                frame.rows(&store.config).len().max(1) + context.len(),
                1 + usize::from(frame.search()),
            )
        }
        _ => return None,
    };
    let height = u16::try_from(rows.saturating_add(header + 1))
        .unwrap_or(u16::MAX)
        .min(height_limit);
    Some((width, height))
}

/// Renders the active modal overlay into `modal_area` sized by the scene layout.
///
/// Returns the active query cursor, scroll extent, and modal button hit regions.
pub(crate) fn render_modal(
    buf: &mut Buffer,
    modal_area: Rect,
    store: &AppStore,
    overlay: &ActiveOverlay,
    palette: &ThemePalette,
) -> (Option<Position>, Option<usize>, Vec<(RectArea, HitTarget)>) {
    if is_list_overlay(overlay) {
        paint_list_surface(buf, modal_area, palette);
    } else {
        fill_surface(buf, modal_area, Style::new().bg(palette.surface_overlay));
    }

    let inner = Rect::new(
        modal_area.x.saturating_add(2),
        modal_area.y.saturating_add(1),
        modal_area.width.saturating_sub(4),
        modal_area.height.saturating_sub(2),
    );

    let (cursor, scroll_extent) = match overlay {
        ActiveOverlay::Extensions { section, picker } => {
            let panel = ExtensionPicker::new(store, *section, picker, modal_area.height);
            (Some(panel.render(buf, modal_area, palette)), None)
        }
        ActiveOverlay::CommandPalette {
            picker,
            matched_commands,
        } => {
            CommandPanel::Palette(picker, matched_commands).render(buf, modal_area, store, palette)
        }
        ActiveOverlay::ModelPicker { picker } => {
            let panel = ModelPanel::new(&store.config, picker);
            (Some(panel.render(buf, modal_area, palette)), None)
        }
        ActiveOverlay::ModelManager(menu) => (
            render_model_manager(buf, modal_area, menu, store, palette),
            None,
        ),
        ActiveOverlay::PolicyPicker { selected } => {
            render_policy_picker(buf, modal_area, *selected, store, palette);
            (None, None)
        }
        ActiveOverlay::SessionActions(dialog) => {
            return (
                None,
                None,
                SessionPanel::new(dialog, store, modal_area.width).render(buf, modal_area, palette),
            );
        }
        ActiveOverlay::DetailPreview { .. } => {
            let (max, hits) = render_detail_preview(buf, inner, overlay, store, palette);
            return (None, max, hits);
        }
        ActiveOverlay::Help { scroll_offset } => {
            CommandPanel::Help(*scroll_offset).render(buf, modal_area, store, palette)
        }
    };
    (cursor, scroll_extent, Vec::new())
}

fn render_policy_picker(
    buf: &mut Buffer,
    area: Rect,
    selected: usize,
    store: &AppStore,
    palette: &ThemePalette,
) {
    let language = store.config.language();
    let current = store.config.policy_mode();
    let current_label = i18n::text(language, "picker-current");
    let inner = list_content_area(area);
    let show_title = area.height > 3;
    if show_title {
        paint_model_text(
            buf,
            inner,
            inner.y,
            &i18n::text(language, "policy-picker-title"),
            palette.text_primary().add_modifier(Modifier::BOLD),
        );
    }
    for (row, mode) in POLICY_MODES.into_iter().enumerate() {
        let y = area.y + u16::from(show_title) + u16::try_from(row).unwrap_or(0);
        let label = i18n::text(language, policy_mode_label(mode));
        let status = if mode == current {
            current_label.as_ref()
        } else {
            ""
        };
        paint_picker_row(
            buf,
            Rect::new(area.x, y, area.width, 1),
            (&label, "", status),
            selected == row,
            palette,
        );
    }
    if inner.height >= 5 {
        paint_model_text(
            buf,
            inner,
            inner.bottom() - 1,
            &i18n::text(language, "picker-help"),
            palette.text_muted(),
        );
    }
}

/// Optional metadata never crowds the search cursor or clips an action label.
fn paint_summary(buf: &mut Buffer, row: Rect, used: usize, text: &str, palette: &ThemePalette) {
    let width = text.width();
    if width > 0 && used + 2 + width <= usize::from(row.width) {
        let width = u16::try_from(width).unwrap_or_default();
        buf.set_string(row.right() - width, row.y, text, palette.text_muted());
    }
}

fn paint_model_tabs(
    buf: &mut Buffer,
    area: Rect,
    providers: bool,
    language: UiLanguage,
    palette: &ThemePalette,
) {
    let labels = [
        i18n::text(language, "model-switch-tab"),
        i18n::text(language, "model-providers-tab"),
    ];
    let tab_style = |active| list_label(active, palette);
    let width = usize::from(area.width);
    let labels_width = labels[0].width() + labels[1].width() + 5;
    let line = if width < labels_width {
        Line::from(vec![
            Span::styled(
                truncate_with_ellipsis(&labels[usize::from(providers)], width.saturating_sub(4)),
                tab_style(true),
            ),
            Span::styled(" Tab", palette.text_secondary()),
        ])
    } else {
        let mut spans = vec![
            Span::styled(labels[0].as_ref(), tab_style(!providers)),
            Span::styled("  ·  ", Style::new().fg(palette.fg_subtle)),
            Span::styled(labels[1].as_ref(), tab_style(providers)),
        ];
        if width >= labels_width + 5 {
            spans.push(Span::raw(" ".repeat(width - labels_width - 3)));
            spans.push(Span::styled("Tab", palette.text_secondary()));
        }
        Line::from(spans)
    };
    paint_line(buf, area.x, area.y, area.width, &line);
}

fn paint_model_text(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    let line = Line::from(Span::styled(
        truncate_with_ellipsis(text, usize::from(area.width)),
        style,
    ));
    paint_line(buf, area.x, y, area.width, &line);
}

fn paint_picker_row(
    buf: &mut Buffer,
    row: Rect,
    (name, detail, status): (&str, &str, &str),
    focused: bool,
    palette: &ThemePalette,
) {
    let width = usize::from(list_content_area(row).width);
    let status = truncate_with_ellipsis(status, width / 2);
    let left = width.saturating_sub(column_width(&status));
    let detail = if left >= 20 {
        truncate_with_ellipsis(detail, left / 3)
    } else {
        String::new()
    };
    paint_picker_columns(buf, row, (name, detail, status), focused, palette);
}

fn column_width(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.width() + 2 }
}

fn paint_picker_columns(
    buf: &mut Buffer,
    row: Rect,
    (name, detail, status): (&str, String, String),
    focused: bool,
    palette: &ThemePalette,
) {
    let mut spans = list_rail(focused, palette);
    let width = usize::from(list_content_area(row).width);
    let detail_width = column_width(&detail);
    let name = truncate_with_ellipsis(
        name,
        width.saturating_sub(column_width(&status) + detail_width),
    );
    let used = name.width() + detail_width;
    spans.push(Span::styled(name, list_label(focused, palette)));
    if !detail.is_empty() {
        spans.push(Span::raw("  "));
        let detail_style = if focused {
            palette.text_primary()
        } else {
            palette.text_muted()
        };
        spans.push(Span::styled(detail, detail_style));
    }
    if !status.is_empty() {
        spans.push(Span::raw(
            " ".repeat(width.saturating_sub(used + status.width())),
        ));
        let status_style = if focused {
            palette.text_secondary()
        } else {
            palette.text_muted()
        };
        spans.push(Span::styled(status, status_style));
    }
    paint_line(buf, row.x, row.y, row.width, &Line::from(spans));
}

fn paint_list_row(
    buf: &mut Buffer,
    area: Rect,
    mut label: Span<'_>,
    selected: bool,
    palette: &ThemePalette,
) {
    let mut spans = list_rail(selected, palette);
    let width = usize::from(list_content_area(area).width);
    if label.width() > width {
        label = Span::styled(truncate_with_ellipsis(&label.content, width), label.style);
    }
    spans.push(label);
    paint_line(buf, area.x, area.y, area.width, &Line::from(spans));
}

#[cfg(test)]
fn render_picker_rows(
    store: &AppStore,
    overlay: &ActiveOverlay,
    width: u16,
    height: u16,
) -> Vec<String> {
    use ratatui::buffer::CellWidth;

    let screen = Rect::new(0, 0, width + 2, 32);
    let (w, h) = compact_picker_size(overlay, store, screen, height).unwrap_or_default();
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    let (cursor, _, _) = render_modal(&mut buf, area, store, overlay, &ThemePalette::default());
    let search_y = match overlay {
        ActiveOverlay::ModelPicker { .. } if h >= 6 && !store.config.models.is_empty() => 3,
        _ => 1,
    };
    assert!(cursor.is_some_and(|pos| pos.y == search_y && pos.x < w));
    let mut rows = Vec::new();
    for y in 0..h {
        let mut text = String::new();
        let mut x = 0;
        while x < w {
            let cell = &buf[(x, y)];
            text.push_str(cell.symbol());
            x += cell.cell_width().max(1);
        }
        rows.push(text.trim_end().to_owned());
    }
    rows
}
