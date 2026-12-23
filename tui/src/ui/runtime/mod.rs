//! Pure visual runtime state (`VisualRuntime`) isolated from `AppStore`.

pub mod cache;
pub mod completion_fx;
pub mod starfield;

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use tachyonfx::{Duration as FxDuration, Effect, EffectRenderer};

use crate::state::store::CompletionState;
use crate::ui::theme::{ColorDepth, WELCOME_TRANSITION_MS, build_welcome_dissolve_effect};

pub use cache::{ItemFingerprint, RenderCache};
pub use completion_fx::{CompletionFrameFx, CompletionVisualFx};
pub use starfield::{
    BrailleCell, DEFAULT_STARFIELD_SEED, SafeRect, SafeZone, SampledStarfield, StarTier,
    StarfieldField, StarfieldMask,
};

#[derive(Debug)]
struct TransitionTracker {
    started_at: Instant,
    last_tick: Instant,
    effect: Effect,
}

/// Pure UI-local runtime holding starfield particles, incremental line cache, and effects.
#[derive(Debug)]
pub struct VisualRuntime {
    /// Reference origin timestamp for deterministic breathing & starfield drift.
    pub origin: Instant,
    /// Detected or injected terminal color depth.
    pub color_depth: ColorDepth,
    /// Deterministic welcome screen pixel starfield generator.
    pub starfield: StarfieldField,
    /// Incremental markdown/timeline line cache.
    pub cache: RenderCache,
    /// Active composer shortcut supplied by the input router for the current frame.
    pub clear_key: Option<String>,
    completion_fx: CompletionVisualFx,
    transition: Option<TransitionTracker>,
}

impl Default for VisualRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualRuntime {
    /// Creates a [`VisualRuntime`] calibrated to the current process time and terminal depth.
    #[must_use]
    pub fn new() -> Self {
        Self::with_seed_and_origin(DEFAULT_STARFIELD_SEED, Instant::now(), ColorDepth::detect())
    }

    /// Creates a deterministic [`VisualRuntime`] for `TestBackend` snapshot testing.
    #[must_use]
    pub fn with_seed_and_origin(seed: u64, origin: Instant, color_depth: ColorDepth) -> Self {
        Self {
            origin,
            color_depth,
            starfield: StarfieldField::with_seed(seed),
            cache: RenderCache::new(),
            clear_key: None,
            completion_fx: CompletionVisualFx::default(),
            transition: None,
        }
    }

    /// Clears active transition state when returning to `Welcome` or `Workspace`.
    pub fn reset_transition(&mut self) {
        self.transition = None;
    }

    /// Clears inline completion animation state when the completion popup closes.
    pub fn reset_completion_fx(&mut self) {
        self.completion_fx.reset();
    }

    /// Returns `true` while an inline completion selection/scroll transition is active.
    #[must_use]
    pub const fn has_active_completion_fx(&self) -> bool {
        self.completion_fx.needs_redraw()
    }

    /// Advances inline completion selection/scroll interpolation for the current frame.
    pub fn step_completion_fx(
        &mut self,
        completion: &CompletionState,
        max_vis: usize,
        animations: bool,
        now: Instant,
    ) -> CompletionFrameFx {
        self.completion_fx
            .step(completion, max_vis, animations, now)
    }

    /// Computes normalized transition progress (`0.0..=1.0`) and advances the dissolve effect.
    pub fn step_welcome_dissolve(
        &mut self,
        started_at: Instant,
        now: Instant,
        buf: &mut Buffer,
        area: Rect,
    ) -> f32 {
        let needs_init = self
            .transition
            .as_ref()
            .is_none_or(|tr| tr.started_at != started_at);
        if needs_init {
            self.transition = Some(TransitionTracker {
                started_at,
                last_tick: started_at,
                effect: build_welcome_dissolve_effect(),
            });
        }

        let elapsed = now.saturating_duration_since(started_at);
        let progress =
            (elapsed.as_secs_f32() * 1000.0 / f32::from(WELCOME_TRANSITION_MS)).clamp(0.0, 1.0);

        if let Some(tr) = self.transition.as_mut() {
            let delta = if now >= tr.last_tick {
                now.saturating_duration_since(tr.last_tick)
            } else {
                Duration::ZERO
            };
            tr.last_tick = now;
            let ms = u32::try_from(delta.as_millis()).unwrap_or(u32::MAX);
            buf.render_effect(&mut tr.effect, area, FxDuration::from_millis(ms));
        }

        progress
    }
}
