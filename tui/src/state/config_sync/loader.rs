//! Cross-platform `tui.toml` discovery, layered TOML merging, and `[shell]` security filtering.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use toml::Value;
use toml::map::Map;

use crate::config::TuiConfig;
use crate::state::events::{ConfigDiagnostic, TuiConfigLoadOutcome};

use super::{ConfigPathSet, ConfigSyncError};

/// Environment variable overriding the `tui.toml` configuration file path.
pub const ENV_TUI_CONFIG: &str = "VELA_TUI_CONFIG";

/// Discovers candidate `tui.toml` paths for the current OS and workspace.
#[must_use]
pub fn discover_config_paths(
    working_directory: Option<&Path>,
    explicit_override: Option<&Path>,
) -> ConfigPathSet {
    let user_global = resolve_user_global_config();
    let project_local = working_directory.map(|root| root.join(".vela").join("tui.toml"));
    let env_override = env::var_os(ENV_TUI_CONFIG)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    ConfigPathSet {
        user_global,
        project_local,
        explicit_override: explicit_override.map(Path::to_path_buf).or(env_override),
    }
}

/// Loads and merges all `tui.toml` layers at startup, falling back gracefully on errors.
#[must_use]
pub fn load_tui_config_lenient(paths: &ConfigPathSet) -> TuiConfigLoadOutcome {
    let mut diagnostics = Vec::new();
    let mut merged = default_table();

    if let Some(path) = paths.user_global.as_deref() {
        apply_layer_lenient(path, false, &mut merged, &mut diagnostics);
    }
    if let Some(path) = paths.project_local.as_deref() {
        apply_layer_lenient(path, true, &mut merged, &mut diagnostics);
    }
    if let Some(path) = paths.explicit_override.as_deref() {
        apply_layer_lenient(path, false, &mut merged, &mut diagnostics);
    }

    let config = match Value::Table(merged).try_into::<TuiConfig>() {
        Ok(cfg) => cfg,
        Err(err) => {
            diagnostics.push(ConfigDiagnostic {
                source: "tui.toml".to_owned(),
                message: format!("invalid merged config, using safe defaults: {err}"),
            });
            TuiConfig::default()
        }
    };

    TuiConfigLoadOutcome {
        config,
        diagnostics,
    }
}

/// Strictly loads and validates `tui.toml` layers for `/reload`.
///
/// # Errors
///
/// Returns [`ConfigSyncError`] if any existing config layer fails IO, TOML parsing, or
/// deserialization into [`TuiConfig`], preserving the caller's previous active configuration.
pub fn load_tui_config_strict(
    paths: &ConfigPathSet,
) -> Result<TuiConfigLoadOutcome, ConfigSyncError> {
    let mut diagnostics = Vec::new();
    let mut merged = default_table();

    if let Some(path) = paths.user_global.as_deref() {
        apply_layer_strict(path, false, &mut merged, &mut diagnostics)?;
    }
    if let Some(path) = paths.project_local.as_deref() {
        apply_layer_strict(path, true, &mut merged, &mut diagnostics)?;
    }
    if let Some(path) = paths.explicit_override.as_deref() {
        apply_layer_strict(path, false, &mut merged, &mut diagnostics)?;
    }

    let config = Value::Table(merged)
        .try_into::<TuiConfig>()
        .map_err(|err| ConfigSyncError::Parse {
            path: "tui.toml".to_owned(),
            message: err.to_string(),
        })?;

    Ok(TuiConfigLoadOutcome {
        config,
        diagnostics,
    })
}

fn apply_layer_lenient(
    path: &Path,
    strip_shell: bool,
    merged: &mut Map<String, Value>,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    match read_toml_table(path) {
        Ok(Some(mut table)) => {
            if strip_shell && table.remove("shell").is_some() {
                diagnostics.push(ConfigDiagnostic {
                    source: path.display().to_string(),
                    message: "workspace .vela/tui.toml cannot override [shell]; section ignored"
                        .to_owned(),
                });
            }
            let mut candidate = merged.clone();
            merge_tables(&mut candidate, table);
            if let Err(err) = Value::Table(candidate.clone()).try_into::<TuiConfig>() {
                diagnostics.push(ConfigDiagnostic {
                    source: path.display().to_string(),
                    message: format!("invalid tui.toml fields ignored: {err}"),
                });
                return;
            }
            *merged = candidate;
        }
        Ok(None) => {}
        Err(err) => diagnostics.push(ConfigDiagnostic {
            source: path.display().to_string(),
            message: err.to_string(),
        }),
    }
}

fn apply_layer_strict(
    path: &Path,
    strip_shell: bool,
    merged: &mut Map<String, Value>,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) -> Result<(), ConfigSyncError> {
    let Some(mut table) = read_toml_table(path)? else {
        return Ok(());
    };
    if strip_shell && table.remove("shell").is_some() {
        diagnostics.push(ConfigDiagnostic {
            source: path.display().to_string(),
            message: "workspace .vela/tui.toml cannot override [shell]; section ignored".to_owned(),
        });
    }
    merge_tables(merged, table);
    Ok(())
}

fn read_toml_table(path: &Path) -> Result<Option<Map<String, Value>>, ConfigSyncError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigSyncError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let parsed: Value = toml::from_str(&raw).map_err(|err| ConfigSyncError::Parse {
        path: path.display().to_string(),
        message: err.to_string(),
    })?;
    match parsed {
        Value::Table(table) => Ok(Some(table)),
        _ => Err(ConfigSyncError::Parse {
            path: path.display().to_string(),
            message: "root value must be a TOML table".to_owned(),
        }),
    }
}

fn default_table() -> Map<String, Value> {
    match Value::try_from(TuiConfig::default()) {
        Ok(Value::Table(table)) => table,
        _ => Map::new(),
    }
}

fn merge_tables(base: &mut Map<String, Value>, overlay: Map<String, Value>) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Table(base_sub)), Value::Table(overlay_sub)) => {
                merge_tables(base_sub, overlay_sub);
            }
            (_, val) => {
                base.insert(key, val);
            }
        }
    }
}

fn resolve_user_global_config() -> Option<PathBuf> {
    vela_core::default_config_dir(&vela_core::ProcessEnv).map(|dir| dir.join("tui.toml"))
}

pub(super) fn rebuild_tui_config_if_invalid(
    explicit_override: Option<&Path>,
) -> std::io::Result<Option<(PathBuf, PathBuf)>> {
    use std::io::Write;

    let env_override = env::var_os(ENV_TUI_CONFIG)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let target = explicit_override
        .map(Path::to_path_buf)
        .or(env_override)
        .or_else(resolve_user_global_config);
    let Some(path) = target else {
        return Ok(None);
    };
    if fs::symlink_metadata(&path).is_err() {
        return Ok(None);
    }

    let valid = read_toml_table(&path)
        .ok()
        .flatten()
        .is_some_and(|table| Value::Table(table).try_into::<TuiConfig>().is_ok());
    if valid {
        return Ok(None);
    }

    let abs = std::path::absolute(&path)?;
    let Some(parent) = abs.parent() else {
        return Ok(None);
    };
    let backup = next_backup_path(&abs);
    fs::rename(&abs, &backup)?;

    let content = toml::to_string_pretty(&TuiConfig::default())
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&abs).map_err(|err| err.error)?;
    Ok(Some((abs, backup)))
}

fn next_backup_path(path: &Path) -> PathBuf {
    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tui.toml");
    let first = path.with_file_name(format!("{base_name}.bak"));
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for index in 1_u32.. {
        let candidate = path.with_file_name(format!("{base_name}.bak.{index}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    first
}
