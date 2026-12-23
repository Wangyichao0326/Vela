//! Dual-mode welcome composer, centered workspace composer, and approval bar.

use std::ops::Range;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::state::store::ComposerMode;
use crate::ui::theme::{CursorVisualState, ThemePalette};

use super::paint_line;
use crate::contracts::selection::{BlockId, TextBlock, TextMap};
use crate::contracts::{HitMap, RectArea};

mod approval;
mod password;
mod text;

pub(crate) use approval::render_modal_approval_actions;
pub use approval::{ApprovalBarCtx, desired_approval_bar_height, render_approval_bar};
pub(crate) use password::render_password_prompt;
pub(crate) use text::ComposerText;
use text::{Highlight, WrappedComposerLine};

/// Manual scroll position and frame geometry shared by both composer layouts.
pub(crate) struct ComposerView<'a> {
    pub hit_map: &'a mut HitMap,
    pub scroll: Option<usize>,
    pub edit_start: Option<usize>,
}

/// Computes the horizontal column where `ComposerText` starts inside `lane` for dual-mode layout.
pub(crate) fn dual_mode_text_start_x(lane: Rect, text: &ComposerText) -> u16 {
    let wrap_width = composer_wrap_width(lane.width);
    let lines = text.wrap(wrap_width);
    let is_centered_single = lines.len() == 1 && text.max_line_width() <= wrap_width;
    if is_centered_single && let Some(line_info) = lines.first() {
        let content_w = text::display_width(&line_info.text) + 1;
        lane.x
            + lane
                .width
                .saturating_sub(u16::try_from(content_w).unwrap_or(0))
                / 2
    } else {
        lane.x.saturating_add(1)
    }
}

/// Renders the welcome composer inside its content-sized safe lane and returns its cursor cell.
///
/// Switches smoothly between centered single-line mode and left-aligned multiline mode
/// inside the centered safe lane (`welcome_screen.md §3.2`).
pub(crate) fn render_welcome_composer(
    buf: &mut Buffer,
    area: Rect,
    text: &ComposerText,
    view: ComposerView<'_>,
    style: (CursorVisualState, &ThemePalette),
) -> Option<Position> {
    let (cursor_state, palette) = style;
    render_dual_mode_composer(
        buf,
        area,
        text,
        view,
        DualModeStyle {
            cursor_state,
            palette,
            center_vertical: true,
        },
    )
}

/// Computes desired height (`1..=min(10, 30% rows)`) for the workspace composer.
#[must_use]
pub(crate) fn desired_workspace_composer_height(
    text: &ComposerText,
    composer_width: u16,
    viewport_rows: u16,
) -> u16 {
    let max_h = (usize::from(viewport_rows) * 30 / 100).clamp(1, 10);
    let rows = text.row_count(composer_wrap_width(composer_width));
    u16::try_from(rows.clamp(1, max_h)).unwrap_or(1)
}

/// Renders the borderless workspace composer in the supplied input area.
pub(crate) fn render_workspace_composer(
    buf: &mut Buffer,
    area: Rect,
    text: &ComposerText,
    view: ComposerView<'_>,
    style: (CursorVisualState, &ThemePalette),
) -> Option<Position> {
    let (cursor_state, palette) = style;
    if area.width < 4 || area.height == 0 {
        return None;
    }
    render_dual_mode_composer(
        buf,
        area,
        text,
        view,
        DualModeStyle {
            cursor_state,
            palette,
            center_vertical: false,
        },
    )
}

#[derive(Clone, Copy)]
struct DualModeStyle<'a> {
    cursor_state: CursorVisualState,
    palette: &'a ThemePalette,
    center_vertical: bool,
}

fn render_dual_mode_composer(
    buf: &mut Buffer,
    lane: Rect,
    text: &ComposerText,
    ComposerView {
        hit_map,
        scroll,
        edit_start,
    }: ComposerView<'_>,
    style: DualModeStyle<'_>,
) -> Option<Position> {
    let DualModeStyle {
        cursor_state,
        palette,
        center_vertical,
    } = style;
    if lane.width == 0 || lane.height == 0 {
        return None;
    }

    let wrap_width = composer_wrap_width(lane.width);
    let lines = text.wrap(wrap_width);
    let is_centered_single = lines.len() == 1 && text.max_line_width() <= wrap_width;
    let total_rows = lines.len().min(usize::from(lane.height));
    let max_start = lines.len() - total_rows;
    let extents = hit_map.scroll_extents_mut();
    extents.composer = Some(max_start);
    extents.composer_cursor_offset = cursor_scroll_offset(&lines, total_rows, edit_start);
    let visible_start = scroll
        .unwrap_or(extents.composer_cursor_offset)
        .min(max_start);
    hit_map.text.composer_start = (max_start > 0).then_some(visible_start);
    let mut map_row = composer_mapper(text, cursor_state, &mut hit_map.text);
    let start_y = if center_vertical {
        lane.y
            + lane
                .height
                .saturating_sub(u16::try_from(total_rows).unwrap_or(1))
                / 2
    } else {
        lane.y
    };
    let start_x = if is_centered_single {
        dual_mode_text_start_x(lane, text)
    } else {
        lane.x.saturating_add(1)
    };
    let width = if is_centered_single {
        lane.right().saturating_sub(start_x)
    } else {
        lane.width.saturating_sub(2)
    };
    let mut cursor_pos = None;
    for (row_idx, line) in lines
        .iter()
        .skip(visible_start)
        .take(total_rows)
        .enumerate()
    {
        let y = start_y.saturating_add(u16::try_from(row_idx).unwrap_or(0));
        map_row(line, start_x, y, width);
        if let Some(pos) = paint_composer_row(
            buf,
            start_x,
            y,
            width,
            line,
            text.mode,
            text.stdin_active,
            cursor_state,
            palette,
        ) {
            cursor_pos = Some(pos);
        }
    }
    drop(map_row);
    hit_map.text.composer_cursor = cursor_pos.map(|pos| (pos.x, pos.y));
    cursor_pos
}

fn composer_mapper<'a>(
    text: &'a ComposerText,
    cursor_state: CursorVisualState,
    map: &'a mut TextMap,
) -> impl FnMut(&WrappedComposerLine, u16, u16, u16) + 'a {
    map.composer_stdin = text.stdin_active;
    let prefix = if text.stdin_active {
        text::STDIN_LABEL
    } else if text.mode == ComposerMode::InlineShell {
        map.composer_prefix = 1;
        text::SHELL_LABEL
    } else {
        ""
    };
    map.composer_hidden = text
        .hidden
        .iter()
        .enumerate()
        .map(|(i, byte)| byte - i)
        .collect();
    let block = TextBlock {
        id: BlockId::Composer,
        order: 0,
        text: text.text.get(prefix.len()..).unwrap_or_default().into(),
    };
    move |line: &WrappedComposerLine, x: u16, y: u16, width: u16| {
        let skip = prefix.len().saturating_sub(line.start).min(line.text.len());
        let start = line.start.saturating_sub(prefix.len());
        let cursor = line
            .cursor_byte
            .filter(|_| !matches!(cursor_state, CursorVisualState::Hidden))
            .map(|pos| start + pos.saturating_sub(skip));
        let offset = u16::try_from(line.text[..skip].width()).unwrap_or_default();
        map.rows.push(block.row(
            RectArea::new(x.saturating_add(offset), y, width.saturating_sub(offset), 1),
            start..start + line.text.len() - skip,
            usize::from(offset),
            cursor,
        ));
    }
}

pub(crate) fn composer_wrap_width(area_width: u16) -> usize {
    usize::from(area_width.saturating_sub(3)).max(1)
}

fn cursor_scroll_offset(
    lines: &[WrappedComposerLine],
    max_rows: usize,
    edit_start: Option<usize>,
) -> usize {
    if lines.len() <= max_rows {
        return 0;
    }
    let cursor_row = lines
        .iter()
        .position(|l| l.cursor_byte.is_some())
        .unwrap_or(lines.len().saturating_sub(1));
    let first = (cursor_row + 1).saturating_sub(max_rows);
    edit_start
        .unwrap_or(first)
        .clamp(first, cursor_row.min(lines.len() - max_rows))
}

#[allow(clippy::too_many_arguments)]
fn paint_composer_row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    max_width: u16,
    line: &WrappedComposerLine,
    mode: ComposerMode,
    stdin_active: bool,
    cursor_state: CursorVisualState,
    palette: &ThemePalette,
) -> Option<Position> {
    let text_style = if !stdin_active && mode == ComposerMode::SlashCommand {
        Style::new().fg(palette.accent_primary)
    } else {
        palette.text_primary()
    };
    let mut spans = Vec::new();
    let mut start = 0;
    let mut cursor = line
        .cursor_byte
        .and_then(|byte| soft_cursor_span(cursor_state, palette).map(|span| (byte, span)));
    for (range, kind) in &line.highlights {
        let highlight = match kind {
            Highlight::Prefix => Style::new()
                .fg(palette.accent_shell)
                .add_modifier(Modifier::BOLD),
            Highlight::File => Style::new().fg(palette.accent_primary),
            Highlight::Skill => Style::new().fg(palette.accent_shell),
        };
        append_composer_span(
            &mut spans,
            &line.text,
            start..range.start,
            text_style,
            &mut cursor,
        );
        append_composer_span(
            &mut spans,
            &line.text,
            range.clone(),
            highlight,
            &mut cursor,
        );
        start = range.end;
    }
    append_composer_span(
        &mut spans,
        &line.text,
        start..line.text.len(),
        text_style,
        &mut cursor,
    );
    paint_line(buf, x, y, max_width, &Line::from(spans));

    let byte = line.cursor_byte?;
    if matches!(cursor_state, CursorVisualState::Hidden)
        || max_width == 0
        || y >= buf.area.bottom()
        || x >= buf.area.right()
    {
        return None;
    }

    let clipped_right = x.saturating_add(max_width).min(buf.area.right());
    let col_off = u16::try_from(text::display_width(&line.text[..byte])).unwrap_or(u16::MAX);
    let cursor_x = x
        .saturating_add(col_off)
        .min(clipped_right.saturating_sub(1));
    Some(Position::new(cursor_x, y))
}

fn append_composer_span<'a>(
    spans: &mut Vec<Span<'a>>,
    text: &'a str,
    range: Range<usize>,
    style: Style,
    cursor: &mut Option<(usize, Span<'static>)>,
) {
    if let Some((byte, _)) = cursor.as_ref()
        && range.start <= *byte
        && *byte <= range.end
        && let Some((byte, span)) = cursor.take()
    {
        spans.push(Span::styled(
            text::display_span(text, range.start..byte),
            style,
        ));
        spans.push(span);
        spans.push(Span::styled(
            text::display_span(text, byte..range.end),
            style,
        ));
    } else if !range.is_empty() {
        spans.push(Span::styled(text::display_span(text, range), style));
    }
}

fn soft_cursor_span(
    cursor_state: CursorVisualState,
    palette: &ThemePalette,
) -> Option<Span<'static>> {
    match cursor_state {
        CursorVisualState::Hidden => None,
        CursorVisualState::SmoothPulse { level } => Some(Span::styled(
            "│",
            Style::new()
                .fg(palette.cursor_glow(level))
                .add_modifier(Modifier::BOLD),
        )),
        CursorVisualState::Steady => Some(Span::styled("│", Style::new().fg(palette.fg_muted))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppStore;
    use crate::state::store::extensions::Entry;
    use crate::ui::ColorDepth;

    fn store_with_skill() -> AppStore {
        let mut store = AppStore::default();
        store.config.extensions.skills = vec![Entry {
            name: "shuorenhua".into(),
            description: String::new(),
            status: None,
            insert: None,
        }]
        .into();
        store
    }

    #[test]
    fn skill_and_file_references_keep_distinct_colors_and_raw_cursor_offsets() {
        let mut store = store_with_skill();
        let buffer = &mut store.composer.buffer;
        buffer.set_text("$shuorenhua @src".into(), false);
        buffer.complete_file_reference(12..16, "@src/a\\ b");
        let text = ComposerText::new(&store);
        assert_eq!(text.text, "shuorenhua src/a b ");
        assert_eq!(store.composer.buffer.as_str(), "$shuorenhua @src/a\\ b ");
        let palette = ThemePalette::new(ColorDepth::TrueColor);
        for render in [render_welcome_composer, render_workspace_composer] {
            let area = Rect::new(0, 0, 48, 1);
            let mut buf = Buffer::empty(area);
            let mut hits = HitMap::new();
            let cursor = render(
                &mut buf,
                area,
                &text,
                ComposerView {
                    hit_map: &mut hits,
                    scroll: None,
                    edit_start: None,
                },
                (CursorVisualState::Steady, &palette),
            );
            let x = dual_mode_text_start_x(area, &text);
            assert_eq!(buf[(x, 0)].symbol(), "s");
            assert!((x..x + 10).all(|col| buf[(col, 0)].fg == palette.accent_shell));
            assert_eq!(buf[(x + 10, 0)].fg, palette.fg_primary);
            assert_eq!(buf[(x + 11, 0)].fg, palette.accent_primary);
            assert_eq!(cursor, Some(Position::new(x + 19, 0)));
            assert_eq!(hits.text.composer_byte(x + 4, 0), Some("$shuo".len()));
            assert_eq!(
                hits.text.composer_byte(x + 17, 0),
                Some("$shuorenhua @src/a\\ ".len())
            );
        }
    }

    #[test]
    fn only_complete_known_skills_in_prompt_text_hide_the_marker() {
        let mut store = store_with_skill();
        for draft in [
            "$shuo",
            "$shuorenhua-extra",
            "$HOME $5",
            "`$shuorenhua`",
            "/skills $shuorenhua",
        ] {
            store.composer.buffer.set_text(draft.into(), false);
            assert_eq!(ComposerText::new(&store).text, draft);
        }
        store
            .composer
            .buffer
            .set_text("!echo $shuorenhua".into(), false);
        assert!(ComposerText::new(&store).text.ends_with("echo $shuorenhua"));
        store
            .composer
            .buffer
            .set_text("请用 $shuorenhua，\n$shuorenhua".into(), false);
        let text = ComposerText::new(&store);
        assert_eq!(text.text, "请用 shuorenhua，\nshuorenhua");
        let lines = text.wrap(5);
        for line in lines.iter().rev().take(2) {
            assert!(
                matches!(line.highlights.as_slice(), [(range, Highlight::Skill)] if *range == (0..5))
            );
        }
    }
}
