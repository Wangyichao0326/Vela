//! Content-sized command lists for the help and command palette modals.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::commands::{CommandId, CommandRegistry, CommandSpec};
use crate::state::store::{ActiveOverlay, AppStore, PickerState, SessionActivity};
use crate::ui::theme::ThemePalette;

use super::super::markdown::truncate_with_ellipsis;
use super::super::paint_line;
use super::{COMMAND_PREFIX_WIDTH, list_content_area, list_label, list_rail, paint_list_search};

const COL_GAP: usize = 2;
const MIN_DESCRIPTION_WIDTH: usize = 16;
const PALETTE_HEADER_ROWS: u16 = 2;
const HELP_HEADER_ROWS: u16 = 1;

pub(super) enum CommandPanel<'a> {
    Help(usize),
    Palette(&'a PickerState, &'a [CommandId]),
}

#[derive(Default)]
struct Columns {
    command: usize,
    description: usize,
    shortcut: usize,
}

impl Columns {
    fn measure(language: UiLanguage) -> Self {
        let mut columns = Self::default();
        for spec in CommandRegistry::builtin().specs() {
            columns.command = columns.command.max(1 + spec.name.width());
            columns.description = columns
                .description
                .max(i18n::text(language, spec.description_key).width());
            columns.shortcut = columns
                .shortcut
                .max(spec.shortcut_hint.unwrap_or("").width());
        }
        columns
    }

    fn row_height(&self, width: u16, available_rows: u16) -> u16 {
        if !self.fits_inline(width) && available_rows >= 2 {
            2
        } else {
            1
        }
    }

    fn description_start(&self) -> usize {
        COMMAND_PREFIX_WIDTH + self.command + COL_GAP
    }

    fn fits_inline(&self, width: u16) -> bool {
        usize::from(width)
            >= self.description_start()
                + COL_GAP
                + self.shortcut
                + self.description.min(MIN_DESCRIPTION_WIDTH)
    }
}

pub(crate) fn command_panel_size(
    overlay: &ActiveOverlay,
    language: UiLanguage,
    viewport: Rect,
) -> Option<(u16, u16)> {
    let (header_rows, command_count) = match overlay {
        ActiveOverlay::Help { .. } => (HELP_HEADER_ROWS, CommandRegistry::builtin().specs().len()),
        ActiveOverlay::CommandPalette {
            matched_commands, ..
        } => (PALETTE_HEADER_ROWS, matched_commands.len()),
        _ => return None,
    };
    let columns = Columns::measure(language);
    let preferred_width = COMMAND_PREFIX_WIDTH
        + columns.command
        + columns.description
        + columns.shortcut
        + COL_GAP * 2;
    let width = u16::try_from(preferred_width)
        .unwrap_or(u16::MAX)
        .min(viewport.width.saturating_sub(2));
    let height_limit = viewport.height.saturating_sub(2);
    let row_height = columns.row_height(width, height_limit.saturating_sub(header_rows));
    let command_count = u16::try_from(command_count.max(1)).unwrap_or(u16::MAX);
    let height = header_rows.saturating_add(row_height.saturating_mul(command_count));
    Some((width, height.min(height_limit)))
}

impl CommandPanel<'_> {
    pub(super) fn render(
        &self,
        buf: &mut Buffer,
        area: Rect,
        store: &AppStore,
        palette: &ThemePalette,
    ) -> (Option<Position>, Option<usize>) {
        let language = store.config.language();
        let inner = list_content_area(area);
        let registry = CommandRegistry::builtin();
        let (title_key, query, entries, selected, offset) = match self {
            Self::Help(offset) => (
                "help-title",
                None,
                registry.specs().iter().collect(),
                None,
                *offset,
            ),
            Self::Palette(picker, commands) => (
                "command-palette",
                Some(picker.query.as_str()),
                commands
                    .iter()
                    .filter_map(|id| registry.find_by_id(*id))
                    .collect::<Vec<_>>(),
                Some(picker.selected),
                0,
            ),
        };
        let title = i18n::text(language, title_key);
        let close = i18n::text(language, "close-overlay");
        paint_title(buf, inner, &title, &close, palette);
        let cursor = query.map(|text| paint_list_search(buf, inner, text, "", palette));
        let header_rows = if query.is_some() {
            PALETTE_HEADER_ROWS
        } else {
            HELP_HEADER_ROWS
        };
        let list_rect = Rect::new(
            area.x,
            area.y + header_rows,
            area.width,
            area.height.saturating_sub(header_rows),
        );
        let list = CommandList {
            area: list_rect,
            columns: Columns::measure(language),
            language,
            palette,
        };
        let activity = store.sessions.active_session_state().map(|ws| &ws.activity);
        (
            cursor,
            list.render(buf, &entries, (selected, offset), activity),
        )
    }
}

fn paint_title(buf: &mut Buffer, area: Rect, title: &str, close: &str, palette: &ThemePalette) {
    let width = usize::from(area.width);
    let hint = if width >= title.width() + COL_GAP + close.width() {
        close
    } else {
        "←"
    };
    let title = truncate_with_ellipsis(title, width.saturating_sub(hint.width() + COL_GAP));
    let gap = width.saturating_sub(title.width() + hint.width());
    let line = Line::from(vec![
        Span::styled(title, palette.text_primary().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(gap)),
        Span::styled(hint, palette.text_muted()),
    ]);
    paint_line(buf, area.x, area.y, area.width, &line);
}

struct CommandList<'a> {
    area: Rect,
    columns: Columns,
    language: UiLanguage,
    palette: &'a ThemePalette,
}

#[derive(Clone, Copy)]
struct RowAppearance {
    selected: bool,
    allowed: bool,
    stacked: bool,
}

impl CommandList<'_> {
    fn render(
        &self,
        buf: &mut Buffer,
        entries: &[&CommandSpec],
        (selected, offset): (Option<usize>, usize),
        activity: Option<&SessionActivity>,
    ) -> Option<usize> {
        let area = self.area;
        let row_height = self.columns.row_height(area.width, area.height);
        let visible = usize::from(area.height / row_height);
        let max_offset = entries.len().saturating_sub(visible);
        let start = selected
            .map_or(offset, |idx| idx.saturating_add(1).saturating_sub(visible))
            .min(max_offset);
        if entries.is_empty() {
            let empty = i18n::text(self.language, "completion-empty");
            let mut spans = list_rail(false, self.palette);
            spans.push(Span::styled(
                truncate_with_ellipsis(
                    &empty,
                    usize::from(area.width).saturating_sub(COMMAND_PREFIX_WIDTH),
                ),
                self.palette.text_muted(),
            ));
            paint_line(buf, area.x, area.y, area.width, &Line::from(spans));
        }
        for (row, spec) in entries.iter().skip(start).take(visible).enumerate() {
            self.paint_row(
                buf,
                spec,
                row * usize::from(row_height),
                RowAppearance {
                    selected: selected == Some(start + row),
                    allowed: selected.is_none() || activity.is_none_or(|a| spec.is_allowed_in(a)),
                    stacked: row_height == 2,
                },
            );
        }
        selected.is_none().then_some(max_offset)
    }

    fn paint_row(
        &self,
        buf: &mut Buffer,
        spec: &CommandSpec,
        row: usize,
        appearance: RowAppearance,
    ) {
        let palette = self.palette;
        let width = usize::from(self.area.width);
        let y = self.area.y + u16::try_from(row).unwrap_or(0);
        let active = appearance.selected && appearance.allowed;
        let name_style = if appearance.allowed {
            list_label(active, palette)
        } else {
            palette.text_muted()
        };
        let description_style = if active {
            palette.text_primary()
        } else {
            palette.text_muted()
        };
        let name = truncate_with_ellipsis(
            &format!("/{}", spec.name),
            width.saturating_sub(COMMAND_PREFIX_WIDTH),
        );
        let name_end = COMMAND_PREFIX_WIDTH + name.width();
        let hint = spec.shortcut_hint.unwrap_or("");
        let description = i18n::text(self.language, spec.description_key);
        let mut spans = list_rail(appearance.selected, palette);
        spans.push(Span::styled(name, name_style));
        let used = if appearance.stacked {
            let mut continuation = list_rail(appearance.selected, palette);
            continuation.push(Span::styled(
                truncate_with_ellipsis(&description, width.saturating_sub(COMMAND_PREFIX_WIDTH)),
                description_style,
            ));
            paint_line(
                buf,
                self.area.x,
                y + 1,
                self.area.width,
                &Line::from(continuation),
            );
            name_end
        } else {
            let desc_start = self.columns.description_start();
            let hint_space = if self.columns.fits_inline(self.area.width) {
                COL_GAP + self.columns.shortcut
            } else {
                0
            };
            let desc =
                truncate_with_ellipsis(&description, width.saturating_sub(desc_start + hint_space));
            let used = desc_start + desc.width();
            spans.push(Span::raw(" ".repeat(desc_start.saturating_sub(name_end))));
            spans.push(Span::styled(desc, description_style));
            used
        };
        let hint = truncate_with_ellipsis(hint, width.saturating_sub(used + COL_GAP));
        if !hint.is_empty() {
            spans.push(Span::raw(" ".repeat(width - used - hint.width())));
            spans.push(Span::styled(hint, palette.text_muted()));
        }
        paint_line(buf, self.area.x, y, self.area.width, &Line::from(spans));
    }
}
