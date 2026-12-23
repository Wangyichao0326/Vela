//! Prepare the isolated workspace and load its effective Core configuration.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;
use tokio::task::JoinHandle;
use toml::{Table, Value};
use vela_config::{ConfigLoader, ConfigOverrides};
use vela_core::{MapEnv, SessionBackend, VelaOptions};

use super::{BoxError, ResourceError};
use crate::CaseDefinitionError;

pub(super) type FileTask = JoinHandle<Result<PreparedFiles, ResourceError>>;

pub(super) struct PreparedFiles {
    pub(super) directory: TempDir,
    pub(super) options: Result<VelaOptions, BoxError>,
}

pub(super) fn prepare(
    parent: Option<&Path>,
    config: Table,
    base_url: String,
) -> Result<PreparedFiles, ResourceError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("core-e2e-");
    let directory = match parent {
        Some(parent) => builder.tempdir_in(parent),
        None => builder.tempdir(),
    }
    .map_err(|source| ResourceError::Io {
        operation: "create case directory",
        source,
    })?;
    let options = write_files(directory.path(), config, base_url);
    Ok(PreparedFiles { directory, options })
}

fn write_files(root: &Path, mut config: Table, base_url: String) -> Result<VelaOptions, BoxError> {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).map_err(|source| ResourceError::Io {
        operation: "create workspace",
        source,
    })?;
    set_endpoint(&mut config, &["providers", "mock"], "base_url", base_url)?;
    set_endpoint(
        &mut config,
        &["gateway"],
        "ws_bind_addr",
        "127.0.0.1:0".into(),
    )?;

    let providers = config
        .remove("providers")
        .ok_or_else(|| CaseDefinitionError {
            location: "providers".into(),
            message: "missing mock provider".into(),
        })?;
    let accounts = Table::from_iter([("providers".into(), providers)]);
    fs::write(root.join("providers.toml"), toml::to_string(&accounts)?).map_err(|source| {
        ResourceError::Io {
            operation: "write mock provider",
            source,
        }
    })?;
    let path = root.join("core.toml");
    fs::write(&path, toml::to_string(&config)?).map_err(|source| ResourceError::Io {
        operation: "write case configuration",
        source,
    })?;
    let env = Arc::new(MapEnv::new());
    validate(&path, &workspace, env.clone())?;
    Ok(VelaOptions::new()
        .with_working_directory(workspace)
        .with_user_config_path(path)
        .with_session_db_path(root.join("sessions.db"))
        .with_session_backend(SessionBackend::Sqlite)
        .with_env(env))
}

fn set_endpoint(
    mut table: &mut Table,
    path: &[&str],
    key: &str,
    value: String,
) -> Result<(), CaseDefinitionError> {
    for part in path {
        table = table
            .entry(*part)
            .or_insert_with(|| Value::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| CaseDefinitionError {
                location: path.join("."),
                message: "expected a configuration table".into(),
            })?;
    }
    table.insert(key.into(), Value::String(value));
    Ok(())
}

fn validate(config: &Path, workspace: &Path, env: Arc<MapEnv>) -> Result<(), CaseDefinitionError> {
    let overrides = ConfigOverrides {
        user_config_path: Some(PathBuf::from(config)),
        working_directory: Some(PathBuf::from(workspace)),
        session_backend: Some(SessionBackend::Sqlite),
        ..ConfigOverrides::default()
    };
    ConfigLoader::new(overrides, env)
        .load()
        .map(|_| ())
        .map_err(|error| CaseDefinitionError {
            location: "effective Core configuration".into(),
            message: error.to_string(),
        })
}
