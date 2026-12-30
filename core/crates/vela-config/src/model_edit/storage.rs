//! Validate a complete global snapshot before replacing any individual file.

use std::io::Write;
use std::path::Path;

use toml_edit::DocumentMut;
use vela_protocol::contracts::config::ConfigReloadError;

use crate::files::{GlobalFiles, Source, read};
use crate::loader::{ConfigLoader, DEFAULT_CORE_TOML};
use crate::pipeline::{
    raw::{RawCoreConfig, RawHybridConfig},
    reload_err,
};
use crate::saved::{SavedState, Selection};
use crate::state::ConfigState;

pub(super) struct Documents {
    pub core: DocumentMut,
    pub providers: DocumentMut,
    pub configured: RawCoreConfig,
    pub configured_hybrid: Option<RawHybridConfig>,
    pub saved: SavedState,
}

impl Documents {
    pub fn pin_model(&mut self, route: Option<(&str, &str)>) {
        let profile = self
            .saved
            .selection
            .as_ref()
            .and_then(|s| s.profile.clone());
        self.select(
            profile,
            route.map(|(provider, id)| format!("{provider}/{id}")),
        );
    }

    pub fn select_profile(&mut self, profile: Option<String>) {
        let model = self.saved.selection.as_ref().and_then(|s| s.model.clone());
        self.select(profile, model);
    }

    pub fn select(&mut self, profile: Option<String>, model: Option<String>) {
        if profile.is_none() && model.is_none() {
            self.saved.selection = None;
            return;
        }
        self.saved.selection = Some(Selection {
            configured_profile: self.configured.default_profile.clone(),
            configured_model: self.configured.default_model.clone(),
            configured_manager: self
                .configured_hybrid
                .as_ref()
                .and_then(|h| h.manager.clone()),
            profile,
            model,
        });
    }

    fn open(
        files: &GlobalFiles,
        configured: RawCoreConfig,
        configured_hybrid: Option<RawHybridConfig>,
        saved: SavedState,
    ) -> Result<Self, ConfigReloadError> {
        let document = |source: &Source| {
            source
                .text
                .as_deref()
                .unwrap_or_default()
                .parse::<DocumentMut>()
                .map_err(|_| reload_err(source.path.display().to_string(), "invalid TOML document"))
        };
        Ok(Self {
            core: document(&files.core)?,
            providers: document(&files.providers)?,
            configured,
            configured_hybrid,
            saved,
        })
    }

    fn render(
        &self,
        files: &GlobalFiles,
        saved: &SavedState,
    ) -> Result<GlobalFiles, ConfigReloadError> {
        let mut next = files.clone();
        for (source, doc) in [
            (&mut next.core, &self.core),
            (&mut next.providers, &self.providers),
        ] {
            let text = doc.to_string();
            let old = source.text.as_deref().unwrap_or_default();
            // Preserve the original bytes (including CRLF and a missing final newline)
            // when the edit concerned a different file.
            if text != old
                && old
                    .parse::<DocumentMut>()
                    .is_ok_and(|prev| prev.to_string() != text)
            {
                let mut text = text;
                if !old.is_empty() && !old.ends_with('\n') && text.ends_with('\n') {
                    text.pop();
                }
                if old.contains("\r\n") {
                    text = text.replace("\r\n", "\n").replace('\n', "\r\n");
                }
                source.text = Some(text);
            }
        }
        if files.core.text.is_none() && next.providers.text != files.providers.text {
            next.core.text = Some(DEFAULT_CORE_TOML.to_owned());
        }
        // A permission edit must not flush unrelated state pruned while loading.
        if &self.saved != saved {
            let body = toml::to_string(&self.saved).map_err(|err| {
                reload_err(next.state.path.display().to_string(), err.to_string())
            })?;
            next.state.text = Some(format!("# Managed by Vela.\n{body}"));
        }
        Ok(next)
    }
}

pub(super) fn apply_transaction(
    loader: &ConfigLoader,
    edit: impl FnOnce(&mut Documents, &ConfigState) -> Result<(), ConfigReloadError>,
    validate: impl FnOnce(&ConfigState, &ConfigState) -> Result<(), ConfigReloadError>,
) -> Result<ConfigState, ConfigReloadError> {
    let (path, required) = loader
        .resolve_global_config_path()
        .ok_or_else(|| reload_err("config", "no user-global config path is available"))?;
    let path = std::path::absolute(path).map_err(|err| reload_err("config", err.to_string()))?;
    let _guard = crate::files::config_guard(&path, true)?;
    let files = GlobalFiles::open(path, required)?;
    let global = files.decode()?;
    let before = loader.load_with_global(global.merged)?;
    let mut docs = Documents::open(
        &files,
        global.configured,
        global.configured_hybrid,
        global.saved.clone(),
    )?;
    edit(&mut docs, &before)?;
    let next = docs.render(&files, &global.saved)?;
    let candidate = loader.load_with_global(next.decode()?.merged)?;
    validate(&before, &candidate)?;
    commit(&files, &next)?;
    Ok(candidate)
}

fn commit(old: &GlobalFiles, new: &GlobalFiles) -> Result<(), ConfigReloadError> {
    let mut changes = Vec::new();
    for (source, next) in old.sources().into_iter().zip(new.sources()) {
        if read(&source.path)? != source.text {
            return Err(reload_err(
                source.path.display().to_string(),
                "config changed on disk; reload and retry",
            ));
        }
        if source.text == next.text {
            continue;
        }
        let target = if source.text.is_some() {
            source
                .path
                .canonicalize()
                .map_err(|err| reload_err(source.path.display().to_string(), err.to_string()))?
        } else {
            source.path.clone()
        };
        changes.push((target, source, next.text.as_deref().unwrap_or_default()));
    }
    for (index, (path, source, text)) in changes.iter().enumerate() {
        if let Err(err) = persist(path, &source.path, source.text.as_deref(), text) {
            // Roll back earlier replacements only while they still match our write.
            for (path, prior, written) in changes[..index].iter().rev() {
                if let Err(failure) = restore(path, prior, written) {
                    tracing::error!(%failure, "config rollback failed");
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

fn restore(path: &Path, prior: &Source, written: &str) -> Result<(), ConfigReloadError> {
    if let Some(previous) = &prior.text {
        return persist(path, &prior.path, Some(written), previous);
    }
    if read(path)?.as_deref() != Some(written) {
        return Err(reload_err(
            path.display().to_string(),
            "file changed during rollback",
        ));
    }
    std::fs::remove_file(path).map_err(|e| reload_err(path.display().to_string(), e.to_string()))
}

fn persist(
    target: &Path,
    source: &Path,
    old: Option<&str>,
    content: &str,
) -> Result<(), ConfigReloadError> {
    let err = |message: String| reload_err(source.display().to_string(), message);
    let parent = target
        .parent()
        .ok_or_else(|| err("config path has no parent".into()))?;
    std::fs::create_dir_all(parent).map_err(|e| err(e.to_string()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| err(e.to_string()))?;
    if old.is_some() {
        let permissions = std::fs::metadata(target)
            .map_err(|e| err(e.to_string()))?
            .permissions();
        file.as_file()
            .set_permissions(permissions)
            .map_err(|e| err(e.to_string()))?;
    }
    file.write_all(content.as_bytes())
        .map_err(|e| err(e.to_string()))?;
    file.as_file().sync_all().map_err(|e| err(e.to_string()))?;
    if read(source)?.as_deref() != old {
        return Err(err("config changed on disk; reload and retry".into()));
    }
    if old.is_some() {
        file.persist(target).map_err(|e| err(e.error.to_string()))?;
    } else {
        file.persist_noclobber(target)
            .map_err(|e| err(e.error.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_conflict_restores_changed_files_and_removes_new_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let main = tmp.path().join("core.toml");
        let accounts = tmp.path().join("providers.toml");
        std::fs::write(&main, "# preferences")?;
        std::fs::write(&accounts, "# original")?;
        let mut old = GlobalFiles::open(main.clone(), true)?;
        // Make two initially missing paths alias so the second write sees
        // an unexpected file after both of the earlier replacements.
        old.state.path.clone_from(&old.presets.path);
        let mut new = old.clone();
        new.providers.text = Some("# changed".into());
        new.presets.text = Some("# new".into());
        new.state.text = Some("# conflict".into());
        new.core.text = Some("# changed".into());
        let err = commit(&old, &new)
            .err()
            .ok_or("conflict was not detected")?;
        assert!(err.message.contains("changed on disk"));
        assert_eq!(std::fs::read_to_string(main)?, "# preferences");
        assert_eq!(std::fs::read_to_string(accounts)?, "# original");
        assert!(!old.presets.path.exists());
        Ok(())
    }
}
