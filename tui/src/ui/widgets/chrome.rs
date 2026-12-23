//! Sidebar header, top-left toast, and shared cosmic-telemetry corner status.

use std::fmt::Write;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use vela_protocol::PolicyMode;

use crate::APP_VERSION_LABEL;
use crate::contracts::{FocusArea, HitMap, HitTarget, RectArea, SidebarTab};
use crate::i18n;
use crate::state::store::config::policy_mode_label;
use crate::state::store::model_menu::effort_key;
use crate::state::store::{AppStore, RepoStatus, SceneState, ToastLevel};
use crate::ui::theme::ThemePalette;

use super::markdown::truncate_with_ellipsis;
use super::sidebar::render_sidebar_tips;
use super::{fill_surface, paint_line, rect_to_area};

const VERSION_INSET: u16 = 2;
const CLEAR_TIP_THRESHOLD: usize = 100;
/// Gap between the workspace path and the git branch badge.
const BRANCH_GAP_TEXT: &str = "  ";
const BRANCH_GAP: usize = BRANCH_GAP_TEXT.len();
/// Narrowest path stub still worth showing next to the branch badge.
const MIN_PATH_WIDTH: usize = 12;
/// Minimum display columns for a shortened branch name.
const MIN_BRANCH_WIDTH: usize = 6;

/// Renders the sidebar heading and its actions.
pub fn render_sidebar_header(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> Vec<(RectArea, HitTarget)> {
    const CLOSE_WIDTH: u16 = 3;
    if area.height == 0 || area.width <= CLOSE_WIDTH + 1 {
        return Vec::new();
    }

    let divider_x = area.right() - 1;
    let close_x = divider_x - CLOSE_WIDTH;
    let sidebar = &store.ui_view.sidebar;
    let label = match sidebar.tab {
        SidebarTab::Sessions => "sessions-tab",
        SidebarTab::Trash => "session-trash-tab",
    };
    let label = i18n::text(store.config.language(), label);
    let mut hits = Vec::new();
    let mut label_right = close_x;
    if sidebar.can_empty_trash() {
        let empty_label = i18n::text(store.config.language(), "session-empty-trash-button");
        let width = u16::try_from(empty_label.width()).unwrap_or(u16::MAX);
        let x = close_x.saturating_sub(width + 1);
        if usize::from(x.saturating_sub(area.x + 1)) > label.width() {
            paint_line(
                buf,
                x,
                area.y,
                width,
                &Line::from(Span::styled(empty_label, palette.text_muted())),
            );
            hits.push((
                RectArea::new(x, area.y, width, 1),
                HitTarget::SidebarEmptyTrash,
            ));
            label_right = x - 1;
        }
    }
    paint_line(
        buf,
        area.x + 1,
        area.y,
        label_right.saturating_sub(area.x + 1),
        &Line::from(Span::styled(
            label,
            palette.text_secondary().add_modifier(Modifier::BOLD),
        )),
    );
    paint_line(
        buf,
        close_x + 1,
        area.y,
        1,
        &Line::from(Span::styled("×", palette.text_muted())),
    );
    if let Some(cell) = buf.cell_mut((divider_x, area.y)) {
        cell.set_char('│');
        cell.set_fg(palette.surface_overlay);
    }
    hits.push((
        rect_to_area(Rect::new(close_x, area.y, CLOSE_WIDTH, 1)),
        HitTarget::SidebarClose,
    ));
    hits
}

/// Renders an active non-expired toast in the top-left of the main content region.
pub fn render_toast(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    now: Instant,
    palette: &ThemePalette,
) {
    let Some(toast) = &store.ui_view.toast else {
        return;
    };
    if toast.is_expired(now) || area.height == 0 || area.width < 6 {
        return;
    }

    let (dot_color, text_color) = match toast.level {
        ToastLevel::Info => (palette.accent_primary, palette.fg_secondary),
        ToastLevel::Warn => (palette.accent_approval, palette.accent_approval),
        ToastLevel::Error => (palette.accent_error, palette.accent_error),
    };

    let reserve_right = APP_VERSION_LABEL.width() + usize::from(VERSION_INSET) + 2;
    let max_w = usize::from(area.width).saturating_sub(reserve_right + 2);
    let prefix = "● ";
    let msg_budget = max_w.saturating_sub(prefix.width());
    if msg_budget == 0 {
        return;
    }
    let text = truncate_with_ellipsis(&toast.message.display(store.config.language()), msg_budget);

    let line = Line::from(vec![
        Span::styled(prefix, Style::new().fg(dot_color)),
        Span::styled(text, Style::new().fg(text_color)),
    ]);
    paint_line(
        buf,
        area.x + 2,
        area.y,
        u16::try_from(max_w).unwrap_or(0),
        &line,
    );
}

/// Renders the version in the top right and the workspace and model status on the bottom row.
pub fn render_corner_status(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
    (hit_map, clear_key): (&mut HitMap, Option<&str>),
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let badge_w = u16::try_from(APP_VERSION_LABEL.width()).unwrap_or(u16::MAX);
    let inset = area.width.saturating_sub(badge_w).min(VERSION_INSET);
    let version = truncate_with_ellipsis(APP_VERSION_LABEL, usize::from(area.width - inset));
    let width = u16::try_from(version.width()).unwrap_or(0);
    let version_line = if let Some((name, ver)) = version.split_once(' ') {
        Line::from(vec![
            Span::styled(name.to_owned(), Style::new().fg(palette.accent_primary)),
            Span::styled(format!(" {ver}"), palette.text_muted()),
        ])
    } else {
        Line::from(Span::styled(
            version,
            Style::new().fg(palette.accent_primary),
        ))
    };
    paint_line(
        buf,
        area.right() - inset - width,
        area.y,
        width,
        &version_line,
    );

    if area.height > 1 {
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        let gap = render_status_row(buf, footer, store, palette);
        if hit_map
            .regions()
            .iter()
            .any(|region| region.target == HitTarget::SidebarClose)
        {
            if let Some((area, target)) = render_sidebar_tips(buf, gap, store, palette) {
                hit_map.push(area, target);
            }
        } else if hit_map.scroll_extents().composer.is_some()
            && let Some(key) = clear_key
        {
            render_composer_tip(buf, gap, store, palette, key);
        }
    }
}

fn render_composer_tip(
    buf: &mut Buffer,
    gap: Rect,
    store: &AppStore,
    palette: &ThemePalette,
    key: &str,
) {
    let buffer = &store.composer.buffer;
    if gap.width == 0
        || store.ui_view.focus != FocusArea::Composer
        || store.ui_view.overlay.is_some()
        || (!buffer.has_pasted_content()
            && buffer
                .as_str()
                .graphemes(true)
                .nth(CLEAR_TIP_THRESHOLD)
                .is_none())
    {
        return;
    }
    let language = store.config.language();
    let line = Line::from(vec![
        Span::styled(
            i18n::text(language, "session-sidebar-tips"),
            Style::new().fg(palette.fg_subtle),
        ),
        Span::raw(" "),
        Span::styled(key, palette.text_secondary()),
        Span::raw(" "),
        Span::styled(i18n::text(language, "composer-clear"), palette.text_muted()),
    ]);
    if let Ok(width) = u16::try_from(line.width())
        && width <= gap.width
    {
        paint_line(buf, gap.x + (gap.width - width) / 2, gap.y, width, &line);
    }
}

/// Returns the unused columns between the workspace and model badges.
fn render_status_row(
    buf: &mut Buffer,
    area: Rect,
    store: &AppStore,
    palette: &ThemePalette,
) -> Rect {
    let language = store.config.language();
    let mode = store.config.policy_mode();
    let policy_color = match mode {
        PolicyMode::Interactive => palette.fg_secondary,
        PolicyMode::WorkspaceAuto => palette.accent_primary,
        PolicyMode::FullAuto => palette.accent_approval,
    };
    let model = format_model_badge(store, store.config.tui_config.ui.show_context_usage);
    let (hint_key, hint_command) =
        if matches!(store.ui_view.scene, SceneState::Welcome) && store.config.models.is_empty() {
            ("provider-required", "/provider")
        } else {
            ("model-required", "/model")
        };
    let fallback = i18n::text(language, hint_key);
    let model_status = format!(" · {}", model.as_deref().unwrap_or(&fallback));
    let path = store.effective_working_directory().to_string_lossy();
    let inset = u16::from(area.width > 2);
    let width = usize::from(area.width - 2 * inset);
    let gap = (width / 4).min(2);
    let path_reserve = path.width().min(width / 4);
    let right_budget = width.saturating_sub(gap + path_reserve);
    let policy =
        truncate_with_ellipsis(&i18n::text(language, policy_mode_label(mode)), right_budget);
    let model_clipped = truncate_with_ellipsis(&model_status, right_budget - policy.width());
    let right_width = policy.width() + model_clipped.width();
    let left_budget = width.saturating_sub(gap + right_width);
    let min_path_width = path.width().min(MIN_PATH_WIDTH);
    let badge_budget = left_budget.saturating_sub(min_path_width);
    let badge = store
        .repo_status()
        .and_then(|status| repo_badge_line(status, badge_budget, palette));
    let badge_width = badge.as_ref().map_or(0, Line::width);
    let path_clipped = truncate_with_ellipsis(&path, left_budget.saturating_sub(badge_width));

    fill_surface(buf, area, Style::default().bg(palette.bg));
    let path_width = u16::try_from(path_clipped.width()).unwrap_or(0);
    let badge_width = u16::try_from(badge_width).unwrap_or(0);
    paint_line(
        buf,
        area.x + inset,
        area.y,
        path_width,
        &build_path_line(&path_clipped, palette),
    );
    if let Some(badge) = badge {
        paint_line(
            buf,
            area.x + inset + path_width,
            area.y,
            badge_width,
            &badge,
        );
    }
    let right_width = u16::try_from(right_width).unwrap_or(0);
    let right_x = area.right() - inset - right_width;
    let mut right_spans = vec![Span::styled(policy, Style::new().fg(policy_color))];
    append_model_status_spans(
        &mut right_spans,
        &model_clipped,
        model.is_none().then_some(hint_command),
        palette,
    );
    paint_line(buf, right_x, area.y, right_width, &Line::from(right_spans));
    let tips_left = (area.x + inset + path_width + badge_width).saturating_add(2);
    let tips_right = right_x.saturating_sub(2);
    Rect::new(tips_left, area.y, tips_right.saturating_sub(tips_left), 1)
}

fn repo_badge_line(
    status: &RepoStatus,
    budget: usize,
    palette: &ThemePalette,
) -> Option<Line<'static>> {
    let label = status.label();
    let dirty = status.is_dirty();
    let label_budget = budget.saturating_sub(BRANCH_GAP + usize::from(dirty));
    if label_budget < label.width().min(MIN_BRANCH_WIDTH) {
        return None;
    }
    let mut spans = vec![
        Span::raw(BRANCH_GAP_TEXT),
        Span::styled(
            truncate_with_ellipsis(&label, label_budget),
            palette.text_primary(),
        ),
    ];
    if dirty {
        spans.push(Span::styled("*", Style::new().fg(palette.accent_approval)));
    }
    Some(Line::from(spans))
}

fn build_path_line(path: &str, palette: &ThemePalette) -> Line<'static> {
    let subtle = Style::new().fg(palette.fg_subtle);
    let leaf_style = palette.text_secondary();
    let Some(split_idx) = path.rfind(['/', '\\']) else {
        return Line::from(Span::styled(path.to_owned(), leaf_style));
    };
    if split_idx + 1 >= path.len() {
        return Line::from(Span::styled(path.to_owned(), subtle));
    }
    let (prefix, leaf) = path.split_at(split_idx + 1);
    Line::from(vec![
        Span::styled(prefix.to_owned(), subtle),
        Span::styled(leaf.to_owned(), leaf_style),
    ])
}

fn append_model_status_spans(
    spans: &mut Vec<Span<'static>>,
    model_text: &str,
    hint_command: Option<&'static str>,
    palette: &ThemePalette,
) {
    let sep_style = Style::new().fg(palette.fg_subtle);
    let muted = palette.text_muted();
    let rest = if let Some(stripped) = model_text.strip_prefix(" · ") {
        spans.push(Span::styled(" · ", sep_style));
        stripped
    } else {
        model_text
    };

    let Some(command) = hint_command else {
        for (idx, part) in rest.split(" · ").enumerate() {
            if idx > 0 {
                spans.push(Span::styled(" · ", sep_style));
            }
            let style = if idx == 1 {
                palette.text_secondary()
            } else {
                muted
            };
            spans.push(Span::styled(part.to_owned(), style));
        }
        return;
    };

    if let Some((before, after)) = rest.split_once(command) {
        if !before.is_empty() {
            spans.push(Span::styled(before.to_owned(), muted));
        }
        spans.push(Span::styled(
            command,
            Style::new().fg(palette.accent_primary),
        ));
        if !after.is_empty() {
            spans.push(Span::styled(after.to_owned(), muted));
        }
    } else {
        spans.push(Span::styled(rest.to_owned(), muted));
    }
}

/// Formats `provider · model · thinking_effort (· 18.4k/200k)` badge text.
#[must_use]
fn format_model_badge(store: &AppStore, include_context: bool) -> Option<String> {
    let model = store.config.active_override.selected_model.as_ref()?;
    let mut badge = format!(
        "{} · {} · {}",
        model.provider,
        model.model_id,
        model.thinking_effort.map_or_else(
            || std::borrow::Cow::Borrowed("—"),
            |effort| i18n::text(store.config.language(), effort_key(effort))
        ),
    );

    if include_context
        && let Some(ws) = store.sessions.active_session_state()
        && let Some(window) = model.context_window
    {
        let usage = ws.usage.last_step.as_ref().unwrap_or(&ws.usage.cumulative);
        let used_tokens = usage.input_tokens.saturating_add(usage.output_tokens);
        let _ = write!(
            badge,
            " · {} / {}",
            format_k(used_tokens),
            format_k(u64::from(window))
        );
    }

    Some(badge)
}

fn format_k(tokens: u64) -> String {
    if tokens >= 1_000 {
        let tenths = (tokens * 10) / 1_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    } else {
        tokens.to_string()
    }
}
