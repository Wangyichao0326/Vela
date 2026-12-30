//! Four-layer TOML file loader, environment abstraction, and CLI overrides.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use vela_protocol::contracts::config::{ConfigReloadError, ModelPresets, PresetError};
use vela_protocol::{PolicyMode, ProfileId};

use crate::files::{CompanionPaths, GlobalFiles};
use crate::pipeline::{
    MergedConfig, RawConfig, merge_project_layer, parse_session_backend, reload_err,
};
use crate::state::{ConfigState, SessionBackend};
use crate::validate::validate_and_build;

/// Environment variable lookup abstraction enabling deterministic isolated tests.
pub trait EnvSource: Send + Sync {
    /// Returns the value of environment variable `name`, or `None` if unset.
    fn get_var(&self, name: &str) -> Option<String>;
}

/// Production [`EnvSource`] backed by [`std::env::var`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// In-memory [`EnvSource`] backed by a map for deterministic testing.
#[derive(Debug, Clone, Default)]
pub struct MapEnv {
    vars: BTreeMap<String, String>,
}

impl MapEnv {
    /// Creates an empty [`MapEnv`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an environment variable entry.
    #[must_use]
    pub fn with_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }
}

impl EnvSource for MapEnv {
    fn get_var(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }
}

/// Explicit Layer 4 startup/CLI overrides applied on top of TOML files and `VELA_*` variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigOverrides {
    /// Explicit user-global config file path overriding `VELA_CORE_CONFIG` and the OS default.
    pub user_config_path: Option<PathBuf>,
    /// Active working directory used to locate `<workspace>/.vela/core.toml`.
    pub working_directory: Option<PathBuf>,
    /// Explicit default profile override (e.g., `--profile`).
    pub default_profile: Option<ProfileId>,
    /// Explicit default model override (`provider/model`, e.g., `--model`).
    pub default_model: Option<String>,
    /// Explicit log level override.
    pub log_level: Option<String>,
    /// Optional policy mode override applied to the effective default profile.
    pub policy_mode: Option<PolicyMode>,
    /// Optional session backend override.
    pub session_backend: Option<SessionBackend>,
    /// Ignore user-global and workspace TOML files and load built-in defaults plus env/CLI overrides.
    pub ignore_config_files: bool,
}

/// Outcome of backing up and rebuilding the user-global configuration files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildConfigReport {
    /// Path where the fresh default `core.toml` was written.
    pub config_path: PathBuf,
    /// Backup path if an existing file was preserved before rebuilding.
    pub backup_path: Option<PathBuf>,
    /// Backups of existing provider, preset and state files.
    pub companion_backups: Vec<PathBuf>,
}

/// Resolved configuration paths inspected by [`ConfigLoader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPathsReport {
    /// Effective user-global `core.toml` path (from `--core-config`, `VELA_CORE_CONFIG`, or OS defaults).
    pub user_global: Option<PathBuf>,
    /// Whether the user-global config file is required to exist (explicit override or env var).
    pub user_global_required: bool,
    /// Optional global files beside the main configuration.
    pub companions: Option<CompanionPaths>,
    /// Directory of the user-global configuration (used for `cache/` and relative prompts).
    pub global_config_dir: Option<PathBuf>,
    /// Optional project-local `.vela/core.toml` path under the working directory.
    pub project_local: Option<PathBuf>,
}

pub(crate) const DEFAULT_CORE_TOML: &str = "\
# Vela user preferences. See core/doc/modules/config.md.
# /policy sets core.policy_mode here. /model saves selections in state.toml.
# /provider manages providers.toml.
# Optional picker templates go in presets.toml.

[core]
# default_profile = \"default\"
# default_model = \"deepseek/deepseek-chat\"
# policy_mode = \"workspace_auto\" # interactive | workspace_auto | full_auto
log_level = \"info\"

# [models]
# auto_update = true
# refresh_interval_hours = 24

# [web_search]
# mode = \"tool\" # tool | hosted | off

# [hybrid]
# brain = \"deepseek/deepseek-chat\"
# eye = \"deepseek/deepseek-chat\"
# hand = \"deepseek/deepseek-chat\"
";

/// Stateless 4-layer configuration loader and validator.
#[derive(Clone)]
pub struct ConfigLoader {
    overrides: ConfigOverrides,
    env: Arc<dyn EnvSource>,
    pub(crate) catalog: Option<Arc<ModelPresets>>,
}

impl std::fmt::Debug for ConfigLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigLoader")
            .field("overrides", &self.overrides)
            .finish_non_exhaustive()
    }
}

impl ConfigLoader {
    /// Creates a [`ConfigLoader`] reading environment variables from the current process.
    #[must_use]
    pub fn with_process_env(overrides: ConfigOverrides) -> Self {
        Self {
            overrides,
            env: Arc::new(ProcessEnv),
            catalog: None,
        }
    }

    /// Creates a [`ConfigLoader`] with an explicit [`EnvSource`].
    #[must_use]
    pub fn new(overrides: ConfigOverrides, env: Arc<dyn EnvSource>) -> Self {
        Self {
            overrides,
            env,
            catalog: None,
        }
    }

    pub(crate) fn channel(&self) -> Result<Option<crate::signed::Channel>, PresetError> {
        crate::signed::Channel::from_env(self.env.as_ref())
    }

    pub(crate) fn cache_path(&self, channel: Option<&crate::signed::Channel>) -> Option<PathBuf> {
        let name = channel.map_or_else(
            || "models.dev.json".to_owned(),
            crate::signed::Channel::cache_name,
        );
        self.global_config_dir()
            .map(|dir| dir.join("cache").join(name))
    }

    /// Executes the full 4-layer load, security check, credential resolution, and validation pass.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigReloadError`] on IO failures, TOML syntax errors, project-level security
    /// violations, missing cross-references, or invalid bounds.
    pub fn load(&self) -> Result<ConfigState, ConfigReloadError> {
        if self.overrides.ignore_config_files {
            return self.load_with_layer(MergedConfig::default(), false);
        }
        let global = self.read_global_layer()?;
        self.load_with_global(global)
    }

    /// Loads configuration using the global layer and falls back to skipping `<workspace>/.vela/core.toml`
    /// if the project layer is invalid or incompatible, returning any skipped project error.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigReloadError`] if reading or validating the global configuration fails.
    pub fn load_ignoring_invalid_project(
        &self,
    ) -> Result<(ConfigState, Option<ConfigReloadError>), ConfigReloadError> {
        if self.overrides.ignore_config_files {
            return Ok((self.load_with_layer(MergedConfig::default(), false)?, None));
        }
        let global = self.read_global_layer()?;
        let has_project = self
            .overrides
            .working_directory
            .as_deref()
            .is_some_and(|ws| ws.join(".vela").join("core.toml").exists());
        if !has_project {
            return Ok((self.load_with_layer(global, false)?, None));
        }
        match self.load_with_layer(global.clone(), true) {
            Ok(state) => Ok((state, None)),
            Err(project_err) => {
                let state = self.load_with_layer(global, false)?;
                Ok((state, Some(project_err)))
            }
        }
    }

    /// Backs up all global configuration files and writes a clean main file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigReloadError`] if no user-global config path can be resolved or filesystem IO fails.
    pub fn rebuild_global_config(&self) -> Result<RebuildConfigReport, ConfigReloadError> {
        let (raw_path, _) = self
            .resolve_global_config_path()
            .ok_or_else(|| reload_err("config", "no user-global config path is available"))?;
        let path =
            std::path::absolute(&raw_path).map_err(|err| reload_err("config", err.to_string()))?;
        let _guard = crate::files::config_guard(&path, true)?;
        let location = path.display().to_string();
        let parent = path
            .parent()
            .ok_or_else(|| reload_err(&location, "config path has no parent directory"))?;
        std::fs::create_dir_all(parent)
            .map_err(|err| reload_err(&location, format!("failed to create config dir: {err}")))?;

        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .map_err(|err| reload_err(&location, format!("failed to create temp config: {err}")))?;
        tmp.write_all(DEFAULT_CORE_TOML.as_bytes()).map_err(|err| {
            reload_err(&location, format!("failed to write default config: {err}"))
        })?;
        tmp.as_file().sync_all().map_err(|err| {
            reload_err(&location, format!("failed to sync default config: {err}"))
        })?;
        let paths = CompanionPaths::for_config(&path);
        let mut backups = Vec::new();
        let result = (|| -> std::io::Result<()> {
            for source in paths.all().into_iter().chain([path.as_path()]) {
                if source.try_exists()? {
                    if !source.is_file() {
                        return Err(std::io::Error::other(format!(
                            "not a file: {}",
                            source.display()
                        )));
                    }
                    let backup = next_backup_path(source);
                    std::fs::rename(source, &backup)?;
                    backups.push((source, backup));
                }
            }
            tmp.persist_noclobber(&path).map_err(|err| err.error)?;
            Ok(())
        })();
        if let Err(err) = result {
            for (source, backup) in backups.iter().rev() {
                if !source.exists() {
                    let _ = std::fs::rename(backup, source);
                }
            }
            return Err(reload_err(
                location,
                format!("failed to rebuild configuration: {err}"),
            ));
        }
        let backup_path = if backups.last().is_some_and(|(source, _)| *source == path) {
            backups.pop().map(|(_, backup)| backup)
        } else {
            None
        };
        Ok(RebuildConfigReport {
            companion_backups: backups.into_iter().map(|(_, backup)| backup).collect(),
            config_path: path,
            backup_path,
        })
    }

    fn read_global_layer(&self) -> Result<MergedConfig, ConfigReloadError> {
        let Some((path, required)) = self.resolve_global_config_path() else {
            return Ok(MergedConfig::default());
        };
        let guard = crate::files::config_guard(&path, false)?;
        let snapshot = GlobalFiles::open(path.clone(), required);
        // The first writer may have created the lock during our first read.
        if guard.is_none()
            && let Some(_guard) = crate::files::config_guard(&path, false)?
        {
            return Ok(GlobalFiles::open(path, required)?.decode()?.merged);
        }
        Ok(snapshot?.decode()?.merged)
    }

    pub(crate) fn load_with_global(
        &self,
        global: MergedConfig,
    ) -> Result<ConfigState, ConfigReloadError> {
        self.load_with_layer(global, !self.overrides.ignore_config_files)
    }

    fn load_with_layer(
        &self,
        mut merged: MergedConfig,
        include_project: bool,
    ) -> Result<ConfigState, ConfigReloadError> {
        if include_project && let Some(ws_root) = self.overrides.working_directory.as_deref() {
            let project_path = ws_root.join(".vela").join("core.toml");
            if project_path.exists() {
                let raw = read_toml_file(&project_path)?;
                merge_project_layer(&mut merged, raw, project_path.parent())?;
            }
        }

        apply_env_overrides(&mut merged, self.env.as_ref())?;
        apply_cli_overrides(&mut merged, &self.overrides);

        let build = |merged, catalog| {
            validate_and_build(
                merged,
                self.overrides.working_directory.as_deref(),
                self.env.as_ref(),
                catalog,
            )
        };
        if let Some(catalog) = &self.catalog {
            return build(merged, catalog.clone());
        }
        let channel = self
            .channel()
            .map_err(|e| reload_err("provider catalog", e.0))?;
        if !self.overrides.ignore_config_files
            && let Ok(Some(cache)) =
                crate::cache::Cache::read(self.cache_path(channel.as_ref()).as_deref())
            && let Ok((catalog, _)) = cache.compose(channel.as_ref(), &merged.models)
            && let Ok(state) = build(merged.clone(), Arc::new(catalog))
        {
            return Ok(state);
        }
        let builtin = crate::pipeline::presets::directory(
            None,
            &crate::pipeline::models::ModelSettings::default(),
            &[],
            true,
        )
        .map_err(|e| reload_err("models", e.0))?;
        build(merged, Arc::new(builtin))
    }

    /// Directory of the user-level configuration, independent of the workspace.
    #[must_use]
    pub fn global_config_dir(&self) -> Option<PathBuf> {
        let (path, _) = self.resolve_global_config_path()?;
        path.parent().map(std::path::Path::to_path_buf)
    }

    /// Returns the resolved user-global and workspace configuration paths.
    #[must_use]
    pub fn resolved_paths(&self) -> ConfigPathsReport {
        let (user_global, user_global_required) = match self.resolve_global_config_path() {
            Some((path, required)) => (Some(path), required),
            None => (None, false),
        };
        let global_config_dir = user_global
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let project_local = self
            .overrides
            .working_directory
            .as_deref()
            .map(|ws| ws.join(".vela").join("core.toml"));
        ConfigPathsReport {
            companions: user_global.as_deref().map(CompanionPaths::for_config),
            user_global,
            user_global_required,
            global_config_dir,
            project_local,
        }
    }

    pub(crate) fn resolve_global_config_path(&self) -> Option<(PathBuf, bool)> {
        if let Some(ref explicit) = self.overrides.user_config_path {
            return Some((explicit.clone(), true));
        }
        if let Some(env_path) = non_empty_var(self.env.as_ref(), "VELA_CORE_CONFIG") {
            return Some((PathBuf::from(env_path), true));
        }
        default_config_dir(self.env.as_ref()).map(|dir| (dir.join("core.toml"), false))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum TargetOs {
    Unix,
    MacOs,
    Windows,
}

impl TargetOs {
    const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Unix
        }
    }
}

fn non_empty_var(env: &dyn EnvSource, key: &str) -> Option<String> {
    env.get_var(key).filter(|v| !v.trim().is_empty())
}

/// Resolves the effective user-global `core.toml` path from `VELA_CORE_CONFIG` or OS defaults.
///
/// Explicit CLI overrides are handled separately by [`ConfigLoader`].
#[must_use]
pub fn resolve_user_config_path(env: &dyn EnvSource) -> Option<PathBuf> {
    if let Some(env_path) = non_empty_var(env, "VELA_CORE_CONFIG") {
        return Some(PathBuf::from(env_path));
    }
    default_config_dir(env).map(|dir| dir.join("core.toml"))
}

/// The OS-specific directory for Vela's global files, before per-file overrides.
#[must_use]
pub fn default_config_dir(env: &dyn EnvSource) -> Option<PathBuf> {
    os_config_dir(TargetOs::current(), env)
}

fn os_config_dir(os: TargetOs, env: &dyn EnvSource) -> Option<PathBuf> {
    let xdg = || non_empty_var(env, "XDG_CONFIG_HOME").map(PathBuf::from);
    let home = || non_empty_var(env, "HOME").map(PathBuf::from);
    let base = match os {
        TargetOs::Unix => xdg().or_else(|| home().map(|h| h.join(".config"))),
        TargetOs::MacOs => xdg().or_else(|| home().map(|h| h.join("Library/Application Support"))),
        TargetOs::Windows => non_empty_var(env, "APPDATA").map(PathBuf::from),
    }?;
    Some(base.join("vela"))
}

fn read_toml_file(path: &Path) -> Result<RawConfig, ConfigReloadError> {
    let location = path.display().to_string();
    let content = std::fs::read_to_string(path)
        .map_err(|err| reload_err(&location, format!("failed to read config file: {err}")))?;
    parse_config(&content, path)
}

pub(crate) fn parse_config<T: serde::de::DeserializeOwned>(
    content: &str,
    path: &Path,
) -> Result<T, ConfigReloadError> {
    toml::from_str(content)
        .map_err(|err| reload_err(path.display().to_string(), format_toml_error(content, &err)))
}

fn next_backup_path(path: &Path) -> PathBuf {
    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("core.toml");
    let first = path.with_file_name(format!("{base_name}.bak"));
    if std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for index in 1_u32.. {
        let candidate = path.with_file_name(format!("{base_name}.bak.{index}"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    first
}

fn format_toml_error(content: &str, err: &toml::de::Error) -> String {
    let raw_msg = err.message();
    let Some(span) = err.span() else {
        return sanitize_toml_message(raw_msg, raw_msg.contains("api_key"));
    };
    let prefix = content.get(..span.start).unwrap_or(content);
    let line = prefix.split('\n').count();
    let column = prefix
        .rsplit('\n')
        .next()
        .map_or(1, |s| s.chars().count() + 1);
    let line_text = content.lines().nth(line.saturating_sub(1)).unwrap_or("");
    let section = enclosing_toml_section(content, line);
    let field = extract_assignment_key(line_text);
    let sensitive = is_sensitive_toml_context(line_text, field.as_deref(), section.as_deref());
    let detail = sanitize_toml_message(raw_msg, sensitive);

    let scope = match (section.as_deref(), field.as_deref()) {
        (Some(sec), Some(key)) => format!(" (in [{sec}], field `{key}`)"),
        (Some(sec), None) => format!(" (in [{sec}])"),
        (None, Some(key)) => format!(" (field `{key}`)"),
        (None, None) => String::new(),
    };
    format!("invalid TOML syntax or schema at line {line}, column {column}{scope}: {detail}")
}

fn enclosing_toml_section(content: &str, target_line: usize) -> Option<String> {
    let mut current = None;
    for line in content.lines().take(target_line) {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some(inner) = trimmed
            .strip_prefix("[[")
            .and_then(|s| s.strip_suffix("]]"))
            .or_else(|| trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
        {
            let name = inner.trim();
            if !name.is_empty() {
                current = Some(name.to_owned());
            }
        }
    }
    current
}

fn extract_assignment_key(line_text: &str) -> Option<String> {
    let (key, _) = line_text.split_once('=')?;
    let trimmed = key.trim();
    let valid = !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.\"'".contains(&b));
    valid.then(|| trimmed.to_owned())
}

fn is_sensitive_toml_context(line_text: &str, field: Option<&str>, section: Option<&str>) -> bool {
    let field_sensitive = field.is_some_and(|key| {
        let lower = key.to_ascii_lowercase();
        lower == "api_key" || lower.ends_with(".api_key")
    });
    let section_sensitive = section.is_some_and(|sec| {
        let lower = sec.to_ascii_lowercase();
        lower.starts_with("extensions.mcp_servers.")
            && lower.rsplit('.').next().is_some_and(|tail| tail == "env")
    });
    let inline_api_key =
        line_text.to_ascii_lowercase().contains("api_key") && line_text.contains('=');
    field_sensitive || section_sensitive || inline_api_key
}

fn sanitize_toml_message(message: &str, redact_quoted: bool) -> String {
    if !redact_quoted {
        return message.to_owned();
    }
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' || ch == '\'' {
            let quote = ch;
            out.push(quote);
            out.push_str("***");
            let mut escaped = false;
            for next in chars.by_ref() {
                if quote == '"' && next == '\\' && !escaped {
                    escaped = true;
                    continue;
                }
                if next == quote && !escaped {
                    out.push(quote);
                    break;
                }
                escaped = false;
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn apply_env_overrides(
    merged: &mut MergedConfig,
    env: &dyn EnvSource,
) -> Result<(), ConfigReloadError> {
    if let Some(profile) = env
        .get_var("VELA_PROFILE")
        .or_else(|| env.get_var("VELA_DEFAULT_PROFILE"))
        .filter(|v| !v.trim().is_empty())
    {
        merged.core.default_profile = profile;
    }
    if let Some(log_level) = env
        .get_var("VELA_LOG_LEVEL")
        .filter(|v| !v.trim().is_empty())
    {
        merged.core.log_level = log_level;
    }
    if let Some(raw_backend) = env
        .get_var("VELA_SESSION_BACKEND")
        .filter(|v| !v.trim().is_empty())
    {
        let backend = parse_session_backend(&raw_backend).ok_or_else(|| {
            reload_err(
                "env:VELA_SESSION_BACKEND",
                format!("unknown session backend `{raw_backend}`"),
            )
        })?;
        merged.session.backend = backend;
    }
    if let Some(session_dir) = env
        .get_var("VELA_SESSION_DIR")
        .filter(|v| !v.trim().is_empty())
    {
        merged.session.data_dir = Some(PathBuf::from(session_dir));
    }
    if let Some(ws_addr) = env
        .get_var("VELA_GATEWAY_WS_ADDR")
        .filter(|v| !v.trim().is_empty())
    {
        merged.gateway.ws_bind_addr = ws_addr;
    }
    Ok(())
}

fn apply_cli_overrides(merged: &mut MergedConfig, overrides: &ConfigOverrides) {
    if let Some(ref profile) = overrides.default_profile {
        profile
            .as_str()
            .clone_into(&mut merged.core.default_profile);
    }
    if let Some(ref model) = overrides.default_model {
        merged.core.default_model = Some(model.clone());
        merged.brain_overridden = true;
    }
    if let Some(ref log_level) = overrides.log_level {
        merged.core.log_level.clone_from(log_level);
    }
    if let Some(backend) = overrides.session_backend {
        merged.session.backend = backend;
    }
    if let Some(mode) = overrides.policy_mode {
        merged.core.policy_mode = Some(mode);
        if let Some(profile) = merged.profiles.get_mut(&merged.core.default_profile) {
            profile.policy_mode = mode;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_and_macos_use_native_directories_unless_xdg_is_set() {
        let env = MapEnv::new().with_var("HOME", "/home/alice");
        assert_eq!(
            os_config_dir(TargetOs::Unix, &env),
            Some(PathBuf::from("/home/alice/.config/vela"))
        );
        assert_eq!(
            os_config_dir(TargetOs::MacOs, &env),
            Some(PathBuf::from(
                "/home/alice/Library/Application Support/vela"
            ))
        );
        let env = env.with_var("XDG_CONFIG_HOME", "/opt/xdg");
        for os in [TargetOs::Unix, TargetOs::MacOs] {
            assert_eq!(
                os_config_dir(os, &env),
                Some(PathBuf::from("/opt/xdg/vela"))
            );
        }
    }

    #[test]
    fn windows_uses_only_appdata() {
        let env = MapEnv::new().with_var("USERPROFILE", "User");
        assert_eq!(os_config_dir(TargetOs::Windows, &env), None);
        let env = env.with_var("APPDATA", "Roaming");
        assert_eq!(
            os_config_dir(TargetOs::Windows, &env),
            Some(PathBuf::from("Roaming/vela"))
        );
    }

    #[test]
    fn vela_core_config_env_overrides_os_default_path() {
        let env = MapEnv::new()
            .with_var("HOME", "/home/alice")
            .with_var("VELA_CORE_CONFIG", "/etc/vela/custom-core.toml");
        let loader = ConfigLoader::new(ConfigOverrides::default(), Arc::new(env));
        assert_eq!(
            loader.resolve_global_config_path(),
            Some((PathBuf::from("/etc/vela/custom-core.toml"), true))
        );
    }
}
