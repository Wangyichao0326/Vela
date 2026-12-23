//! Terminal user interface for Vela.

pub mod app;
pub mod config;
pub mod contracts;
pub mod i18n;
pub mod input;
mod path_link;
pub mod state;
pub mod ui;

/// TUI display version string derived from the workspace package version (`CARGO_PKG_VERSION`).
pub const TUI_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// Formatted header badge string for the top-right workspace chrome, derived from `CARGO_PKG_VERSION`.
pub const APP_VERSION_LABEL: &str = concat!("Vela (v", env!("CARGO_PKG_VERSION"), ")");
