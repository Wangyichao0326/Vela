//! Startup configuration options, cross-platform data paths, and module config mapping.

mod mapping;
mod paths;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vela_config::{ConfigDiagnostic, ConfigOverrides, EnvSource, SessionBackend};
use vela_protocol::{PolicyMode, ProfileId};

pub(crate) use mapping::{
    MappedModuleConfigs, build_module_configs, resolve_options_working_directory,
};
pub(crate) use paths::resolve_sqlite_db_path;

/// Default grace timeout for draining `Active` modules during shutdown (`5s`).
pub const DEFAULT_ACTIVE_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Default grace timeout for flushing `Passive` storage/config modules during shutdown (`3s`).
pub const DEFAULT_PASSIVE_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Two-phase graceful shutdown timeouts applied when stopping [`crate::VelaCore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownGraceConfig {
    /// Grace window for draining `Active` modules (`Gateway`, `Orchestrator`, `Tool`, `Model`, etc.).
    pub active: Duration,
    /// Grace window for flushing `Passive` modules (`Session`, `Config`).
    pub passive: Duration,
}

impl Default for ShutdownGraceConfig {
    fn default() -> Self {
        Self {
            active: DEFAULT_ACTIVE_SHUTDOWN_GRACE,
            passive: DEFAULT_PASSIVE_SHUTDOWN_GRACE,
        }
    }
}

/// Startup options accepted by [`crate::VelaCore::boot`].
#[derive(Clone, Default)]
pub struct VelaOptions {
    /// Working directory directory (`None` resolves via `std::env::current_dir()`).
    pub working_directory: Option<PathBuf>,
    /// Explicit global TOML config file path overriding `VELA_CORE_CONFIG` and OS defaults.
    pub user_config_path: Option<PathBuf>,
    /// Optional default profile override.
    pub default_profile: Option<ProfileId>,
    /// Optional default model override (`provider/model`).
    pub default_model: Option<String>,
    /// Optional log level override.
    pub log_level: Option<String>,
    /// Optional policy mode override applied to the resolved default profile.
    pub policy_mode: Option<PolicyMode>,
    /// Optional session storage backend override (`Sqlite` or `InMemory`).
    pub session_backend: Option<SessionBackend>,
    /// Explicit `SQLite` database file or directory path overriding config and OS defaults.
    pub session_db_path: Option<PathBuf>,
    /// Optional environment variable lookup source (`None` uses process environment).
    pub env: Option<Arc<dyn EnvSource>>,
    /// Ignore existing TOML config files and boot with built-in defaults plus env/CLI overrides.
    pub ignore_config: bool,
    /// Back up global configuration and selections, then restore defaults before booting.
    pub rebuild_config: bool,
    /// Two-phase graceful shutdown timeouts.
    pub shutdown_grace: ShutdownGraceConfig,
}

impl std::fmt::Debug for VelaOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VelaOptions")
            .field("working_directory", &self.working_directory)
            .field("user_config_path", &self.user_config_path)
            .field("default_profile", &self.default_profile)
            .field("default_model", &self.default_model)
            .field("log_level", &self.log_level)
            .field("policy_mode", &self.policy_mode)
            .field("session_backend", &self.session_backend)
            .field("session_db_path", &self.session_db_path)
            .field("has_custom_env", &self.env.is_some())
            .field("ignore_config", &self.ignore_config)
            .field("rebuild_config", &self.rebuild_config)
            .field("shutdown_grace", &self.shutdown_grace)
            .finish()
    }
}

impl VelaOptions {
    /// Creates default [`VelaOptions`] using process environment and standard OS paths.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the working directory directory.
    #[must_use]
    pub fn with_working_directory(mut self, path: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(path.into());
        self
    }

    /// Sets an explicit user global config file path.
    #[must_use]
    pub fn with_user_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.user_config_path = Some(path.into());
        self
    }

    /// Sets an explicit `SQLite` database file or directory path.
    #[must_use]
    pub fn with_session_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.session_db_path = Some(path.into());
        self
    }

    /// Overrides the session storage backend.
    #[must_use]
    pub const fn with_session_backend(mut self, backend: SessionBackend) -> Self {
        self.session_backend = Some(backend);
        self
    }

    /// Overrides the default profile identifier.
    #[must_use]
    pub fn with_default_profile(mut self, profile: ProfileId) -> Self {
        self.default_profile = Some(profile);
        self
    }

    /// Overrides the default model route (`provider/model`).
    #[must_use]
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// Overrides the effective policy mode.
    #[must_use]
    pub const fn with_policy_mode(mut self, mode: PolicyMode) -> Self {
        self.policy_mode = Some(mode);
        self
    }

    /// Overrides the tracing log level.
    #[must_use]
    pub fn with_log_level(mut self, level: impl Into<String>) -> Self {
        self.log_level = Some(level.into());
        self
    }

    /// Supplies a custom [`EnvSource`] (primarily for isolated tests).
    #[must_use]
    pub fn with_env(mut self, env: Arc<dyn EnvSource>) -> Self {
        self.env = Some(env);
        self
    }

    /// Ignores existing TOML configuration files and boots with built-in defaults.
    #[must_use]
    pub const fn with_ignore_config(mut self, ignore: bool) -> Self {
        self.ignore_config = ignore;
        self
    }

    /// Backs up user-global configuration and selections and restores defaults before booting.
    #[must_use]
    pub const fn with_rebuild_config(mut self, rebuild: bool) -> Self {
        self.rebuild_config = rebuild;
        self
    }

    pub(crate) fn into_config_overrides(self, working_directory: PathBuf) -> ConfigOverrides {
        ConfigOverrides {
            user_config_path: self.user_config_path,
            working_directory: Some(working_directory),
            default_profile: self.default_profile,
            default_model: self.default_model,
            log_level: self.log_level,
            policy_mode: self.policy_mode,
            session_backend: self.session_backend,
            ignore_config_files: self.ignore_config,
        }
    }
}

/// Resolved filesystem paths used by [`crate::VelaCore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePathsReport {
    /// Effective working directory.
    pub working_directory: PathBuf,
    /// Effective user-global `core.toml` path.
    pub user_core_config: Option<PathBuf>,
    /// Whether the user-global `core.toml` path is required to exist.
    pub user_core_config_required: bool,
    /// Provider accounts, optional picker templates and runtime selections.
    pub companions: Option<vela_config::CompanionPaths>,
    /// User-global config directory.
    pub global_config_dir: Option<PathBuf>,
    /// Project-local `.vela/core.toml` path.
    pub project_core_config: Option<PathBuf>,
    /// Effective session backend (`Sqlite` or `InMemory`).
    pub session_backend: SessionBackend,
    /// Resolved `SQLite` database path when `session_backend` is [`SessionBackend::Sqlite`].
    pub session_db_path: Option<PathBuf>,
}

/// Credential-redacted configuration validation summary returned by [`crate::VelaCore::check_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigCheckReport {
    /// Resolved paths used during validation.
    pub paths: CorePathsReport,
    /// Redacted provider and profile diagnostic snapshot.
    pub diagnostic: ConfigDiagnostic,
    /// Effective global policy mode override, if configured.
    pub policy_mode: Option<PolicyMode>,
    /// Effective minimum log level.
    pub log_level: String,
    /// Human-readable `web_search` routing mode summary.
    pub web_search: String,
    /// Configured MCP server names and whether each is enabled.
    pub mcp_servers: Vec<(String, bool)>,
    /// Configured additional user skill directories.
    pub skill_dirs: Vec<PathBuf>,
}
