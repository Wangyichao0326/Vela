//! Energy-saving render scheduler (`RenderLoop`) and deterministic offline `render_frame`.

use std::time::{Duration, Instant};

use ratatui::backend::Backend;
use ratatui::{Frame, Terminal};

use crate::config::DEFAULT_FPS;
use crate::contracts::{FocusArea, HitMap};
use crate::state::store::{AppStore, DividerNotice, SceneState, SessionActivity};

use super::UiError;
use super::layout::compose_frame;
use super::runtime::VisualRuntime;
use super::theme::{CANCEL_PULSE_DURATION_MS, ERROR_PULSE_DURATION_MS, workspace_cursor_step};

const WELCOME_ANIMATION_STEP_MS: u128 = 16;

/// Pure offline render entry point for `ratatui::TestBackend` and `RenderLoop`.
#[must_use]
pub fn render_frame(
    frame: &mut Frame<'_>,
    store: &AppStore,
    visual: &mut VisualRuntime,
    now: Instant,
) -> HitMap {
    visual.cache.tool_refresh_at = None;
    compose_frame(frame, store, visual, now)
}

/// Demand-driven terminal render loop skipping idle redraws when no animation is active.
#[derive(Debug)]
pub struct RenderLoop {
    visual: VisualRuntime,
    last_rendered_revision: Option<u64>,
    last_cursor_step: Option<u128>,
    last_welcome_step: Option<u128>,
    last_toast_expired: bool,
    paused: bool,
    force_redraw: bool,
    fps: u16,
}

impl RenderLoop {
    /// Creates a new [`RenderLoop`] configured at `fps` Hz.
    #[must_use]
    pub fn new(fps: u16) -> Self {
        Self::with_visual(fps, VisualRuntime::new())
    }

    /// Creates a [`RenderLoop`] with an explicit [`VisualRuntime`] (useful for deterministic tests).
    #[must_use]
    pub fn with_visual(fps: u16, visual: VisualRuntime) -> Self {
        Self {
            visual,
            last_rendered_revision: None,
            last_cursor_step: None,
            last_welcome_step: None,
            last_toast_expired: false,
            paused: false,
            force_redraw: true,
            fps: normalize_fps(fps),
        }
    }

    /// Updates target frame rate after `/reload`.
    pub fn set_fps(&mut self, fps: u16) {
        self.fps = normalize_fps(fps);
    }

    /// Returns the active frame rate in Hz.
    #[must_use]
    pub const fn fps(&self) -> u16 {
        self.fps
    }

    /// Returns the tick duration derived from [`Self::fps`].
    #[must_use]
    pub fn frame_interval(&self) -> Duration {
        let hz = u64::from(self.fps.max(1));
        Duration::from_nanos(1_000_000_000 / hz)
    }

    /// Suspends frame drawing.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Resumes rendering and forces a full terminal clear and redraw.
    pub fn resume_force_redraw(&mut self) {
        self.paused = false;
        self.force_redraw = true;
    }

    /// Forces a full terminal clear and redraw on the next draw pass.
    pub fn request_force_redraw(&mut self) {
        self.force_redraw = true;
    }

    /// Returns whether `RenderLoop` is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Provides mutable access to the internal [`VisualRuntime`].
    pub fn visual_mut(&mut self) -> &mut VisualRuntime {
        &mut self.visual
    }

    /// Returns `true` if a terminal draw should occur at `now`.
    #[must_use]
    pub fn needs_redraw(&self, store: &AppStore, now: Instant) -> bool {
        if self.paused {
            return false;
        }
        if self.force_redraw || self.last_rendered_revision != Some(store.revision()) {
            return true;
        }

        if self
            .visual
            .cache
            .tool_refresh_at
            .is_some_and(|at| now >= at)
        {
            return true;
        }
        let animations = store.config.tui_config.ui.animations;
        if animations
            && matches!(store.ui_view.scene, SceneState::Welcome)
            && store.config.tui_config.ui.starfield
        {
            let step = welcome_animation_step(now, self.visual.origin);
            if self.last_welcome_step != Some(step) {
                return true;
            }
        }
        if has_continuous_animation(store, animations, now) {
            return true;
        }
        if animations
            && store.composer.completion.is_some()
            && self.visual.has_active_completion_fx()
        {
            return true;
        }

        let toast_expired_now = store
            .ui_view
            .toast
            .as_ref()
            .is_some_and(|toast| toast.is_expired(now));
        if toast_expired_now && !self.last_toast_expired {
            return true;
        }

        if is_idle_cursor_blinking(store, animations) {
            let step = workspace_cursor_step(now, self.visual.origin);
            if self.last_cursor_step != Some(step) {
                return true;
            }
        }

        false
    }

    /// Draws a frame if needed and returns the resulting [`HitMap`] (`Ok(None)` when skipped).
    ///
    /// # Errors
    /// Returns [`UiError::TerminalDraw`] if `terminal.draw` or `terminal.clear` fails.
    pub fn draw_if_needed<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        store: &AppStore,
        now: Instant,
    ) -> Result<Option<HitMap>, UiError>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        if !self.needs_redraw(store, now) {
            return Ok(None);
        }

        if self.force_redraw {
            terminal
                .clear()
                .map_err(|err| UiError::TerminalDraw(err.to_string()))?;
        }

        let mut hit_map = HitMap::new();
        let visual = &mut self.visual;
        terminal
            .draw(|frame| {
                hit_map = render_frame(frame, store, visual, now);
            })
            .map_err(|err| UiError::TerminalDraw(err.to_string()))?;

        self.force_redraw = false;
        self.last_rendered_revision = Some(store.revision());
        self.last_cursor_step = Some(workspace_cursor_step(now, self.visual.origin));
        self.last_welcome_step = Some(welcome_animation_step(now, self.visual.origin));
        self.last_toast_expired = store
            .ui_view
            .toast
            .as_ref()
            .is_some_and(|toast| toast.is_expired(now));

        Ok(Some(hit_map))
    }
}

fn normalize_fps(fps: u16) -> u16 {
    if fps == 0 {
        DEFAULT_FPS
    } else {
        fps.clamp(1, 240)
    }
}

fn welcome_animation_step(now: Instant, origin: Instant) -> u128 {
    now.saturating_duration_since(origin).as_millis() / WELCOME_ANIMATION_STEP_MS
}

fn has_continuous_animation(store: &AppStore, animations: bool, now: Instant) -> bool {
    if !animations {
        return false;
    }
    match store.ui_view.scene {
        SceneState::Transitioning { .. } => return true,
        SceneState::Welcome | SceneState::Workspace => {}
    }

    let Some(ws) = store.sessions.active_session_state() else {
        return false;
    };
    if !matches!(ws.activity, SessionActivity::Idle) {
        return true;
    }
    match ws.divider_notice {
        Some(DividerNotice::Error { at }) => {
            let ms =
                u16::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u16::MAX);
            ms < ERROR_PULSE_DURATION_MS
        }
        Some(DividerNotice::Cancelled { at }) => {
            let ms =
                u16::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u16::MAX);
            ms < CANCEL_PULSE_DURATION_MS
        }
        None => false,
    }
}

fn is_idle_cursor_blinking(store: &AppStore, animations: bool) -> bool {
    if !animations || store.ui_view.overlay.is_some() || store.ui_view.focus != FocusArea::Composer
    {
        return false;
    }
    store
        .sessions
        .active_session_state()
        .is_none_or(|ws| ws.activity.is_idle())
}
