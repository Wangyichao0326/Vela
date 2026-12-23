//! Pure visual transient animation state for the inline completion popup.

use std::time::Instant;

use crate::state::store::{CompletionState, CompletionTrigger};

/// Duration of selection foreground color crossfade/bloom in milliseconds.
pub const COMPLETION_SELECT_GLIDE_MS: u128 = 120;
/// Duration of circular wheel step and newly exposed edge row fade-in in milliseconds.
pub const COMPLETION_SCROLL_ANIM_MS: u128 = 150;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionFxKey {
    is_slash: bool,
    query: String,
    item_count: usize,
}

impl CompletionFxKey {
    fn from_state(completion: &CompletionState) -> Self {
        Self {
            is_slash: matches!(completion.trigger, CompletionTrigger::Slash),
            query: completion.query.clone(),
            item_count: completion.items.len(),
        }
    }
}

/// Resolved per-frame interpolation snapshot consumed by `render_completion_popup`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompletionFrameFx {
    /// Active center item index in circular wheel mode (`items.len() > max_vis`).
    pub display_center: usize,
    /// Previously selected candidate index fading down in non-scrolling mode, if animating.
    pub fading_from: Option<usize>,
    /// Normalized progress (`0.0..=1.0`) of selection highlight glide/bloom.
    pub select_progress: f32,
    /// Normalized progress (`0.0..=1.0`) of wheel step / edge row fade-in.
    pub scroll_progress: f32,
    /// Signed scroll direction (`-1` moved toward prev/top, `+1` moved toward next/bottom, `0` none).
    pub scroll_dir: i8,
}

impl CompletionFrameFx {
    /// Returns a settled, non-animating snapshot centered on `display_center`.
    #[must_use]
    pub const fn settled(display_center: usize) -> Self {
        Self {
            display_center,
            fading_from: None,
            select_progress: 1.0,
            scroll_progress: 1.0,
            scroll_dir: 0,
        }
    }
}

/// UI-local animation tracker for inline completion wheel rotation and highlight glide.
#[derive(Debug, Default)]
pub struct CompletionVisualFx {
    key: Option<CompletionFxKey>,
    from_sel: Option<usize>,
    to_sel: usize,
    select_started_at: Option<Instant>,
    from_center: usize,
    to_center: usize,
    scroll_started_at: Option<Instant>,
    settled: bool,
}

impl CompletionVisualFx {
    /// Clears active completion animation state when the popup closes.
    pub fn reset(&mut self) {
        self.key = None;
        self.from_sel = None;
        self.to_sel = 0;
        self.select_started_at = None;
        self.from_center = 0;
        self.to_center = 0;
        self.scroll_started_at = None;
        self.settled = true;
    }

    /// Returns `true` while a selection/wheel transition still needs a frame redraw.
    #[must_use]
    pub const fn needs_redraw(&self) -> bool {
        self.key.is_some() && !self.settled
    }

    /// Advances visual interpolation for `completion` at `now` and returns per-frame FX state.
    pub fn step(
        &mut self,
        completion: &CompletionState,
        max_vis: usize,
        animations: bool,
        now: Instant,
    ) -> CompletionFrameFx {
        let len = completion.items.len();
        let target_sel = if len == 0 {
            0
        } else {
            completion.selected.min(len - 1)
        };
        if !animations || len == 0 {
            self.snap(CompletionFxKey::from_state(completion), target_sel);
            return CompletionFrameFx::settled(target_sel);
        }

        let next_key = CompletionFxKey::from_state(completion);
        if self.key.as_ref() != Some(&next_key) {
            self.snap(next_key, target_sel);
            return CompletionFrameFx::settled(target_sel);
        }

        let is_circular = len > max_vis && max_vis > 0;
        let cur_scr_t = ease_out_quad(progress_at(
            self.scroll_started_at,
            COMPLETION_SCROLL_ANIM_MS,
            now,
        ));
        let cur_display_center = if is_circular {
            interpolate_circular(self.from_center, self.to_center, len, cur_scr_t)
        } else {
            target_sel
        };

        if target_sel != self.to_sel {
            self.from_sel = Some(self.to_sel);
            self.to_sel = target_sel;
            self.select_started_at = Some(now);
            if is_circular {
                self.from_center = cur_display_center;
                self.to_center = target_sel;
                self.scroll_started_at = Some(now);
            }
            self.settled = false;
        }

        let raw_sel_t = progress_at(self.select_started_at, COMPLETION_SELECT_GLIDE_MS, now);
        let raw_scr_t = progress_at(self.scroll_started_at, COMPLETION_SCROLL_ANIM_MS, now);
        let select_progress = ease_out_quad(raw_sel_t);
        let scroll_progress = ease_out_quad(raw_scr_t);

        let (display_center, scroll_dir, fading_from) = if is_circular {
            let delta = signed_circular_delta(self.from_center, self.to_center, len);
            let dir = match delta.cmp(&0) {
                std::cmp::Ordering::Greater => 1,
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
            };
            let center =
                interpolate_circular(self.from_center, self.to_center, len, scroll_progress);
            (center, dir, None)
        } else {
            (target_sel, 0, self.from_sel.filter(|_| raw_sel_t < 1.0))
        };

        if raw_sel_t >= 1.0 && raw_scr_t >= 1.0 {
            self.settled = true;
            self.from_sel = None;
            self.from_center = self.to_center;
            self.select_started_at = None;
            self.scroll_started_at = None;
        }

        CompletionFrameFx {
            display_center,
            fading_from,
            select_progress,
            scroll_progress,
            scroll_dir,
        }
    }

    fn snap(&mut self, key: CompletionFxKey, sel: usize) {
        self.key = Some(key);
        self.from_sel = None;
        self.to_sel = sel;
        self.select_started_at = None;
        self.from_center = sel;
        self.to_center = sel;
        self.scroll_started_at = None;
        self.settled = true;
    }
}

fn progress_at(started_at: Option<Instant>, duration_ms: u128, now: Instant) -> f32 {
    let Some(start) = started_at else {
        return 1.0;
    };
    if duration_ms == 0 {
        return 1.0;
    }
    let elapsed_ms = now.saturating_duration_since(start).as_millis();
    if elapsed_ms >= duration_ms {
        return 1.0;
    }
    let e = u32::try_from(elapsed_ms).unwrap_or(u32::MAX);
    let d = u32::try_from(duration_ms).unwrap_or(u32::MAX);
    #[allow(clippy::cast_precision_loss)]
    {
        (e as f32 / d as f32).clamp(0.0, 1.0)
    }
}

fn ease_out_quad(t: f32) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    1.0 - (1.0 - clamped) * (1.0 - clamped)
}

fn signed_circular_delta(from: usize, to: usize, len: usize) -> isize {
    if len == 0 {
        return 0;
    }
    let f = from % len;
    let t = to % len;
    if f == t {
        return 0;
    }
    let forward = (t + len - f) % len;
    let backward = (f + len - t) % len;
    if forward <= backward {
        isize::try_from(forward).unwrap_or(isize::MAX)
    } else {
        -isize::try_from(backward).unwrap_or(isize::MAX)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn interpolate_circular(from: usize, to: usize, len: usize, t: f32) -> usize {
    if len == 0 {
        return 0;
    }
    let alpha = t.clamp(0.0, 1.0);
    let f = from % len;
    let target = to % len;
    if f == target || alpha >= 1.0 {
        return target;
    }
    if alpha <= 0.0 {
        return f;
    }
    let delta = signed_circular_delta(f, target, len);
    let abs_delta = delta.unsigned_abs();
    // Single-step wheel move snaps to target immediately so the new edge row fades in cleanly.
    if abs_delta <= 1 {
        return target;
    }
    let step = ((abs_delta as f32) * alpha).round() as usize;
    let bounded = step.min(abs_delta);
    if delta > 0 {
        (f + bounded) % len
    } else {
        (f + len - (bounded % len)) % len
    }
}
