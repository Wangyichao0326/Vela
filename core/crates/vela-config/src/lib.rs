//! Vela `Config` module: 4-layer TOML loading, project security guardrails,
//! credential resolution, model presets, profile snapshots, and atomic hot reload.

pub mod auth;
mod cache;
mod diagnostics;
mod files;
mod handle;
mod handlers;
mod loader;
mod metrics;
mod model_edit;
mod models_dev;
mod pipeline;
#[cfg(test)]
mod preset_tests;
mod remote;
mod saved;
mod service;
mod signed;
mod state;
mod validate;
mod worker;

pub use diagnostics::{ConfigDiagnostic, ProviderCredentialStatus, ProviderDiagnostic};
pub use files::CompanionPaths;
pub use handle::ConfigHandle;
pub use loader::{
    ConfigLoader, ConfigOverrides, ConfigPathsReport, EnvSource, MapEnv, ProcessEnv,
    RebuildConfigReport, default_config_dir, resolve_user_config_path,
};
pub use metrics::{ConfigMetrics, ConfigMetricsSnapshot};
pub use service::{CONFIG_MODULE_ID, spawn_config_module};
pub use signed::validate_preset_release;
pub use state::{
    ConfigState, CoreConfig, DEFAULT_PROFILE_ID, ExtensionsConfig, GatewayConfig, McpServerConfig,
    ProfileConfig, SessionBackend, SessionConfig, SqliteSynchronous,
};
