//! Main workspace spatial layout (header, sidebar, timeline, and composer with its attached overlays).

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use vela_protocol::contracts::policy::PendingApprovalItem;

use crate::config::UiConfig;
use crate::contracts::HitTarget;
use crate::i18n;
use crate::state::store::{AppStore, SessionActivity, SessionState};
use crate::ui::runtime::SafeRect;
use crate::ui::theme::ThemePalette;
use crate::ui::widgets::chrome::{render_sidebar_header, render_toast};
use crate::ui::widgets::composer::{
    ApprovalBarCtx, ComposerText, ComposerView, desired_approval_bar_height,
    desired_workspace_composer_height, render_approval_bar, render_password_prompt,
    render_workspace_composer,
};
use crate::ui::widgets::divider::render_divider;
use crate::ui::widgets::overlays::{desired_completion_height, is_list_overlay, render_queue_pill};
use crate::ui::widgets::sidebar::render_sidebar;
use crate::ui::widgets::starfield::render_starfield;
use crate::ui::widgets::timeline::{TimelineSurface, render_timeline, timeline_reading_column};
use crate::ui::widgets::{fill_surface, paint_line, rect_to_area};

use super::SceneCtx;
use super::overlays::{
    MIN_MODAL_HEIGHT, centered_completion_rect, overlay_rect, render_completion,
};

/// Columns cleared on each side of the prose column behind the floating picker so
/// the timeline prose does not peek around its compact popup.
const PICKER_WASH_SIDE_PAD: u16 = 6;
/// Rows cleared above and below the floating picker.
const PICKER_WASH_ROWS: u16 = 1;

struct WorkspaceGeometry {
    sidebar_w: u16,
    main_x: u16,
    main_w: u16,
    sidebar_rect: Option<Rect>,
    timeline_rect: Rect,
    overlay_rect: Option<Rect>,
    edge_rect: Rect,
    divider_rect: Rect,
    composer_rect: Rect,
    composer_text: ComposerText,
    show_completion: bool,
    show_queue_pill: bool,
}

/// Renders the workspace and returns the composer cursor and active overlay rectangle.
#[allow(
    clippy::too_many_lines,
    reason = "场景装配函数：侧边栏 / 时间线 / 输入区的渲染顺序即绘制层级，拆分会打乱阅读顺序"
)]
pub fn render_workspace_scene(
    buf: &mut Buffer,
    area: Rect,
    ctx: &mut SceneCtx<'_>,
) -> (Option<Position>, Option<Rect>) {
    if area.width < 12 || area.height < 4 {
        return (None, None);
    }

    let active_ws = ctx.store.sessions.active_session_state();
    let pending_approval = active_ws.and_then(|ws| match &ws.activity {
        SessionActivity::WaitingApproval { approval, .. } => {
            Some((approval, ws.queued_approvals.len()))
        }
        _ => None,
    });
    let has_queue = active_ws.is_some_and(|ws| !ws.queue.pending.is_empty());
    let geom = compute_geometry(area, ctx, pending_approval.map(|(a, _)| a), has_queue);

    if let Some(sidebar_rect) = geom.sidebar_rect {
        ctx.hit_map
            .push(rect_to_area(sidebar_rect), HitTarget::SidebarArea);
        let (sidebar_hits, sidebar_max, list_height) =
            render_sidebar(buf, sidebar_rect, ctx.store, ctx.palette);
        for (row_area, target) in sidebar_hits {
            ctx.hit_map.push(row_area, target);
        }
        ctx.hit_map.scroll_extents_mut().sidebar = Some(sidebar_max);
        ctx.hit_map.scroll_extents_mut().sidebar_visible_rows = Some(list_height);
    }

    let completion_popup_rect = compute_workspace_popup_rect(&geom, ctx);
    render_workspace_afterglow(buf, &geom, active_ws, completion_popup_rect, ctx);

    ctx.hit_map
        .push(rect_to_area(geom.timeline_rect), HitTarget::TimelineArea);
    let (hits, timeline_extents) = render_timeline(
        TimelineSurface {
            buf,
            area: geom.timeline_rect,
            text: &mut ctx.hit_map.text,
        },
        ctx.store,
        &mut ctx.visual.cache,
        ctx.palette,
        ctx.now,
    );
    for (area, target) in hits {
        ctx.hit_map.push(area, target);
    }
    let extents = ctx.hit_map.scroll_extents_mut();
    extents.timeline = timeline_extents.timeline;
    extents.timeline_answer = timeline_extents.timeline_answer;
    extents.timeline_anchor_offset = timeline_extents.timeline_anchor_offset;
    if active_ws.is_none()
        && ctx.store.ui_view.sidebar.awaiting_selection
        && geom.timeline_rect.height > 0
    {
        paint_line(
            buf,
            geom.main_x.saturating_add(2),
            geom.timeline_rect.y,
            geom.main_w.saturating_sub(2),
            &Line::from(Span::styled(
                i18n::text(ctx.store.config.language(), "session-select-after-trash"),
                ctx.palette.text_muted(),
            )),
        );
    }

    for (rect, target) in render_sidebar_header(
        buf,
        Rect::new(area.x, area.y, geom.sidebar_w, 1),
        ctx.store,
        ctx.palette,
    ) {
        ctx.hit_map.push(rect, target);
    }
    render_toast(
        buf,
        Rect::new(geom.main_x, area.y, geom.main_w, 1),
        ctx.store,
        ctx.now,
        ctx.palette,
    );

    render_edge_layer(buf, &geom, active_ws, completion_popup_rect, ctx);

    render_divider(buf, geom.divider_rect, ctx.rhythm.divider, ctx.palette);

    (
        render_workspace_input_slot(buf, &geom, pending_approval, ctx),
        geom.overlay_rect,
    )
}

fn render_workspace_input_slot(
    buf: &mut Buffer,
    geom: &WorkspaceGeometry,
    pending_approval: Option<(&PendingApprovalItem, usize)>,
    ctx: &mut SceneCtx<'_>,
) -> Option<Position> {
    if let Some(prompt) = ctx.store.ui_view.shell_password_prompt.as_ref() {
        render_password_prompt(
            buf,
            geom.composer_rect,
            prompt,
            ctx.store.config.language(),
            ctx.palette,
        )
    } else if let Some((approval, queued_count)) = pending_approval {
        let (hits, cursor) = render_approval_bar(
            buf,
            geom.composer_rect,
            ApprovalBarCtx {
                approval,
                queued_count,
                prompt: &ctx.store.ui_view.approval_prompt,
                language: ctx.store.config.language(),
                palette: ctx.palette,
            },
        );
        for (btn_area, ev) in hits {
            ctx.hit_map.push(btn_area, HitTarget::ApprovalButton(ev));
        }
        cursor
    } else {
        let pos = render_workspace_composer(
            buf,
            geom.composer_rect,
            &geom.composer_text,
            ComposerView {
                hit_map: ctx.hit_map,
                scroll: ctx.store.ui_view.composer_scroll,
                edit_start: ctx.store.ui_view.composer_edit_start,
            },
            (ctx.rhythm.cursor, ctx.palette),
        );
        let input_hit = Rect::new(
            geom.main_x,
            geom.composer_rect.y,
            geom.main_w,
            geom.composer_rect.height,
        );
        ctx.hit_map
            .push(rect_to_area(input_hit), HitTarget::ComposerArea);
        pos
    }
}

fn render_workspace_afterglow(
    buf: &mut Buffer,
    geom: &WorkspaceGeometry,
    active_ws: Option<&SessionState>,
    completion_popup_rect: Option<Rect>,
    ctx: &mut SceneCtx<'_>,
) {
    if !ctx.store.config.tui_config.ui.starfield
        || geom.timeline_rect.width < 12
        || geom.timeline_rect.height < 3
    {
        return;
    }

    let empty_mode = is_timeline_empty(active_ws);
    let mut safe_rects = Vec::with_capacity(3);
    if !empty_mode {
        let col = timeline_reading_column(geom.timeline_rect, &ctx.store.config.tui_config.ui);
        safe_rects.push(SafeRect {
            left: f32::from(col.x.saturating_sub(3)),
            top: f32::from(col.y),
            right: f32::from(col.right().saturating_add(3)),
            bottom: f32::from(col.bottom()),
            feather_x: 3.0,
            feather_y: 0.5,
        });
    }
    if let Some(popup) = completion_popup_rect {
        safe_rects.push(SafeRect::around_popup(popup));
    } else if geom.show_queue_pill {
        safe_rects.push(SafeRect::around_popup(geom.edge_rect));
    }

    let sampled = ctx.visual.starfield.sample_workspace_afterglow(
        geom.timeline_rect,
        empty_mode,
        &safe_rects,
    );
    render_starfield(buf, geom.timeline_rect, sampled, ctx.palette);
}

fn is_timeline_empty(active_ws: Option<&SessionState>) -> bool {
    active_ws.is_none_or(|ws| {
        ws.timeline.is_empty()
            && ws.stream.as_ref().is_none_or(|s| {
                s.thinking_text.is_empty()
                    && s.citations.is_empty()
                    && s.web_searches.is_empty()
                    && s.assistant_text.is_empty()
                    && s.visible_tool_calls().next().is_none()
            })
    })
}

fn compute_workspace_popup_rect(geom: &WorkspaceGeometry, ctx: &SceneCtx<'_>) -> Option<Rect> {
    if !geom.show_completion {
        return None;
    }
    let completion = ctx.store.composer.completion.as_ref()?;
    let language = ctx.store.config.language();
    if completion.is_file_picker() {
        let timeline = geom.timeline_rect;
        let column = timeline_reading_column(timeline, &ctx.store.config.tui_config.ui);
        let height = desired_completion_height(completion).min(timeline.height);
        let y = timeline.y + (timeline.height - height) / 2;
        return Some(centered_completion_rect(
            Rect::new(column.x, y, column.width, height),
            column.width,
            completion,
            language,
        ));
    }
    let column = geom.edge_rect;
    Some(centered_completion_rect(
        column,
        column.width,
        completion,
        language,
    ))
}

fn render_edge_layer(
    buf: &mut Buffer,
    geom: &WorkspaceGeometry,
    active_ws: Option<&SessionState>,
    completion_popup_rect: Option<Rect>,
    ctx: &mut SceneCtx<'_>,
) {
    if let (Some(popup_rect), Some(completion)) = (
        completion_popup_rect,
        ctx.store.composer.completion.as_ref(),
    ) {
        if completion.is_file_picker() {
            // The popup keeps its compact look; only the cleared backdrop grows.
            clear_picker_backdrop(
                buf,
                geom.timeline_rect,
                popup_rect,
                &ctx.store.config.tui_config.ui,
                ctx.palette,
            );
        }
        render_completion(
            buf,
            popup_rect,
            completion,
            active_ws.map(|ws| &ws.activity),
            ctx,
        );
    } else if geom.show_queue_pill
        && let Some(ws) = active_ws
    {
        for (btn_area, ev) in render_queue_pill(
            buf,
            geom.edge_rect,
            &ws.queue,
            ctx.store.config.language(),
            ctx.palette,
        ) {
            ctx.hit_map.push(btn_area, HitTarget::QueueAction(ev));
        }
    }
}

/// Clears the timeline prose behind the floating picker. The popup itself stays
/// compact, but the washed area reaches across the reading column so no text peeks
/// around its edges.
fn clear_picker_backdrop(
    buf: &mut Buffer,
    timeline: Rect,
    popup: Rect,
    ui: &UiConfig,
    palette: &ThemePalette,
) {
    let column = timeline_reading_column(timeline, ui);
    let x = column
        .x
        .saturating_sub(PICKER_WASH_SIDE_PAD)
        .max(timeline.x);
    let right = column
        .right()
        .saturating_add(PICKER_WASH_SIDE_PAD)
        .min(timeline.right());
    let top = popup.y.saturating_sub(PICKER_WASH_ROWS).max(timeline.y);
    let bottom = popup
        .bottom()
        .saturating_add(PICKER_WASH_ROWS)
        .min(timeline.bottom());
    fill_surface(
        buf,
        Rect::new(x, top, right.saturating_sub(x), bottom.saturating_sub(top)),
        Style::new().bg(palette.bg),
    );
}

fn compute_geometry(
    area: Rect,
    ctx: &SceneCtx<'_>,
    pending_approval: Option<&PendingApprovalItem>,
    has_queue: bool,
) -> WorkspaceGeometry {
    let sidebar_w = visible_sidebar_width(area.width, ctx.store.ui_view.sidebar.open);
    let sidebar_open = sidebar_w > 0;
    let main_x = area.x.saturating_add(sidebar_w);
    let main_w = area.width.saturating_sub(sidebar_w);
    let reading_column = timeline_reading_column(
        Rect::new(main_x, area.y, main_w, area.height),
        &ctx.store.config.tui_config.ui,
    );
    let composer_w = reading_column.width.saturating_sub(2);

    let bottom_pad = u16::from(area.height >= 10);
    let (composer_text, composer_h) = workspace_input_layout(
        ctx.store,
        composer_w,
        area.height,
        area.height.saturating_sub(3 + bottom_pad),
        pending_approval,
    );

    let status_y = area.bottom().saturating_sub(1);
    let composer_y = status_y
        .saturating_sub(bottom_pad)
        .saturating_sub(composer_h);
    let divider_y = composer_y.saturating_sub(1);
    let divider_column = if sidebar_open { reading_column } else { area };

    let body_top = area.y.saturating_add(1);
    let main_above_divider_h = divider_y.saturating_sub(body_top);
    let popup_area = Rect::new(
        reading_column.x,
        body_top,
        reading_column.width,
        main_above_divider_h,
    );
    let overlay = ctx.store.ui_view.overlay.as_ref();
    let overlay_rect =
        overlay.and_then(|overlay| overlay_rect(area, Some(popup_area), overlay, ctx.store));
    let list_height = overlay_rect
        .filter(|_| overlay.is_some_and(is_list_overlay))
        .map_or(0, |rect| rect.height);
    let edge = edge_reservation(ctx.store, list_height, has_queue, main_above_divider_h);

    let timeline_h = main_above_divider_h.saturating_sub(edge.height);
    let sidebar_rect = sidebar_open.then(|| {
        Rect::new(
            area.x,
            area.y.saturating_add(1),
            sidebar_w,
            main_above_divider_h.saturating_sub(1),
        )
    });

    WorkspaceGeometry {
        sidebar_w,
        main_x,
        main_w,
        sidebar_rect,
        timeline_rect: Rect::new(main_x, body_top, main_w, timeline_h),
        overlay_rect,
        edge_rect: Rect::new(
            popup_area.x,
            popup_area.bottom().saturating_sub(edge.height),
            popup_area.width,
            edge.height,
        ),
        divider_rect: Rect::new(divider_column.x, divider_y, divider_column.width, 1),
        composer_text,
        composer_rect: Rect::new(reading_column.x + 1, composer_y, composer_w, composer_h),
        show_completion: edge.show_completion,
        show_queue_pill: edge.show_queue_pill,
    }
}

/// Rows reserved at the bottom edge above the divider for the completion popup,
/// list overlays, or the paused-queue pill.
struct EdgeReservation {
    height: u16,
    show_completion: bool,
    show_queue_pill: bool,
}

fn edge_reservation(
    store: &AppStore,
    list_height: u16,
    has_queue: bool,
    main_above_divider_h: u16,
) -> EdgeReservation {
    let completion = store
        .composer
        .completion
        .as_ref()
        .filter(|_| list_height == 0 && store.ui_view.shell_password_prompt.is_none());
    // The open-file picker floats in the middle of the timeline, so it must not
    // reserve rows at the bottom edge or shrink the timeline behind it.
    let attached_completion_h = completion.map_or(0, |completion| {
        if completion.is_file_picker() {
            0
        } else {
            desired_completion_height(completion).min(main_above_divider_h)
        }
    });
    let show_completion = completion.is_some() && main_above_divider_h > 0;
    let show_queue_pill =
        list_height == 0 && completion.is_none() && has_queue && main_above_divider_h >= 2;
    EdgeReservation {
        height: list_height
            .max(attached_completion_h)
            .max(u16::from(show_queue_pill)),
        show_completion,
        show_queue_pill,
    }
}

fn visible_sidebar_width(width: u16, open: bool) -> u16 {
    if !open || width < 48 {
        return 0;
    }
    u16::try_from((usize::from(width) * 24 / 100).clamp(22, 34))
        .unwrap_or(24)
        .min(width / 2)
}

fn workspace_input_layout(
    store: &AppStore,
    composer_width: u16,
    viewport_rows: u16,
    body_available: u16,
    pending_approval: Option<&PendingApprovalItem>,
) -> (ComposerText, u16) {
    let text = ComposerText::new(store);
    let desired = if store.ui_view.shell_password_prompt.is_some() {
        1
    } else if let Some(approval) = pending_approval {
        desired_approval_bar_height(approval, composer_width)
    } else {
        desired_workspace_composer_height(&text, composer_width, viewport_rows)
    };
    let modal_rows = if store.ui_view.overlay.is_some() {
        MIN_MODAL_HEIGHT
    } else {
        0
    };
    (
        text,
        desired.min(body_available.saturating_sub(modal_rows).max(1)),
    )
}
