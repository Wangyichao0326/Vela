//! Read-only rendering pipeline (`engine`, `render_loop`, `runtime`, `layout`, `widgets`, `theme`).
//!
//! External callers interact solely through curated facades:
//! - Online runtime (`app`): [`UiEngine`], [`UiError`]
//! - Offline deterministic testing: [`RenderLoop`], [`VisualRuntime`], [`render_frame`],
//!   [`ColorDepth`], [`DEFAULT_STARFIELD_SEED`]

mod engine;
mod layout;
mod render_loop;
mod runtime;
mod theme;
mod widgets;

use thiserror::Error;

pub use engine::UiEngine;
pub use render_loop::{RenderLoop, render_frame};
pub use runtime::{DEFAULT_STARFIELD_SEED, VisualRuntime};
pub use theme::ColorDepth;

/// Error raised during terminal frame rendering.
#[derive(Debug, Error)]
pub enum UiError {
    /// Underlying `ratatui` backend draw or clear failure.
    #[error("terminal draw failed: {0}")]
    TerminalDraw(String),
}
