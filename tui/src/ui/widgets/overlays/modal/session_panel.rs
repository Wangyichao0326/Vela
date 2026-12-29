//! Session confirmation dialog for discarding drafts or purging trashed sessions.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::contracts::{HitTarget, RectArea, SessionChoice};
use crate::i18n;
use crate::state::store::AppStore;
use crate::state::store::ui_view::{SessionDialog, SessionDialogMode, SessionDialogTarget};
use crate::ui::theme::ThemePalette;

use super::{
    COMMAND_PREFIX_WIDTH, list_content_area, list_label, paint_line, paint_list_row,
    paint_model_text, rect_to_area, wrap_styled_spans,
};

pub(super) struct SessionPanel<'a> {
    dialog: &'a SessionDialog,
    action: Cow<'static, str>,
    subject: Cow<'a, str>,
    workspace: Cow<'a, str>,
    pub(super) warning: Vec<Line<'static>>,
    language: UiLanguage,
}

impl<'a> SessionPanel<'a> {
    pub(super) fn new(dialog: &'a SessionDialog, store: &'a AppStore, width: u16) -> Self {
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

    pub(super) fn render(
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
