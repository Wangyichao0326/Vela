//! Picker lists, confirmation dialogs, and detail previews.

mod models;
mod providers;

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::UiLanguage;
use crate::contracts::{HitTarget, RectArea, SessionChoice};
use crate::i18n::{self, UiText};
use crate::state::store::config::{POLICY_MODES, policy_mode_label};
use crate::state::store::extensions::{Entry, Section};
use crate::state::store::model_menu::{Action, FormField, ModelMenu, OAuthStage, Page, Pending};
use crate::state::store::ui_view::{SessionDialog, SessionDialogMode, SessionDialogTarget};
use crate::state::store::{ActiveOverlay, AppStore, DetailSource, PickerState, SessionActivity};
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
use models::ModelPanel;
use providers::{PresetPanel, ProviderPanel};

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

struct SessionPanel<'a> {
    dialog: &'a SessionDialog,
    action: Cow<'static, str>,
    subject: Cow<'a, str>,
    workspace: Cow<'a, str>,
    warning: Vec<Line<'static>>,
    language: UiLanguage,
}

impl<'a> SessionPanel<'a> {
    fn new(dialog: &'a SessionDialog, store: &'a AppStore, width: u16) -> Self {
        let language = store.config.language();
        let (action, subject, workspace, warning) = match &dialog.target {
            SessionDialogTarget::Single { session_id, mode } => {
                let (entries, action, warning) = match mode {
                    SessionDialogMode::Purge => (
                        &store.ui_view.sidebar.trash.entries,
                        "session-purge-action",
                        "session-purge-warning",
                    ),
                    SessionDialogMode::Discard => (
                        &store.sessions.summaries,
                        "session-draft-discard",
                        "session-draft-warning",
                    ),
                };
                let meta = entries.iter().find(|meta| &meta.session_id == session_id);
                let name = meta
                    .and_then(|meta| meta.title.as_deref())
                    .unwrap_or(session_id.as_str());
                let workspace =
                    meta.map_or_default(|meta| meta.working_directory.to_string_lossy());
                (action, Cow::Borrowed(name), workspace, warning)
            }
            SessionDialogTarget::EmptyTrash { sessions } => (
                "session-empty-trash",
                i18n::format(
                    language,
                    "session-empty-trash-count",
                    &[("count", &sessions.len().to_string())],
                ),
                store.effective_working_directory().to_string_lossy(),
                "session-empty-trash-warning",
            ),
        };
        let warning = wrap_styled_spans(
            &[Span::raw(i18n::text(language, warning))],
            usize::from(width).saturating_sub(COMMAND_PREFIX_WIDTH),
            None,
            None,
        );
        Self {
            dialog,
            action: i18n::text(language, action),
            subject,
            workspace,
            warning,
            language,
        }
    }

    fn render_choices(
        &self,
        buf: &mut Buffer,
        area: Rect,
        palette: &ThemePalette,
    ) -> Vec<(RectArea, HitTarget)> {
        let inner = list_content_area(area);
        let choices = self.dialog.choices();
        let mut y = area.y;
        let mut hits = Vec::with_capacity(choices.len());
        for (idx, &choice) in choices.iter().enumerate() {
            let selected = idx == self.dialog.selected;
            let mut style = list_label(selected, palette);
            let label = if choice == SessionChoice::Cancel {
                i18n::text(self.language, "session-action-cancel")
            } else {
                style = style.fg(palette.accent_error);
                Cow::Borrowed(self.action.as_ref())
            };
            let row = Rect::new(area.x, y, area.width, 1);
            paint_list_row(
                buf,
                row,
                Span::styled(label.as_ref(), style),
                selected,
                palette,
            );
            let target = match &self.dialog.target {
                SessionDialogTarget::Single { session_id, .. } => {
                    HitTarget::SessionChoice(session_id.clone(), choice)
                }
                SessionDialogTarget::EmptyTrash { .. } => HitTarget::EmptyTrashChoice(choice),
            };
            // Only the rail and visible label are clickable, never the trailing blank space.
            let width = u16::try_from(label.width())
                .unwrap_or(u16::MAX)
                .min(inner.width);
            hits.push((
                rect_to_area(Rect::new(inner.x - 2, y, width + 2, 1)),
                target,
            ));
            y += 1;
        }
        if y < inner.bottom() {
            paint_model_text(
                buf,
                inner,
                y,
                &i18n::text(self.language, "session-action-help"),
                palette.text_muted(),
            );
        }
        hits
    }

    fn render(
        mut self,
        buf: &mut Buffer,
        area: Rect,
        palette: &ThemePalette,
    ) -> Vec<(RectArea, HitTarget)> {
        let inner = list_content_area(area);
        let choices = self.dialog.choices();
        let header = usize::from(area.height).saturating_sub(choices.len());
        // Keep the target visible alongside the warning on short terminals.
        if self.warning.len() >= header {
            self.warning = vec![Line::from(i18n::text(
                self.language,
                "session-action-warning-short",
            ))];
        }
        let extra = header.saturating_sub(self.warning.len());
        let mut y = inner.y;
        if extra >= 2 {
            paint_model_text(
                buf,
                inner,
                y,
                &self.action,
                palette.text_primary().add_modifier(Modifier::BOLD),
            );
            y += 1;
        }
        if extra >= 1 {
            paint_model_text(buf, inner, y, &self.subject, palette.text_secondary());
            y += 1;
        }
        if extra >= 3 {
            paint_model_text(buf, inner, y, &self.workspace, palette.text_muted());
            y += 1;
        }
        for line in self.warning.drain(..) {
            paint_line(
                buf,
                inner.x,
                y,
                inner.width,
                &line.style(Style::new().fg(palette.accent_error)),
            );
            y += 1;
        }

        let rows = Rect::new(area.x, y, area.width, area.bottom() - y);
        self.render_choices(buf, rows, palette)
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

fn model_context_lines(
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

#[derive(Clone, Copy)]
enum ContextTone {
    Normal,
    Success,
    Notice,
}

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "header, form or list and the status line all feed one cursor computation, so reading them in order is clearer"
)]
fn render_model_manager(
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
    } else if matches!(frame.page, Page::Thinking(_)) {
        i18n::text(language, "model-thinking-help")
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

fn render_detail_preview(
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

struct ExtensionPicker<'a> {
    header: String,
    placeholder: Cow<'static, str>,
    query: &'a str,
    rows: Vec<(String, &'a str, String)>,
    focused: usize,
    message: Option<Cow<'static, str>>,
}

impl<'a> ExtensionPicker<'a> {
    fn new(store: &'a AppStore, section: Section, picker: &'a PickerState, height: u16) -> Self {
        let lang = store.config.language();
        let matches: Vec<_> = store
            .config
            .extensions
            .matches(section, &picker.query)
            .collect();
        let (title, empty) = extension_title(section);
        let message = if matches.is_empty() {
            Some(if picker.query.is_empty() {
                empty
            } else {
                "completion-empty"
            })
        } else if height >= 4 {
            Some(match section {
                Section::Health => "mcp-health-hint",
                Section::Prompts => "mcp-prompts-hint",
                Section::Diagnostics | Section::SkillInfo => "skills-doctor-hint",
                Section::Servers => "mcp-tools-title",
                _ => "extension-insert",
            })
        } else {
            None
        };
        let visible = usize::from(height.saturating_sub(2 + u16::from(message.is_some())));
        let focused = picker.selected.min(matches.len().saturating_sub(1));
        let first = (focused + 1).saturating_sub(visible);
        Self {
            header: format!("{}  {}", i18n::text(lang, title), matches.len()),
            placeholder: i18n::text(lang, "extension-filter"),
            query: &picker.query,
            rows: matches
                .into_iter()
                .skip(first)
                .take(visible)
                .map(|row| extension_labels(row, section, lang))
                .collect(),
            focused: focused.saturating_sub(first),
            message: message.map(|key| i18n::text(lang, key)),
        }
    }

    // Mirror the two spaces before the rail, or the entire gutter when there is no rail.
    fn right_padding(&self) -> u16 {
        if self.rows.is_empty() { 4 } else { 2 }
    }

    fn size(&self, max_width: u16) -> (u16, u16) {
        let search = if self.query.is_empty() {
            2 + self.placeholder.width()
        } else {
            3 + self.query.width() // prompt and cursor
        };
        let mut width = self.header.width().max(search);
        if let Some(message) = &self.message {
            width = width.max(message.width());
        }
        for (name, detail, status) in &self.rows {
            width = width.max(name.width() + column_width(detail) + column_width(status));
        }
        let padded = COMMAND_PREFIX_WIDTH + width + usize::from(self.right_padding());
        let height = 2 + self.rows.len() + usize::from(self.message.is_some());
        (
            u16::try_from(padded)
                .unwrap_or(max_width)
                .max(16)
                .min(max_width),
            u16::try_from(height).unwrap_or(u16::MAX),
        )
    }

    fn render(self, buf: &mut Buffer, mut area: Rect, palette: &ThemePalette) -> Position {
        area.width = area.width.saturating_sub(self.right_padding());
        let inner = list_content_area(area);
        paint_model_text(
            buf,
            inner,
            inner.y,
            &self.header,
            palette.text_primary().add_modifier(Modifier::BOLD),
        );
        let cursor = paint_list_search(buf, inner, self.query, &self.placeholder, palette);
        let width = usize::from(inner.width);
        for (i, (name, detail, status)) in self.rows.into_iter().enumerate() {
            let y = inner.y + 2 + u16::try_from(i).unwrap_or(0);
            let remaining = width.saturating_sub(name.width() + 2);
            let status = truncate_with_ellipsis(&status, remaining.max(width / 2));
            let detail =
                truncate_with_ellipsis(detail, remaining.saturating_sub(column_width(&status)));
            paint_picker_columns(
                buf,
                Rect::new(area.x, y, area.width, 1),
                (&name, detail, status),
                i == self.focused,
                palette,
            );
        }
        if let Some(message) = self.message {
            paint_model_text(
                buf,
                inner,
                inner.bottom() - 1,
                &message,
                palette.text_muted(),
            );
        }
        cursor
    }
}

fn extension_title(section: Section) -> (&'static str, &'static str) {
    match section {
        Section::Skills => ("skills-title", "skills-empty"),
        Section::SkillInfo => ("skills-info-title", "skills-empty"),
        Section::Diagnostics => ("skills-doctor-title", "skills-doctor-empty"),
        Section::Servers => ("mcp-title", "mcp-empty"),
        Section::Tools => ("mcp-tools-title", "mcp-tools-empty"),
        Section::Health => ("mcp-health-title", "mcp-empty"),
        Section::Prompts => ("mcp-prompts-title", "mcp-prompts-empty"),
        Section::Resources => ("mcp-resources-title", "mcp-resources-empty"),
        Section::Rendering => ("mcp-prompts-title", "mcp-rendering"),
    }
}

fn extension_labels(row: &Entry, section: Section, lang: UiLanguage) -> (String, &str, String) {
    use vela_core::McpServerState;
    let status = match row.status {
        Some(McpServerState::Online) => {
            format!("{} · {}", i18n::text(lang, "mcp-online"), row.description)
        }
        Some(McpServerState::Offline) => i18n::text(lang, "mcp-offline").to_string(),
        Some(McpServerState::Connecting) => i18n::text(lang, "mcp-connecting").to_string(),
        Some(McpServerState::Disabled) => i18n::text(lang, "mcp-disabled").to_string(),
        None => String::new(),
    };
    if section == Section::Health {
        let label = if row.status == Some(McpServerState::Online) {
            i18n::text(lang, "mcp-online").to_string()
        } else {
            status
        };
        return (
            format!("{} · {label}", row.name),
            &row.description,
            String::new(),
        );
    }
    if matches!(section, Section::Diagnostics | Section::SkillInfo) {
        let path = std::path::Path::new(&row.name);
        let name = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&row.name);
        return (format!("{name} · {}", row.description), &row.name, status);
    }
    let label = if section == Section::Skills {
        format!("${}", row.name)
    } else {
        row.name.clone()
    };
    let desc = if row.status.is_some() {
        ""
    } else {
        &row.description
    };
    (label, desc, status)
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
    assert!(cursor.is_some_and(|pos| pos.y == 1 && pos.x < w));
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
