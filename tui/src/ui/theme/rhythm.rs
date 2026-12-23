//! Single-focus animation arbitrator (`Idle` cursor vs `Busy` divider rhythm).

use std::f32::consts::TAU;
use std::time::Instant;

use ratatui::style::Color;

use crate::contracts::FocusArea;
use crate::state::store::{AgentPhase, AppStore, DividerNotice, SceneState, SessionActivity};

use super::palette::ThemePalette;

/// Quantized step interval in milliseconds for low-power workspace pulsar cursor breathing.
pub const WORKSPACE_CURSOR_STEP_MS: u128 = 100;
/// Welcome screen continuous cursor breathing frequency in Hz (`~1.8s` calm cycle).
pub const CURSOR_BREATH_HZ: f32 = 0.55;
/// Duration of the welcome starfield dissolve transition in milliseconds.
pub const WELCOME_TRANSITION_MS: u16 = 300;
/// Duration of the divider error breath before settling to steady red.
pub const ERROR_PULSE_DURATION_MS: u16 = 1600;
/// Duration of the divider cancellation shrink-and-recover breath.
pub const CANCEL_PULSE_DURATION_MS: u16 = 800;
const NOTICE_MAX_SPAN: f32 = 0.34;

/// Visual state of the soft composer cursor (`│`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CursorVisualState {
    /// Cursor hidden (e.g., modal overlay open, approval bar active, or non-composer focus).
    Hidden,
    /// Smooth cosine breathing pulse (`0.0..=1.0`) used at 60Hz on Welcome or quantized in Workspace.
    SmoothPulse {
        /// Normalized luminance level (`0.0` dim slate to `1.0` crisp ice-white).
        level: f32,
    },
    /// Visible but strictly steady (non-blinking) while a task is active.
    Steady,
}

/// Visual state of the workspace composer divider.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DividerVisualState {
    /// Static resting hairline (`Idle`).
    Resting {
        /// Line color.
        color: Color,
    },
    /// Active centered symmetric breathing or pulse animation.
    Animated {
        /// Line color.
        color: Color,
        /// Fraction of the divider width highlighted around the center (`0.0..=1.0`).
        span_ratio: f32,
    },
}

/// Combined single-focus rhythm output for a single frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FocusRhythm {
    /// Soft cursor visual state.
    pub cursor: CursorVisualState,
    /// Divider visual state.
    pub divider: DividerVisualState,
    /// Whether continuous frame ticks (60Hz) are required this frame.
    pub has_active_animation: bool,
}

/// Returns the quantized workspace pulsar cursor step relative to `origin`.
#[must_use]
pub fn workspace_cursor_step(now: Instant, origin: Instant) -> u128 {
    now.saturating_duration_since(origin).as_millis() / WORKSPACE_CURSOR_STEP_MS
}

/// Returns a smooth `0.0..=1.0` cosine breathing intensity for 60Hz welcome cursor rendering.
#[must_use]
pub fn cursor_smooth_pulse(now: Instant, origin: Instant) -> f32 {
    let elapsed_secs = now.saturating_duration_since(origin).as_secs_f32();
    0.5 + 0.5 * (elapsed_secs * CURSOR_BREATH_HZ * TAU).cos()
}

/// Returns a quantized `0.0..=1.0` pulsar breathing level (`20s == 11` exact cycles) for Workspace.
#[must_use]
pub fn cursor_quantized_pulse(now: Instant, origin: Instant) -> f32 {
    let step = workspace_cursor_step(now, origin) % 200;
    let ms = u16::try_from(step * WORKSPACE_CURSOR_STEP_MS).unwrap_or(0);
    let secs = f32::from(ms) / 1000.0;
    0.5 + 0.5 * (secs * CURSOR_BREATH_HZ * TAU).cos()
}

/// Computes single-focus visual rhythm from read-only `&AppStore` and `now`.
#[must_use]
pub fn compute_focus_rhythm(
    store: &AppStore,
    palette: &ThemePalette,
    origin: Instant,
    now: Instant,
) -> FocusRhythm {
    let animations = store.config.tui_config.ui.animations;
    let active_ws = store.sessions.active_session_state();
    let activity = active_ws.map_or(&SessionActivity::Idle, |ws| &ws.activity);
    let notice = active_ws.and_then(|ws| ws.divider_notice);

    let (divider, divider_animating) =
        compute_divider_state(activity, notice, palette, animations, (origin, now));
    let cursor = compute_cursor_state(store, activity, divider_animating, (origin, now));

    let scene_animating = match store.ui_view.scene {
        SceneState::Welcome => animations && store.config.tui_config.ui.starfield,
        SceneState::Transitioning { .. } => animations,
        SceneState::Workspace => false,
    };

    FocusRhythm {
        cursor,
        divider,
        has_active_animation: divider_animating || scene_animating,
    }
}

fn compute_cursor_state(
    store: &AppStore,
    activity: &SessionActivity,
    divider_animating: bool,
    times: (Instant, Instant),
) -> CursorVisualState {
    let animations = store.config.tui_config.ui.animations;
    let (origin, now) = times;
    if store.ui_view.overlay.is_some()
        || store.ui_view.focus != FocusArea::Composer
        || matches!(activity, SessionActivity::WaitingApproval { .. })
    {
        return CursorVisualState::Hidden;
    }

    if activity.is_busy() || divider_animating || !animations {
        return CursorVisualState::Steady;
    }

    let level = if matches!(store.ui_view.scene, SceneState::Welcome)
        && store.config.tui_config.ui.starfield
    {
        cursor_smooth_pulse(now, origin)
    } else {
        cursor_quantized_pulse(now, origin)
    };
    CursorVisualState::SmoothPulse { level }
}

fn compute_divider_state(
    activity: &SessionActivity,
    notice: Option<DividerNotice>,
    palette: &ThemePalette,
    animations: bool,
    times: (Instant, Instant),
) -> (DividerVisualState, bool) {
    let (origin, now) = times;
    let elapsed_secs = now.saturating_duration_since(origin).as_secs_f32();
    match activity {
        SessionActivity::AgentRunning { phase, .. } => {
            let (color, hz, min_span) = match phase {
                AgentPhase::Thinking => (palette.accent_thinking, 0.22_f32, 0.68_f32),
                AgentPhase::Streaming => (palette.fg_primary, 0.28_f32, 0.72_f32),
                AgentPhase::ToolExecuting => (palette.accent_primary, 0.25_f32, 0.74_f32),
            };
            let span = if animations {
                breathing_span(elapsed_secs, hz, min_span)
            } else {
                1.0
            };
            (
                DividerVisualState::Animated {
                    color,
                    span_ratio: span,
                },
                animations,
            )
        }
        SessionActivity::InlineShellRunning { .. } => {
            let span = if animations {
                breathing_span(elapsed_secs, 0.30, 0.74)
            } else {
                1.0
            };
            (
                DividerVisualState::Animated {
                    color: palette.accent_shell,
                    span_ratio: span,
                },
                animations,
            )
        }
        SessionActivity::WaitingApproval { .. } => {
            let span = if animations {
                breathing_span(elapsed_secs, 0.20, 0.66)
            } else {
                1.0
            };
            (
                DividerVisualState::Animated {
                    color: palette.accent_approval,
                    span_ratio: span,
                },
                animations,
            )
        }
        SessionActivity::Idle => idle_divider_with_notice(notice, palette, animations, now),
    }
}

fn idle_divider_with_notice(
    notice: Option<DividerNotice>,
    palette: &ThemePalette,
    animations: bool,
    now: Instant,
) -> (DividerVisualState, bool) {
    let Some(notice) = notice else {
        return (
            DividerVisualState::Resting {
                color: palette.fg_subtle,
            },
            false,
        );
    };

    match notice {
        DividerNotice::Error { at } => {
            let ms =
                u16::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u16::MAX);
            if animations && ms < ERROR_PULSE_DURATION_MS {
                let t = f32::from(ms) / f32::from(ERROR_PULSE_DURATION_MS);
                let pulse = 0.84 + 0.16 * (t * TAU).cos();
                (
                    DividerVisualState::Animated {
                        color: palette.accent_error,
                        span_ratio: NOTICE_MAX_SPAN * pulse,
                    },
                    true,
                )
            } else {
                (
                    DividerVisualState::Resting {
                        color: palette.accent_error,
                    },
                    false,
                )
            }
        }
        DividerNotice::Cancelled { at } => {
            let ms =
                u16::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u16::MAX);
            if animations && ms < CANCEL_PULSE_DURATION_MS {
                let t = f32::from(ms) / f32::from(CANCEL_PULSE_DURATION_MS);
                let shrink = 1.0 - 0.16 * (t * std::f32::consts::PI).sin();
                (
                    DividerVisualState::Animated {
                        color: palette.fg_muted,
                        span_ratio: NOTICE_MAX_SPAN * shrink,
                    },
                    true,
                )
            } else {
                (
                    DividerVisualState::Resting {
                        color: palette.fg_subtle,
                    },
                    false,
                )
            }
        }
    }
}

fn breathing_span(elapsed_secs: f32, hz: f32, min_span: f32) -> f32 {
    let wave = 0.5 + 0.5 * (elapsed_secs * hz * TAU).sin();
    min_span + (1.0 - min_span) * wave
}
