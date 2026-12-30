//! Files forming the user-global layer. Project configuration never uses these paths.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use vela_protocol::contracts::config::ConfigReloadError;

use crate::loader::parse_config;
use crate::pipeline::{
    MergedConfig, RawConfig, merge_global_layer,
    models::ProviderPatch,
    raw::{RawCoreConfig, RawProviderConfig},
    reload_err,
};
use crate::saved::SavedState;

/// Optional companion files belonging to one global configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionPaths {
    /// Enabled provider accounts, credentials and model declarations.
    pub providers: PathBuf,
    /// Optional user edits to the picker catalog.
    pub presets: PathBuf,
    /// Vela-managed selections and generated model routes.
    pub state: PathBuf,
    /// Vela-managed OAuth credentials (`0600` on Unix).
    pub auth: PathBuf,
}

impl CompanionPaths {
    /// Custom filenames are namespaced to avoid sharing credentials or selected modes.
    #[must_use]
    pub fn for_config(core: &Path) -> Self {
        let sibling = |name: &str| {
            if core.file_name().is_some_and(|v| v == "core.toml") {
                core.with_file_name(name)
            } else {
                core.with_added_extension(name)
            }
        };
        Self {
            providers: sibling("providers.toml"),
            presets: sibling("presets.toml"),
            state: sibling("state.toml"),
            auth: sibling("auth.toml"),
        }
    }

    pub(crate) fn all(&self) -> [&Path; 4] {
        [&self.providers, &self.presets, &self.state, &self.auth]
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderFile {
    providers: BTreeMap<String, RawProviderConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PresetFile {
    models: PresetList,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PresetList {
    presets: Vec<ProviderPatch>,
}

#[derive(Clone)]
pub(crate) struct Source {
    pub path: PathBuf,
    pub text: Option<String>,
}

impl Source {
    fn open(path: PathBuf, required: bool) -> Result<Self, ConfigReloadError> {
        let text = read(&path)?;
        if required && text.is_none() {
            return Err(reload_err(
                path.display().to_string(),
                "required configuration file not found",
            ));
        }
        Ok(Self { path, text })
    }

    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Result<T, ConfigReloadError> {
        parse_config(self.text.as_deref().unwrap_or_default(), &self.path)
    }
}

pub(crate) fn read(path: &Path) -> Result<Option<String>, ConfigReloadError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(reload_err(path.display().to_string(), err.to_string())),
    }
}

#[derive(Clone)]
pub(crate) struct GlobalFiles {
    pub core: Source,
    pub providers: Source,
    pub presets: Source,
    pub state: Source,
}

/// Serialize the whole read/edit/validate/replace sequence, including rollback.
/// The lock lives beside the main file because replacing a locked TOML file
/// would leave the lock on the old inode. Read-only installations need no
/// writable config directory, so readers only open an existing sidecar.
pub(crate) fn config_guard(
    path: &Path,
    writing: bool,
) -> Result<Option<std::fs::File>, ConfigReloadError> {
    use std::fs::{File, TryLockError};
    let name = path.with_added_extension("lock");
    let error = |e: std::io::Error| reload_err(name.display().to_string(), e.to_string());
    let file = if writing {
        if let Some(parent) = name.parent() {
            std::fs::create_dir_all(parent).map_err(error)?;
        }
        File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&name)
            .map_err(error)?
    } else {
        match File::open(&name) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(error(e)),
        }
    };
    let start = std::time::Instant::now();
    loop {
        let locked = if writing {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match locked {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock)
                if start.elapsed() < std::time::Duration::from_secs(2) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(error(e.into())),
        }
    }
}

impl GlobalFiles {
    pub fn open(path: PathBuf, required: bool) -> Result<Self, ConfigReloadError> {
        let paths = CompanionPaths::for_config(&path);
        Ok(Self {
            core: Source::open(path, required)?,
            providers: Source::open(paths.providers, false)?,
            presets: Source::open(paths.presets, false)?,
            state: Source::open(paths.state, false)?,
        })
    }

    pub fn sources(&self) -> [&Source; 4] {
        [&self.providers, &self.presets, &self.state, &self.core]
    }

    pub fn decode(&self) -> Result<GlobalLayer, ConfigReloadError> {
        let main: RawConfig = self.core.parse()?;
        let accounts: ProviderFile = self.providers.parse()?;
        let catalog: PresetFile = self.presets.parse()?;
        let mut saved: SavedState = self.state.parse()?;
        let configured = main.core.clone();
        let configured_hybrid = main.hybrid.clone();
        let mut merged = merge_global_layer(
            main,
            accounts.providers,
            catalog.models.presets,
            self.core.path.parent(),
        )?;
        saved.apply(&mut merged, &configured, configured_hybrid.as_ref());
        Ok(GlobalLayer {
            merged,
            saved,
            configured,
            configured_hybrid,
        })
    }
}

pub(crate) struct GlobalLayer {
    pub merged: MergedConfig,
    pub saved: SavedState,
    pub configured: RawCoreConfig,
    pub configured_hybrid: Option<crate::pipeline::raw::RawHybridConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_waits_for_the_whole_configuration_transaction()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        let writer = config_guard(&path, true)?.ok_or("missing lock")?;
        let check = std::fs::File::open(path.with_added_extension("lock"))?;
        assert!(matches!(
            check.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(writer);
        let _reader = config_guard(&path, false)?.ok_or("missing shared lock")?;
        assert!(matches!(
            check.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        Ok(())
    }
}
