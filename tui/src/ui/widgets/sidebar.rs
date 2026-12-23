//! Left session sidebar for the current workspace (`Push/Split` pane).

use std::time::SystemTime;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::contracts::{FocusArea, HitTarget, RectArea, SidebarTab};
use crate::i18n::{self, UiText};
use crate::state::store::ui_view::TrashListStatus;
use crate::state::store::{AppStore, SessionRowBadge, SidebarRow};
use crate::ui::theme::ThemePalette;

use super::markdown::truncate_with_ellipsis;
use super::{paint_line, rect_to_area};

const TITLE_INSET: u16 = 4;

/// Renders the session sidebar.
///
/// Returns clickable session row regions plus the highest reachable scroll
/// offset measured from the top and the list viewport height.
pub fn render_sidebar(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> (Vec<(RectArea, HitTarget)>, usize, usize) {
    if area.width < 4 {
        return (Vec::new(), 0, 0);
    }

    paint_right_divider(buf, area, palette);
    let top_pad = u16::from(area.height > 2);
    let list = Rect::new(
        area.x,
        area.y + top_pad,
        area.width - 1,
        area.height - top_pad,
    );
    if list.height == 0 {
        return (Vec::new(), 0, 0);
    }
    let tab = store.ui_view.sidebar.tab;

    let (hits, offset) = match tab {
        SidebarTab::Sessions => render_session_rows(buf, list, store, palette),
        SidebarTab::Trash => render_trash_rows(buf, list, store, palette),
    };
    (hits, offset, usize::from(list.height))
}

/// Centers complete sidebar shortcuts in the space left by the status badges.
pub(super) fn render_sidebar_tips(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> Option<(RectArea, HitTarget)> {
    const SEPARATOR: &str = " · ";
    let separator_width = SEPARATOR.width();
    let prefix = i18n::text(store.config.language(), "session-sidebar-tips");
    let prefix_width = prefix.width() + 1;
    let budget = usize::from(area.width).checked_sub(prefix_width)?;
    let (tab, mut tips) = sidebar_tips(store, budget);

    let mut content_width = 0;
    for hint in &mut tips {
        let Some(label) = hint else { continue };
        let gap = if content_width == 0 {
            0
        } else {
            separator_width
        };
        let width = content_width + gap + label.width();
        if width > budget {
            *hint = None;
        } else {
            content_width = width;
        }
    }
    if content_width == 0 {
        return None;
    }

    let total = u16::try_from(prefix_width + content_width).ok()?;
    let start = area.x + (area.width - total) / 2;
    let first_tip_x = start + u16::try_from(prefix_width).ok()?;
    let mut x = first_tip_x;
    let separator_width = u16::try_from(separator_width).ok()?;
    let mut spans = vec![
        Span::styled(prefix, Style::new().fg(palette.fg_subtle)),
        Span::raw(" "),
    ];
    let mut hit = None;
    let [page, primary, empty, close, delete] = tips;
    for (label, target) in [
        (primary, None),
        (page, Some(tab)),
        (delete, None),
        (empty, None),
        (close, None),
    ] {
        let Some(label) = label else { continue };
        if x > first_tip_x {
            spans.push(Span::styled(SEPARATOR, Style::new().fg(palette.fg_subtle)));
            x += separator_width;
        }
        let width = u16::try_from(label.width()).ok()?;
        if let Some(target) = target {
            hit = Some((
                RectArea::new(x, area.y, width, 1),
                HitTarget::SidebarTab(target),
            ));
        }
        spans.push(Span::styled(label, palette.text_muted()));
        x += width;
    }
    paint_line(buf, start, area.y, total, &Line::from(spans));
    hit
}

fn sidebar_tips(store: &AppStore, budget: usize) -> (SidebarTab, [Option<String>; 5]) {
    let language = store.config.language();
    let keys = &store.config.tui_config.input.keymap;
    let sidebar = &keys.sidebar;
    let (next_tab, tab_label, primary, delete_label) = match store.ui_view.sidebar.tab {
        SidebarTab::Sessions => (
            SidebarTab::Trash,
            "session-trash-tab",
            shortcut_label(
                &i18n::text(language, "session-sidebar-new"),
                sidebar.new_session.as_deref(),
                "n",
            ),
            "session-sidebar-delete",
        ),
        SidebarTab::Trash => (
            SidebarTab::Sessions,
            "sessions-tab",
            shortcut_label(
                &i18n::text(language, "session-restore-action"),
                sidebar.restore_selected.as_deref(),
                "r",
            ),
            "session-sidebar-purge",
        ),
    };
    let tab_label = i18n::text(language, tab_label);
    let switch = shortcut_label(&tab_label, sidebar.toggle_tab.as_deref(), "t")
        .filter(|label| label.width() <= budget)
        .unwrap_or_else(|| tab_label.into_owned());
    let close = shortcut_label(
        &i18n::text(language, "session-sidebar-close"),
        keys.global.toggle_sidebar.as_deref(),
        "ctrl+b",
    );
    let delete = shortcut_label(
        &i18n::text(language, delete_label),
        sidebar.delete_selected.as_deref(),
        "del",
    );
    let empty = if store.ui_view.sidebar.can_empty_trash() {
        shortcut_label(
            &i18n::text(language, "session-empty-trash-button"),
            sidebar.empty_trash.as_deref(),
            "shift+del",
        )
    } else {
        None
    };
    // Keep the tab switch, primary action and empty-trash shortcut when space is limited.
    (next_tab, [Some(switch), primary, empty, close, delete])
}

fn shortcut_label(label: &str, binding: Option<&[String]>, default: &str) -> Option<String> {
    let key = binding
        .map_or(default, |keys| keys.first().map_or("", String::as_str))
        .trim();
    (!key.is_empty()).then(|| format!("{key} {label}"))
}

fn render_session_rows(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> (Vec<(RectArea, HitTarget)>, usize) {
    let rows = store.ui_view.sidebar.rows(store);
    if rows.is_empty() {
        paint_list_status(buf, area, store, palette, "sessions-empty");
        return (Vec::new(), 0);
    }

    let max_rows = usize::from(area.height);
    let max_offset = rows.len().saturating_sub(max_rows);
    let offset = store.ui_view.sidebar.scroll_offset.min(max_offset);
    let mut hits = Vec::new();
    for (y, row) in (area.top()..area.bottom()).zip(rows.iter().skip(offset)) {
        let row_rect = Rect::new(area.x, y, area.width, 1);
        hits.push((
            rect_to_area(row_rect),
            HitTarget::SidebarSession(row.session_id.clone()),
        ));
        paint_session_row(buf, row_rect, row, store, palette);
    }
    (hits, max_offset)
}

fn render_trash_rows(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> (Vec<(RectArea, HitTarget)>, usize) {
    let trash = &store.ui_view.sidebar.trash;
    if trash.entries.is_empty() {
        let status = match trash.status {
            TrashListStatus::Idle | TrashListStatus::Loading => "session-trash-loading",
            TrashListStatus::Ready => "session-trash-empty",
            TrashListStatus::Failed => "session-trash-unavailable",
        };
        paint_list_status(buf, area, store, palette, status);
        let retry = (trash.status == TrashListStatus::Failed).then_some((
            RectArea::new(area.x + 1, area.y, area.width - 1, 1),
            HitTarget::SidebarTab(SidebarTab::Trash),
        ));
        return (retry.into_iter().collect(), 0);
    }

    let max_offset = (trash.entries.len() * 2).saturating_sub(usize::from(area.height));
    let offset = trash.scroll_offset.min(max_offset);
    let now = SystemTime::now();
    let mut hits = Vec::new();
    for y in area.top()..area.bottom() {
        let row = offset + usize::from(y - area.top());
        let Some(meta) = trash.entries.get(row / 2) else {
            break;
        };
        let row_rect = Rect::new(area.x, y, area.width, 1);
        hits.push((
            rect_to_area(row_rect),
            HitTarget::SidebarTrashedSession(meta.session_id.clone()),
        ));
        if row % 2 == 0 {
            let row = SidebarRow {
                session_id: meta.session_id.clone(),
                label: meta
                    .title
                    .as_deref()
                    .unwrap_or(meta.session_id.as_str())
                    .to_owned(),
                badge: SessionRowBadge::Plain,
                highlighted: row / 2 == trash.selected_index,
                updated_at: None,
            };
            paint_session_row(buf, row_rect, &row, store, palette);
        } else {
            let language = store.config.language();
            let age = meta.deleted_at.map_or_else(String::new, |deleted| {
                let elapsed = now.duration_since(deleted).unwrap_or_default().as_secs();
                trash_age(elapsed, language)
            });
            paint_line(
                buf,
                area.x + TITLE_INSET,
                y,
                area.width.saturating_sub(TITLE_INSET),
                &Line::from(Span::styled(age, palette.text_muted())),
            );
        }
    }
    (hits, max_offset)
}

fn trash_age(seconds: u64, language: UiLanguage) -> String {
    let (key, count) = match seconds {
        0..=59 => return i18n::text(language, "session-trash-just-now").into_owned(),
        60..=3599 => ("session-trash-minutes", seconds / 60),
        3600..=86399 => ("session-trash-hours", seconds / 3600),
        _ => ("session-trash-days", seconds / 86400),
    };
    UiText::with_args(key, [("count", count.to_string())])
        .display(language)
        .into_owned()
}

fn update_age(updated_at: SystemTime, language: UiLanguage) -> String {
    let seconds = updated_at.elapsed().unwrap_or_default().as_secs();
    let (key, count) = match seconds {
        0..=59 => ("session-age-seconds", seconds),
        60..=3599 => ("session-age-minutes", seconds / 60),
        3600..=86399 => ("session-age-hours", seconds / 3600),
        _ => ("session-age-days", seconds / 86400),
    };
    UiText::with_args(key, [("count", count.to_string())])
        .display(language)
        .into_owned()
}

fn paint_list_status(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
    key: &'static str,
) {
    paint_line(
        buf,
        area.x + 1,
        area.y,
        area.width.saturating_sub(1),
        &Line::from(Span::styled(
            i18n::text(store.config.language(), key),
            palette.text_muted(),
        )),
    );
}

fn paint_right_divider(buf: &mut Buffer, area: Rect, palette: &ThemePalette) {
    let sep_x = area.right().saturating_sub(1);
    for y in area.y..area.bottom() {
        if let Some(cell) = buf.cell_mut((sep_x, y)) {
            cell.set_char(if y + 1 == area.bottom() { '╵' } else { '│' });
            cell.set_fg(palette.surface_overlay);
        }
    }
}

fn paint_session_row(
    buf: &mut Buffer,
    row_rect: Rect,
    row: &SidebarRow,
    store: &AppStore,
    palette: &ThemePalette,
) {
    let SidebarRow {
        session_id,
        label,
        badge,
        highlighted,
        updated_at,
    } = row;
    let view = &store.ui_view;
    let current = view.sidebar.tab == SidebarTab::Sessions
        && store.sessions.active_session_id.as_ref() == Some(session_id);
    let selected = *highlighted && view.focus == FocusArea::Sidebar && view.overlay.is_none();

    let rail = match (current, selected, view.sidebar.tab) {
        (true, _, _) | (_, true, SidebarTab::Trash) => {
            Span::styled("▏", Style::new().fg(palette.accent_primary))
        }
        (_, true, SidebarTab::Sessions) => Span::styled("▏", palette.text_muted()),
        _ => Span::raw(" "),
    };
    let badge = match (view.sidebar.pending.contains(session_id), badge) {
        (true, _) => Span::styled("◌", palette.text_muted()),
        (false, SessionRowBadge::WaitingApproval) => {
            Span::styled("●", Style::new().fg(palette.accent_approval))
        }
        (false, SessionRowBadge::Busy) => {
            Span::styled("●", Style::new().fg(palette.accent_primary))
        }
        (false, SessionRowBadge::OtherInstance) => Span::styled("◉", palette.text_muted()),
        (false, SessionRowBadge::Plain) => Span::raw(" "),
    };
    let mut title_end = row_rect.right().saturating_sub(1);
    let title_x = row_rect.x + TITLE_INSET;
    if let Some(updated_at) = updated_at {
        let title_area = Rect::new(title_x, row_rect.y, title_end.saturating_sub(title_x), 1);
        title_end = paint_update_age(
            buf,
            title_area,
            update_age(*updated_at, store.config.language()),
            palette,
        );
    }
    let style = if current || selected {
        palette.text_primary()
    } else {
        palette.text_secondary()
    };
    let title = truncate_with_ellipsis(label, usize::from(title_end.saturating_sub(title_x)));
    let line = Line::from(vec![
        rail,
        badge,
        Span::raw(" "),
        Span::styled(title, style),
    ]);
    paint_line(
        buf,
        row_rect.x + 1,
        row_rect.y,
        title_end.saturating_sub(row_rect.x + 1),
        &line,
    );
}

fn paint_update_age(buf: &mut Buffer, area: Rect, age: String, palette: &ThemePalette) -> u16 {
    let age_width = u16::try_from(age.width()).unwrap_or(u16::MAX);
    let x = area.right().saturating_sub(age_width);
    if x <= area.x + 3 {
        return area.right();
    }
    paint_line(
        buf,
        x,
        area.y,
        age_width,
        &Line::from(Span::styled(age, palette.text_muted())),
    );
    x - 1
}
