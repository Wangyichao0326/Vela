//! Welcome screen spatial layout (`45%` anchor, starfield safe zone, and completion).

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};

use crate::contracts::HitTarget;
use crate::state::store::CompletionTrigger;
use crate::ui::runtime::{SafeRect, SafeZone, StarfieldMask};
use crate::ui::widgets::chrome::render_toast;
use crate::ui::widgets::composer::{
    ComposerText, ComposerView, composer_wrap_width, dual_mode_text_start_x,
    render_welcome_composer,
};
use crate::ui::widgets::overlays::{COMMAND_PREFIX_WIDTH, desired_completion_height};
use crate::ui::widgets::rect_to_area;
use crate::ui::widgets::starfield::render_starfield;

use super::SceneCtx;
use super::overlays::{centered_completion_rect, render_completion};

/// Renders the pixel-starfield welcome scene, records [`HitMap`] targets, and returns composer cursor.
pub fn render_welcome_scene(
    buf: &mut Buffer,
    area: Rect,
    ctx: &mut SceneCtx<'_>,
) -> Option<Position> {
    if area.width == 0 || area.height < 3 {
        return None;
    }

    let lane_w = u16::try_from((usize::from(area.width) * 75 / 100).clamp(20, 68))
        .unwrap_or(area.width)
        .min(area.width);
    let text = ComposerText::new(ctx.store);
    let composer_w = welcome_composer_width(text.max_line_width(), lane_w);
    let wrapped_rows = text.row_count(composer_wrap_width(composer_w));
    let max_comp_h = (area.height / 3).clamp(1, 8);
    let comp_h = u16::try_from(wrapped_rows)
        .unwrap_or(u16::MAX)
        .clamp(1, max_comp_h);

    let anchor_off = u16::try_from(u32::from(area.height) * 45 / 100).unwrap_or(0);
    let anchor_y = area.y.saturating_add(anchor_off);
    let comp_y = anchor_y.saturating_sub(comp_h / 2).clamp(
        area.y.saturating_add(1),
        area.bottom().saturating_sub(comp_h + 1).max(area.y),
    );
    let comp_x = area.x + area.width.saturating_sub(composer_w) / 2;
    let composer_rect = Rect::new(comp_x, comp_y, composer_w, comp_h);
    let popup_rect = compute_welcome_popup_rect(area, lane_w, composer_rect, &text, ctx);

    if ctx.store.config.tui_config.ui.starfield {
        let mask = StarfieldMask {
            zone: compute_welcome_safe_zone(area, composer_rect, text.max_line_width()),
            popup: popup_rect.map(SafeRect::around_popup),
        };
        render_welcome_starfield(buf, area, mask, ctx);
    }

    let cursor_pos = render_welcome_composer(
        buf,
        composer_rect,
        &text,
        ComposerView {
            hit_map: ctx.hit_map,
            scroll: ctx.store.ui_view.composer_scroll,
            edit_start: ctx.store.ui_view.composer_edit_start,
        },
        (ctx.rhythm.cursor, ctx.palette),
    );
    ctx.hit_map
        .push(rect_to_area(composer_rect), HitTarget::ComposerArea);

    if let (Some(completion), Some(popup_rect)) =
        (ctx.store.composer.completion.as_ref(), popup_rect)
    {
        render_completion(buf, popup_rect, completion, None, ctx);
    }

    render_toast(
        buf,
        Rect::new(area.x, area.y, area.width, 1),
        ctx.store,
        ctx.now,
        ctx.palette,
    );
    cursor_pos
}

fn render_welcome_starfield(
    buf: &mut Buffer,
    area: Rect,
    mask: StarfieldMask,
    ctx: &mut SceneCtx<'_>,
) {
    let elapsed_secs = if ctx.store.config.tui_config.ui.animations {
        ctx.now
            .saturating_duration_since(ctx.visual.origin)
            .as_secs_f32()
    } else {
        0.0
    };
    let sampled =
        ctx.visual
            .starfield
            .sample_smooth_masked(area, elapsed_secs, mask, ctx.palette.depth);
    render_starfield(buf, area, sampled, ctx.palette);
}

fn compute_welcome_popup_rect(
    area: Rect,
    lane_w: u16,
    composer_rect: Rect,
    text: &ComposerText,
    ctx: &SceneCtx<'_>,
) -> Option<Rect> {
    let completion = ctx.store.composer.completion.as_ref()?;
    let top = area.y + 1;
    let bottom = area.bottom() - 1;
    let space_above = composer_rect.y.saturating_sub(top);
    let space_below = bottom.saturating_sub(composer_rect.bottom());
    let popup_h = desired_completion_height(completion).min(space_above.max(space_below));
    if popup_h == 0 {
        return None;
    }
    let popup_y = if space_below >= popup_h {
        composer_rect.bottom() + u16::from(space_below > popup_h)
    } else {
        composer_rect.y - popup_h - u16::from(space_above > popup_h)
    };

    let mut popup = centered_completion_rect(
        Rect::new(area.x, popup_y, area.width, popup_h),
        lane_w,
        completion,
        ctx.store.config.language(),
    );
    if let CompletionTrigger::Shell { range } = &completion.trigger {
        let token_col = text.column_at(range.start, composer_wrap_width(composer_rect.width));
        let lane_x = area.x + (area.width - lane_w) / 2;
        let text_start_x = dual_mode_text_start_x(composer_rect, text);
        let anchor_x = text_start_x
            .max(lane_x)
            .saturating_add(u16::try_from(token_col).unwrap_or(0));
        let prefix_w = u16::try_from(COMMAND_PREFIX_WIDTH).unwrap_or(4);
        let max_x = lane_x + (lane_w - popup.width);
        popup.x = anchor_x.saturating_sub(prefix_w).clamp(lane_x, max_x);
    }

    Some(popup)
}

fn compute_welcome_safe_zone(area: Rect, composer_rect: Rect, max_line_width: usize) -> SafeZone {
    let max_content_width = composer_wrap_width(composer_rect.width);
    let content_cols = max_line_width.saturating_add(1).min(max_content_width);
    let content_f = f32::from(u16::try_from(content_cols).unwrap_or(composer_rect.width));
    let radius_x = safe_zone_radius_x(content_f, composer_rect.width);
    SafeZone {
        center_x: f32::from(area.x) + f32::from(area.width) / 2.0,
        center_y: f32::from(composer_rect.y) + f32::from(composer_rect.height) / 2.0,
        radius_x,
        radius_y: (f32::from(composer_rect.height) * 0.5) + 1.5,
    }
}

fn welcome_composer_width(max_line_width: usize, max_width: u16) -> u16 {
    let content_width = max_line_width.saturating_add(1);
    u16::try_from(content_width.saturating_add(2))
        .unwrap_or(max_width)
        .min(max_width)
        .max(1)
}

fn safe_zone_radius_x(content_width: f32, composer_width: u16) -> f32 {
    let upper = (f32::from(composer_width) * 0.5) + 1.5;
    (content_width * 0.5 + 1.5).clamp(1.0, upper)
}

#[cfg(test)]
mod tests {
    use super::{safe_zone_radius_x, welcome_composer_width};

    #[test]
    fn composer_width_tracks_content_and_respects_safe_lane() {
        assert_eq!(welcome_composer_width(0, 68), 3);
        assert_eq!(welcome_composer_width(5, 68), 8);
        assert_eq!(welcome_composer_width(4, 68), 7);
        assert_eq!(welcome_composer_width(80, 68), 68);
    }

    #[test]
    fn safe_zone_radius_scales_with_content_and_handles_narrow_composers() {
        for width in 0..=12 {
            let small_radius = safe_zone_radius_x(1.0, width);
            let large_radius = safe_zone_radius_x(8.0, width);
            assert!(small_radius.is_finite());
            assert!(small_radius <= f32::from(width) * 0.5 + 1.5);
            assert!(large_radius >= small_radius);
        }
    }
}
