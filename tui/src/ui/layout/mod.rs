//! Top-level scene layout orchestration and `HitMap` assembly.

mod overlays;
mod welcome;
mod workspace;

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;

use crate::contracts::HitMap;
use crate::state::store::{AppStore, SceneState};
use crate::ui::runtime::VisualRuntime;
use crate::ui::theme::{FocusRhythm, ThemePalette, compute_focus_rhythm};
use crate::ui::widgets::chrome::render_corner_status;

/// Shared read-only context passed across scene layout builders.
pub struct SceneCtx<'a> {
    pub store: &'a AppStore,
    pub visual: &'a mut VisualRuntime,
    pub rhythm: &'a FocusRhythm,
    pub palette: &'a ThemePalette,
    pub now: Instant,
    pub hit_map: &'a mut HitMap,
}

/// Composes one full read-only frame from `&AppStore` and returns its [`HitMap`].
pub fn compose_frame(
    frame: &mut Frame<'_>,
    store: &AppStore,
    visual: &mut VisualRuntime,
    now: Instant,
) -> HitMap {
    let area = frame.area();
    let buf = frame.buffer_mut();
    if store.composer.completion.is_none() {
        visual.reset_completion_fx();
    }

    let palette = ThemePalette::new(visual.color_depth);
    buf.set_style(area, Style::default().bg(palette.bg));
    let rhythm = compute_focus_rhythm(store, &palette, visual.origin, now);
    let mut hit_map = HitMap::new();

    let (mut cursor_pos, overlay_rect) = {
        let mut ctx = SceneCtx {
            store,
            visual,
            rhythm: &rhythm,
            palette: &palette,
            now,
            hit_map: &mut hit_map,
        };
        match store.ui_view.scene {
            SceneState::Welcome => {
                ctx.visual.reset_transition();
                (
                    welcome::render_welcome_scene(buf, area, &mut ctx),
                    welcome_overlay_rect(area, store),
                )
            }
            SceneState::Transitioning { started_at } => {
                (None, render_transition(buf, area, started_at, &mut ctx))
            }
            SceneState::Workspace => {
                ctx.visual.reset_transition();
                workspace::render_workspace_scene(buf, area, &mut ctx)
            }
        }
    };

    if store.ui_view.overlay.is_none()
        && store.ui_view.shell_password_prompt.is_none()
        && let Some(selection) = &store.ui_view.selection
    {
        crate::ui::widgets::selection::highlight(buf, &hit_map.text, selection, &palette);
    }
    render_corner_status(
        buf,
        area,
        store,
        &palette,
        (&mut hit_map, visual.clear_key.as_deref()),
    );

    if let (Some(overlay), Some(rect)) = (store.ui_view.overlay.as_ref(), overlay_rect) {
        let mut ctx = SceneCtx {
            store,
            visual,
            rhythm: &rhythm,
            palette: &palette,
            now,
            hit_map: &mut hit_map,
        };
        cursor_pos = overlays::render_overlay_layer(buf, area, rect, overlay, &mut ctx);
    }

    for cell in &mut buf.content {
        if cell.bg == ratatui::style::Color::Reset {
            cell.set_bg(palette.bg);
        }
    }

    if let Some(pos) = cursor_pos {
        frame.set_cursor_position(pos);
    }

    hit_map
}

fn render_transition(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    started_at: Instant,
    ctx: &mut SceneCtx<'_>,
) -> Option<Rect> {
    welcome::render_welcome_scene(buf, area, ctx);
    let progress = ctx
        .visual
        .step_welcome_dissolve(started_at, ctx.now, buf, area);
    if progress >= 0.72 {
        ctx.hit_map.clear();
        let (_, overlay_rect) = workspace::render_workspace_scene(buf, area, ctx);
        overlay_rect
    } else {
        welcome_overlay_rect(area, ctx.store)
    }
}

fn welcome_overlay_rect(area: Rect, store: &AppStore) -> Option<Rect> {
    let overlay = store.ui_view.overlay.as_ref()?;
    overlays::overlay_rect(area, None, overlay, store)
}
