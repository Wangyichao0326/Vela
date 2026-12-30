//! Online UI runtime facade (`UiEngine`) encapsulating render loop, FPS ticker, and warmup.

use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::time::{Interval, MissedTickBehavior};

use crate::contracts::HitMap;
use crate::state::store::AppStore;

use super::UiError;
use super::render_loop::RenderLoop;
use super::widgets::markdown::warm_up_highlighter;

/// Online rendering subsystem controller owned by the `app` main loop.
///
/// Mirrors [`crate::input::InputEngine`] and [`crate::state::StateEngine`], owning the
/// frame-rate ticker and [`RenderLoop`] while borrowing `&mut Terminal` and `&AppStore`
/// read-only on each draw.
#[derive(Debug)]
pub struct UiEngine {
    render_loop: RenderLoop,
    ticker: Interval,
}

impl UiEngine {
    /// Initializes the render loop at `fps` Hz and starts background syntax warmup.
    #[must_use]
    pub fn start(fps: u16) -> Self {
        warm_up_highlighter();
        let render_loop = RenderLoop::new(fps);
        let ticker = build_interval(render_loop.frame_interval());
        Self {
            render_loop,
            ticker,
        }
    }

    /// Awaits the next frame tick, remaining pending while rendering is paused.
    pub async fn next_tick(&mut self) {
        if self.render_loop.is_paused() {
            std::future::pending::<()>().await;
            return;
        }
        let _ = self.ticker.tick().await;
    }

    /// Returns `true` if a terminal draw should occur at `now`.
    #[must_use]
    pub fn needs_redraw(&self, store: &AppStore, now: Instant) -> bool {
        self.render_loop.needs_redraw(store, now)
    }

    pub(crate) fn set_clear_key(&mut self, key: Option<&str>) {
        let label = &mut self.render_loop.visual_mut().clear_key;
        if label.as_deref() != key {
            *label = key.map(str::to_owned);
        }
    }

    /// Renders a frame if state changed or animations are active, skipping idle draws.
    ///
    /// # Errors
    /// Returns [`UiError::TerminalDraw`] if the underlying terminal backend fails.
    pub fn render<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        store: &AppStore,
    ) -> Result<Option<HitMap>, UiError>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        self.render_at(terminal, store, Instant::now())
    }

    /// Deterministic render entry point with explicit `now` timestamp injection.
    ///
    /// # Errors
    /// Returns [`UiError::TerminalDraw`] if the underlying terminal backend fails.
    pub fn render_at<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        store: &AppStore,
        now: Instant,
    ) -> Result<Option<HitMap>, UiError>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        self.render_loop.draw_if_needed(terminal, store, now)
    }

    /// Updates target frame rate after `/reload` and resets the internal ticker.
    pub fn set_fps(&mut self, fps: u16) {
        self.render_loop.set_fps(fps);
        self.ticker = build_interval(self.render_loop.frame_interval());
    }

    /// Returns the active frame rate in Hz.
    #[must_use]
    pub const fn fps(&self) -> u16 {
        self.render_loop.fps()
    }

    /// Suspends frame ticks and drawing during terminal lifecycle changes.
    pub fn suspend(&mut self) {
        self.render_loop.pause();
    }

    /// Resumes frame ticks and schedules an immediate full clear and redraw.
    pub fn resume(&mut self) {
        self.render_loop.resume_force_redraw();
        self.ticker = build_interval(self.render_loop.frame_interval());
    }

    /// Schedules an immediate full clear and redraw on the next frame.
    pub fn request_full_redraw(&mut self) {
        self.render_loop.request_force_redraw();
    }

    /// Returns `true` when rendering is currently suspended.
    #[must_use]
    pub const fn is_suspended(&self) -> bool {
        self.render_loop.is_paused()
    }
}

fn build_interval(period: Duration) -> Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}
