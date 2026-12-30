//! Model manager nested page rendering and horizontally scrolled input fields.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::i18n::{self, UiText};
use crate::state::store::AppStore;
use crate::state::store::model_menu::{Action, FormField, ModelMenu, OAuthStage, Page, Pending};
use crate::ui::theme::ThemePalette;

use super::providers::{PresetPanel, ProviderPanel};
use super::{
    list_content_area, list_label, paint_list_row, paint_list_search, paint_model_text,
    paint_summary, truncate_with_ellipsis, wrap_plain_text,
};

#[derive(Clone, Copy)]
pub(super) enum ContextTone {
    Normal,
    Success,
    Notice,
}

pub(super) fn model_context_lines(
    menu: &ModelMenu,
    store: &AppStore,
    width: usize,
) -> Vec<(String, ContextTone)> {
    let Some(frame) = menu.pages.last() else {
        return Vec::new();
    };
    let mut context = frame.status.clone();
    if let Some(pending) = &menu.pending {
        context.push(UiText::key(match pending {
            Pending::Save { .. } => "model-saving",
            Pending::Test(_) => "model-testing",
        }));
    }
    context.extend(frame.context(&store.config));
    let language = store.config.language();
    context
        .into_iter()
        .flat_map(|item| {
            let tone = match item.message_id() {
                Some("model-oauth-connected" | "model-oauth-openrouter-ready") => {
                    ContextTone::Success
                }
                Some("model-oauth-unofficial-notice") => ContextTone::Notice,
                _ => ContextTone::Normal,
            };
            wrap_plain_text(&item.display(language), width)
                .into_iter()
                .map(move |line| (line, tone))
        })
        .collect()
}

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "header, form or list and the status line all feed one cursor computation, so reading them in order is clearer"
)]
pub(super) fn render_model_manager(
    buf: &mut Buffer,
    area: Rect,
    menu: &ModelMenu,
    store: &AppStore,
    palette: &ThemePalette,
) -> Option<Position> {
    let frame = menu.pages.last()?;
    if matches!(frame.page, Page::Manage) {
        let panel = ProviderPanel::new(&store.config, &frame.picker, area.width, area.height);
        return Some(panel.render(buf, area, palette));
    }
    if matches!(frame.page, Page::Presets) {
        let panel = PresetPanel::new(&store.config, &frame.picker);
        return Some(panel.render(buf, area, palette));
    }
    let language = store.config.language();
    let inner = list_content_area(area);
    let title = i18n::text(language, frame.title());
    paint_model_text(
        buf,
        inner,
        inner.y,
        &title,
        palette.text_primary().add_modifier(Modifier::BOLD),
    );
    let mut cursor = frame.search().then(|| {
        let placeholder = if matches!(frame.page, Page::Presets) {
            i18n::text(language, "model-search-providers")
        } else {
            Cow::Borrowed("")
        };
        paint_list_search(buf, inner, &frame.picker.query, &placeholder, palette)
    });
    let header_rows = 1 + u16::from(cursor.is_some());
    let mut y = inner.y + header_rows;
    let bottom = inner.bottom() - u16::from(inner.height >= header_rows + 2);
    let rows = frame.rows(&store.config);
    let min_list_rows = rows.len().min(3);
    let context_rows = usize::from(bottom.saturating_sub(y)).saturating_sub(min_list_rows);
    for (line, tone) in model_context_lines(menu, store, usize::from(inner.width))
        .into_iter()
        .take(context_rows)
    {
        let style = match tone {
            ContextTone::Success => Style::new().fg(palette.accent_success),
            ContextTone::Notice => Style::new().fg(palette.accent_approval),
            ContextTone::Normal => palette.text_secondary(),
        };
        paint_model_text(buf, inner, y, &line, style);
        y += 1;
    }
    let selected = frame.picker.selected.min(rows.len().saturating_sub(1));
    let available = usize::from(bottom.saturating_sub(y));
    if matches!(frame.page, Page::Presets) && rows.len() > available {
        let position = format!("{} / {}", selected + 1, rows.len());
        paint_summary(buf, inner, title.width(), &position, palette);
    }
    let start = selected.saturating_add(1).saturating_sub(available);
    for (offset, row) in rows.iter().skip(start).take(available).enumerate() {
        let line_y = y.saturating_add(u16::try_from(offset).unwrap_or(0));
        let is_selected = start + offset == selected;
        let mut text = row.title.display(language).into_owned();
        if let Some(detail) = &row.detail {
            text.push_str("  ·  ");
            text.push_str(&detail.display(language));
        }
        if let Some((input, cursor_byte)) = &row.input {
            let row_width = usize::from(inner.width);
            let prefix_budget = row_width.saturating_sub(4);
            if text.width() > prefix_budget {
                text = truncate_with_ellipsis(&text, prefix_budget);
            }
            text.push_str("  [");
            let prefix_width = text.width();
            let is_oauth_callback =
                matches!(row.action, Some(Action::Field(FormField::OAuthCallback)));
            let input_width = if is_oauth_callback {
                row_width.saturating_sub(prefix_width + 1)
            } else {
                row_width.saturating_sub(prefix_width + 1).min(24)
            };
            let mut display_input = input.clone();
            if is_selected && input_width > 0 {
                display_input.insert(*cursor_byte, '│');
            }
            let (visible, cursor_column) =
                visible_model_input(&display_input, *cursor_byte, input_width);
            text.push_str(&visible);
            text.push_str(&" ".repeat(input_width.saturating_sub(visible.width())));
            text.push(']');
            if is_selected && input_width > 0 {
                let x = usize::from(inner.x) + prefix_width + cursor_column;
                if x < usize::from(inner.right()) {
                    cursor = Some(Position::new(u16::try_from(x).unwrap_or(inner.x), line_y));
                }
            }
        }
        let style = if row.action.is_some() {
            list_label(is_selected, palette)
        } else {
            palette.text_muted()
        };
        paint_list_row(
            buf,
            Rect::new(area.x, line_y, area.width, 1),
            Span::styled(text, style),
            is_selected,
            palette,
        );
    }
    let hint = if matches!(menu.pending, Some(Pending::Test(_))) {
        i18n::text(language, "model-pending-help")
    } else if menu.pending.is_some() {
        i18n::text(language, "model-saving")
    } else if matches!(frame.page, Page::Role(_) | Page::Thinking(_)) {
        i18n::text(language, "model-choice-help")
    } else if matches!(
        &frame.page,
        Page::OAuthLogin(login) if matches!(login.stage, OAuthStage::DeviceCode { .. })
    ) {
        i18n::text(language, "model-oauth-device-help")
    } else if matches!(
        &frame.page,
        Page::OAuthLogin(login) if matches!(login.stage, OAuthStage::Waiting { .. })
    ) {
        if matches!(
            rows.get(selected).and_then(|row| row.action.as_ref()),
            Some(Action::Field(FormField::OAuthCallback))
        ) {
            i18n::text(language, "model-oauth-callback-help")
        } else {
            i18n::text(language, "model-oauth-help")
        }
    } else if rows.get(selected).is_some_and(|row| row.input.is_some()) {
        i18n::text(language, "model-form-help")
    } else if let Page::Models {
        selected: picked, ..
    } = &frame.page
    {
        if picked.is_empty() {
            i18n::text(language, "model-multiselect-help")
        } else {
            i18n::format(
                language,
                "model-multiselect-selected-help",
                &[("count", &picked.len().to_string())],
            )
        }
    } else {
        i18n::text(language, "picker-help")
    };
    if bottom < inner.bottom() {
        paint_model_text(buf, inner, bottom, &hint, palette.text_muted());
    }
    cursor
}

fn visible_model_input(input: &str, cursor: usize, width: usize) -> (String, usize) {
    let mut start = cursor;
    let mut before_width = 0;
    let remaining_width = if input[cursor..].chars().nth(1).is_some() && width > 1 {
        2
    } else {
        1
    };
    for (index, ch) in input[..cursor].char_indices().rev() {
        let char_width = ch.width().unwrap_or_default();
        if before_width + char_width > width.saturating_sub(remaining_width) {
            break;
        }
        before_width += char_width;
        start = index;
    }
    let mut end = start;
    let mut visible_width = 0;
    for (offset, ch) in input[start..].char_indices() {
        let char_width = ch.width().unwrap_or_default();
        if visible_width + char_width > width {
            break;
        }
        visible_width += char_width;
        end = start + offset + ch.len_utf8();
    }
    (input[start..end].to_owned(), before_width)
}
