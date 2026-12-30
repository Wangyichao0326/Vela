//! Persist validated, normalized records and HTTP validators as one transaction.

use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    time::SystemTime,
};
use vela_protocol::contracts::config::{ModelPresets, PresetError};

use crate::models_dev::{self, Feed};
use crate::pipeline::{models::ModelSettings, presets::directory};
use crate::signed::{Channel, Document};

const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
/// Single source of truth for the cache layout. Bump it whenever persisted
/// feed record fields change (for example when `cost` became a retained field),
/// so older caches trigger an unconditional re-fetch instead of skipping the
/// new metadata via conditional requests.
pub(crate) const CACHE_VERSION: u32 = 3;
/// Oldest cache layout still deserializable as a startup fallback and for
/// signed-release downgrade checks. Version 2 matches version 3 except it omits
/// optional `cost` records.
const MIN_READABLE_CACHE_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Cache {
    pub version: u32,
    pub checked_at: SystemTime,
    pub etag: Option<String>,
    pub modified: Option<String>,
    pub remote_ids: std::collections::BTreeSet<String>,
    pub feed: Feed,
    pub signed: Option<Document>,
}

impl Cache {
    pub fn empty() -> Self {
        Self {
            version: CACHE_VERSION,
            checked_at: SystemTime::now(),
            etag: None,
            modified: None,
            remote_ids: std::collections::BTreeSet::new(),
            feed: Feed::new(),
            signed: None,
        }
    }

    /// Retain the last known metadata for configured models missing from a
    /// newer feed. Disappearing from discovery is not a model substitution.
    pub fn retain_selected(
        &mut self,
        old: &Self,
        active: &crate::state::ConfigState,
    ) -> Result<(), PresetError> {
        let ids = crate::pipeline::presets::bundled()?;
        for (name, binding) in &active.preset_bindings {
            let Some(id) = ids.remote_ids.get(&binding.id) else {
                continue;
            };
            let Some(previous) = old.feed.get(id) else {
                continue;
            };
            let models = self.feed.entry(id.clone()).or_default();
            for model in &active.providers[name].models {
                let Some(record) = previous.iter().find(|m| m.id == model.id) else {
                    continue;
                };
                if let Some(fresh) = models.iter_mut().find(|m| m.id == model.id) {
                    if fresh.deprecated() {
                        *fresh = record.retired();
                    }
                } else {
                    models.push(record.retired());
                }
            }
        }
        Ok(())
    }

    pub fn is_current(&self) -> bool {
        self.version == CACHE_VERSION
    }

    pub fn read(path: Option<&Path>) -> Result<Option<Self>, PresetError> {
        let Some(bytes) = read(path, MAX_CACHE_BYTES)? else {
            return Ok(None);
        };
        let data: Self = serde_json::from_slice(&bytes)
            .map_err(|_| PresetError("invalid models.dev cache".into()))?;
        if !(MIN_READABLE_CACHE_VERSION..=CACHE_VERSION).contains(&data.version) {
            return Err(PresetError("unsupported models.dev cache version".into()));
        }
        if !data.feed.is_empty() || data.signed.is_none() {
            models_dev::validate(&data.feed)?;
        }
        Ok(Some(data))
    }

    pub fn compose(
        &self,
        channel: Option<&Channel>,
        settings: &ModelSettings,
    ) -> Result<(ModelPresets, ModelPresets), PresetError> {
        let release = self
            .signed
            .as_ref()
            .map(|doc| {
                channel
                    .ok_or_else(|| PresetError("missing provider signing key".into()))?
                    .verify(doc)
            })
            .transpose()?;
        let patches = release.as_ref().map_or(&[][..], |r| r.providers.as_slice());
        let runtime = directory(Some(&self.feed), &ModelSettings::default(), patches, true)?;
        let picker = directory(Some(&self.feed), settings, patches, false)?;
        Ok((runtime, picker))
    }

    fn lock_release(&self, path: &Path, channel: Option<&Channel>) -> Result<File, PresetError> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .map_err(|e| PresetError(format!("provider cache lock: {e}")))?;
        lock.try_lock()
            .map_err(|e| PresetError(format!("provider cache busy: {e}")))?;
        if let Some(channel) = channel
            && let Ok(Some(previous)) = Self::read(Some(path))
            && let Some(doc) = previous.signed.as_ref()
            && channel.verify(doc).is_ok()
        {
            let incoming = self.signed.as_ref().ok_or_else(|| {
                PresetError("cannot replace a signed provider release with an empty one".into())
            })?;
            channel.check_revision(incoming, Some(doc))?;
        }
        Ok(lock)
    }

    pub fn save(&self, path: Option<&Path>, channel: Option<&Channel>) -> Result<(), PresetError> {
        let Some(path) = path else { return Ok(()) };
        let parent = path
            .parent()
            .ok_or_else(|| PresetError("invalid cache path".into()))?;
        let io = |err: std::io::Error| PresetError(format!("preset cache: {err}"));
        let bytes = serde_json::to_vec(self).map_err(|e| PresetError(e.to_string()))?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err(PresetError("preset cache exceeds size limit".into()));
        }
        std::fs::create_dir_all(parent).map_err(io)?;
        // Different Vela processes may have fetched different revisions.
        // Hold the lock from the last on-disk comparison through replacement.
        let _lock = self.lock_release(path, channel)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(io)?;
        tmp.write_all(&bytes).map_err(io)?;
        tmp.as_file().sync_all().map_err(io)?;
        tmp.persist(path).map_err(|e| io(e.error))?;
        Ok(())
    }
}

fn read(path: Option<&Path>, limit: u64) -> Result<Option<Vec<u8>>, PresetError> {
    let Some(path) = path else { return Ok(None) };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(PresetError(format!("{}: {err}", path.display()))),
    };
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| PresetError(format!("{}: {e}", path.display())))?;
    if data.len() as u64 > limit {
        return Err(PresetError(format!(
            "{} exceeds size limit",
            path.display()
        )));
    }
    Ok(Some(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_legacy_cache_is_marked_stale_and_unsupported_versions_are_rejected()
    -> Result<(), PresetError> {
        let temp = tempfile::tempdir().map_err(|e| PresetError(e.to_string()))?;
        let path = temp.path().join("models_dev.json");
        let legacy = format!(
            r#"{{"version":{MIN_READABLE_CACHE_VERSION},"checked_at":{{"secs_since_epoch":1,"nanos_since_epoch":0}},
                "etag":"\"stale\"","modified":null,"remote_ids":["opencode-go"],
                "feed":{{"opencode-go":[{{"id":"glm-5.4","tool_call":true,"limit":{{"context":2000000}}}}]}},
                "signed":null}}"#
        );
        std::fs::write(&path, legacy).map_err(|e| PresetError(e.to_string()))?;
        let loaded =
            Cache::read(Some(&path))?.ok_or_else(|| PresetError("missing legacy cache".into()))?;
        assert!(!loaded.is_current());

        for version in [MIN_READABLE_CACHE_VERSION - 1, CACHE_VERSION + 1] {
            let mut unsupported = Cache::empty();
            unsupported.version = version;
            let bytes = serde_json::to_vec(&unsupported).map_err(|e| PresetError(e.to_string()))?;
            std::fs::write(&path, bytes).map_err(|e| PresetError(e.to_string()))?;
            let Err(error) = Cache::read(Some(&path)) else {
                return Err(PresetError(format!(
                    "unsupported cache version {version} accepted"
                )));
            };
            assert_eq!(error.0, "unsupported models.dev cache version");
        }
        Ok(())
    }
}
