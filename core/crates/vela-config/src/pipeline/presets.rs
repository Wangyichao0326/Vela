//! Bundled, credential-free provider and model presets.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use vela_protocol::ThinkingMode;
#[cfg(test)]
use vela_protocol::contracts::config::ConfigReloadError;
use vela_protocol::contracts::config::{
    ModelPresets, ModelProtocol, ModelRule, ModelSpec, PresetError, PresetModelInfo, PresetSource,
    ProtocolDialect, ProviderPreset,
};

use super::capabilities::{ModelResolver, ModelSpecList};
use super::models::{ModelPatch, ModelSettings, ProviderPatch, patched_provider};
use crate::models_dev::{Feed, Model};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Templates {
    version: u32,
    providers: Vec<RawPreset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreset {
    id: String,
    remote_id: Option<String>,
    name: String,
    #[serde(default = "default_available")]
    available: bool,
    default_protocol: Option<ModelProtocol>,
    supported_protocols: Option<Vec<ModelProtocol>>,
    dialect: Option<ProtocolDialect>,
    default_thinking_mode: Option<ThinkingMode>,
    model_rules: Option<Vec<ModelRule>>,
    base_url: String,
    api_key_env: Option<String>,
    models: ModelSpecList,
}

const fn default_available() -> bool {
    true
}

pub(crate) struct Bundled {
    pub providers: Vec<ProviderPreset>,
    pub remote_ids: BTreeMap<String, String>,
}

pub(crate) fn bundled() -> Result<&'static Bundled, PresetError> {
    static BUILTIN: std::sync::OnceLock<Result<Bundled, PresetError>> = std::sync::OnceLock::new();
    BUILTIN
        .get_or_init(|| parse(include_str!("../../presets/models.toml")))
        .as_ref()
        .map_err(Clone::clone)
}

#[cfg(test)]
pub(crate) fn available(id: &str) -> Result<Option<&'static ProviderPreset>, ConfigReloadError> {
    Ok(bundled()
        .map_err(|e| super::reload_err("models", e.0))?
        .providers
        .iter()
        .find(|p| p.id == id && p.available))
}

fn parse(input: &str) -> Result<Bundled, PresetError> {
    let mut remote_ids = BTreeMap::new();
    let catalog: Templates =
        toml::from_str(input).map_err(|error| PresetError(error.to_string()))?;
    if catalog.version != 1 {
        return Err(PresetError("unsupported preset catalog version".into()));
    }
    let mut seen = BTreeSet::new();
    let mut providers = Vec::with_capacity(catalog.providers.len());
    for raw in catalog.providers {
        if raw.id.trim().is_empty()
            || raw.name.trim().is_empty()
            || raw.base_url.trim().is_empty()
            || !seen.insert(raw.id.clone())
        {
            return Err(PresetError(format!(
                "invalid or duplicate preset `{}`",
                raw.id
            )));
        }
        let protocols = super::protocols::ProtocolInput {
            default_protocol: raw.default_protocol,
            supported_protocols: raw.supported_protocols.as_deref(),
            dialect: raw.dialect,
            default_thinking_mode: raw.default_thinking_mode,
            model_rules: raw.model_rules.as_deref(),
        }
        .resolve(None, &format!("providers.{}", raw.id))
        .map_err(|e| PresetError(e.to_string()))?;
        let models = raw
            .models
            .resolve(&raw.id, &protocols, &[])
            .map_err(|error| PresetError(format!("{}: {}", error.location, error.message)))?;
        if let Some(remote) = raw.remote_id {
            remote_ids.insert(raw.id.clone(), remote);
        }
        providers.push(ProviderPreset {
            id: raw.id,
            name: raw.name,
            available: raw.available,
            protocols,
            base_url: raw.base_url,
            api_key_env: raw.api_key_env,
            models,
        });
    }
    Ok(Bundled {
        providers,
        remote_ids,
    })
}

pub(crate) fn remote_ids(
    settings: &ModelSettings,
) -> Result<BTreeMap<String, String>, PresetError> {
    let mut ids = bundled()?.remote_ids.clone();
    for patch in &settings.presets {
        if patch.hidden {
            ids.remove(&patch.id);
        } else if let Some(id) = &patch.remote_id {
            ids.insert(patch.id.clone(), id.clone());
        }
    }
    Ok(ids)
}

pub(crate) fn download_ids(settings: &ModelSettings) -> Result<BTreeSet<String>, PresetError> {
    let mut ids: BTreeSet<_> = bundled()?.remote_ids.values().cloned().collect();
    ids.extend(remote_ids(settings)?.into_values());
    Ok(ids)
}

pub(crate) fn compose(
    feed: Option<&Feed>,
    settings: &ModelSettings,
) -> Result<ModelPresets, PresetError> {
    directory(feed, settings, &[], false)
}

/// The runtime inherits verified defaults and metadata. Local picker patches
/// are materialized only when the user explicitly selects a customized model.
pub(crate) fn directory(
    feed: Option<&Feed>,
    settings: &ModelSettings,
    published: &[ProviderPatch],
    runtime: bool,
) -> Result<ModelPresets, PresetError> {
    let base = bundled()?;
    let bindings = remote_ids(settings)?;
    let mut next = ModelPresets {
        providers: base.providers.clone(),
        revision: 1,
        ..Default::default()
    };
    for patch in published {
        let entry = next
            .providers
            .iter_mut()
            .find(|p| p.id == patch.id)
            .ok_or_else(|| PresetError(format!("unknown provider {}", patch.id)))?;
        let mut updated = patched_provider(Some(entry), patch)?;
        updated.api_key_env.clone_from(&entry.api_key_env);
        if updated.protocols != entry.protocols {
            // Recompute protocol-specific features without losing bundled limits.
            let resolver = ModelResolver::new(&updated.protocols, &entry.models);
            updated.models = entry
                .models
                .iter()
                .map(|model| {
                    let (protocol, mode) = updated.protocols.model_defaults(&model.id, None, None);
                    let mut spec = resolver.baseline(&model.id, Some(protocol));
                    spec.capabilities.thinking_mode = mode;
                    spec
                })
                .collect();
        }
        *entry = updated;
    }
    for patch in &settings.presets {
        if patch.hidden {
            next.providers.retain(|p| p.id != patch.id);
        } else if let Some(p) = next.providers.iter_mut().find(|p| p.id == patch.id) {
            *p = patched_provider(Some(p), patch)?;
        } else {
            next.providers.push(patched_provider(None, patch)?);
        }
    }
    for provider in &mut next.providers {
        let records = bindings
            .get(&provider.id)
            .and_then(|id| feed?.get(id))
            .map_or(&[][..], Vec::as_slice);
        let patches = settings
            .presets
            .iter()
            .find(|p| p.id == provider.id)
            .map_or(&[][..], |p| p.models.as_slice());
        let corrections = published
            .iter()
            .find(|p| p.id == provider.id)
            .map_or(&[][..], |p| p.models.as_slice());
        let info = next.metadata.entry(provider.id.clone()).or_default();
        provider.models = compose_models(provider, records, corrections, patches, info)?;
    }
    next.providers
        .retain(|p| runtime || !p.models.is_empty() || !bindings.contains_key(&p.id));
    next.metadata
        .retain(|id, _| next.providers.iter().any(|p| p.id == *id));
    Ok(next)
}

/// Preserve picker ordering while resolving each ID once with all its inputs available.
fn compose_models(
    provider: &ProviderPreset,
    records: &[Model],
    corrections: &[ModelPatch],
    patches: &[ModelPatch],
    info: &mut BTreeMap<String, PresetModelInfo>,
) -> Result<Vec<ModelSpec>, PresetError> {
    let remote: BTreeMap<_, _> = records.iter().map(|m| (&m.id, m)).collect();
    let signed: BTreeMap<_, _> = corrections.iter().map(|p| (&p.model.id, p)).collect();
    let local: BTreeMap<_, _> = patches.iter().map(|p| (&p.model.id, p)).collect();
    let ids = provider
        .models
        .iter()
        .map(|m| &m.id)
        .chain(
            records
                .iter()
                .filter(|m| m.discoverable() || m.retained())
                .map(|m| &m.id),
        )
        .chain(corrections.iter().map(|p| &p.model.id))
        .chain(patches.iter().map(|p| &p.model.id));
    let resolver = ModelResolver::new(&provider.protocols, &provider.models);
    let mut models = Vec::new();
    for id in ids {
        let patch = local.get(id);
        let correction = signed.get(id);
        if info.contains_key(id) || patch.is_some_and(|p| p.hidden) {
            continue;
        }
        let record = remote.get(id).copied();
        let location = format!("models.presets.{}.models.{id}", provider.id);
        let mut spec = resolver
            .resolve(id, correction.map(|p| &p.model), record, &location)
            .map_err(|e| PresetError(e.to_string()))?;
        if let Some(patch) = patch {
            spec = ModelResolver::new(&provider.protocols, std::slice::from_ref(&spec))
                .resolve(id, Some(&patch.model), None, &location)
                .map_err(|e| PresetError(e.to_string()))?;
        }
        models.push(spec);
        let source = if patch.is_some() {
            PresetSource::User
        } else if correction.is_some() {
            PresetSource::Published
        } else if record.is_some() {
            PresetSource::Remote
        } else {
            PresetSource::Builtin
        };
        info.insert(
            id.clone(),
            PresetModelInfo {
                source,
                deprecated: record.is_some_and(Model::deprecated)
                    || correction.is_some_and(|p| p.hidden),
            },
        );
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_presets_keep_native_adapters_and_capabilities() -> Result<(), PresetError> {
        use vela_protocol::contracts::config::ModelProtocol;
        use vela_protocol::{Modality, ThinkingEffort};

        let snapshot = bundled()?;
        for (id, protocol) in [
            ("openai", ModelProtocol::Responses),
            ("deepseek", ModelProtocol::ChatCompletions),
            ("anthropic", ModelProtocol::Messages),
            ("gemini", ModelProtocol::GenerateContent),
            ("minimax-cn", ModelProtocol::Messages),
            ("xai", ModelProtocol::Responses),
            ("perplexity-agent", ModelProtocol::Responses),
            ("groq", ModelProtocol::ChatCompletions),
            ("volcengine-coding-plan", ModelProtocol::ChatCompletions),
        ] {
            let preset = snapshot
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| PresetError(format!("missing {id} preset")))?;
            assert!(preset.available);
            assert_eq!(preset.protocols.default_protocol, protocol);
            let first = preset
                .models
                .first()
                .ok_or_else(|| PresetError(format!("missing models for {id}")))?;
            if id == "deepseek" {
                let caps = &first.capabilities;
                assert!(caps.input_modalities.contains(&Modality::Image));
                assert!(
                    caps.thinking
                        .supported_efforts
                        .contains(&ThinkingEffort::Max)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn bundled_providers_are_selectable_without_a_cached_feed() -> Result<(), PresetError> {
        let picker = compose(None, &ModelSettings::default())?;
        assert_eq!(picker.providers, bundled()?.providers);
        for provider in &picker.providers {
            let url = reqwest::Url::parse(&provider.base_url)
                .map_err(|e| PresetError(format!("{}: {e}", provider.id)))?;
            assert!(provider.available, "{}", provider.id);
            if matches!(url.host_str(), Some("localhost" | "127.0.0.1")) {
                assert!(provider.api_key_env.is_none(), "{}", provider.id);
            } else {
                assert_eq!(url.scheme(), "https", "{}", provider.id);
                assert!(
                    provider.api_key_env.is_some()
                        || crate::auth::providers::by_preset_id(&provider.id).is_some(),
                    "{}",
                    provider.id
                );
                assert!(
                    provider.models.iter().any(|m| m.capabilities.tool_calling),
                    "no offline tool model for {}",
                    provider.id
                );
            }
        }
        Ok(())
    }

    #[test]
    fn hosted_presets_include_usable_limits_and_adapter_efforts() -> Result<(), PresetError> {
        for provider in &bundled()?.providers {
            for model in &provider.models {
                let caps = &model.capabilities;
                if provider.id != "ollama" {
                    let Some((window, output)) = caps.context_window.zip(caps.max_output_tokens)
                    else {
                        return Err(PresetError(format!("missing limits for {}", model.id)));
                    };
                    assert!(output > 0 && output <= window, "{}", model.id);
                }
                for effort in &caps.thinking.supported_efforts {
                    assert!(
                        provider
                            .protocols
                            .supported_efforts(model.protocol)
                            .contains(effort),
                        "{} declares {effort:?} outside its protocol encoder",
                        model.id
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_versions_and_duplicate_ids() {
        let entry = r#"
[[providers]]
id = "example"
name = "Example"
default_protocol = "chat_completions"
base_url = "https://example.org"
models = ["a"]
"#;
        assert!(parse(&format!("version = 2\n{entry}")).is_err());
        assert!(parse(&format!("version = 1\n{entry}{entry}")).is_err());
        let duplicate = entry.replace("[\"a\"]", "[\"a\", \"a\"]");
        assert!(parse(&format!("version = 1\n{duplicate}")).is_err());
    }
}
