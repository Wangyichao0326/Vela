//! User-global model preferences and optional picker template overrides.
use std::collections::BTreeSet;

use serde::Deserialize;
use vela_protocol::ThinkingMode;
use vela_protocol::contracts::config::{
    ModelProtocol, ModelRule, PresetError, ProtocolDialect, ProviderPreset,
};

use super::capabilities::ModelDeclaration;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ModelSettings {
    pub auto_update: Option<bool>,
    pub refresh_interval_hours: Option<u64>,
    pub presets: Vec<ProviderPatch>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderPatch {
    pub id: String,
    pub name: Option<String>,
    pub remote_id: Option<String>,
    pub default_protocol: Option<ModelProtocol>,
    pub supported_protocols: Option<Vec<ModelProtocol>>,
    pub dialect: Option<ProtocolDialect>,
    pub default_thinking_mode: Option<ThinkingMode>,
    pub model_rules: Option<Vec<ModelRule>>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub models: Vec<ModelPatch>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelPatch {
    #[serde(default)]
    pub hidden: bool,
    #[serde(flatten)]
    pub(super) model: ModelDeclaration,
}

impl ModelSettings {
    pub fn validate(&self) -> Result<(), PresetError> {
        if !matches!(self.refresh_interval_hours, None | Some(1..=8760)) {
            return Err(PresetError(
                "refresh_interval_hours must be in 1..=8760".into(),
            ));
        }
        let mut providers = BTreeSet::new();
        for provider in &self.presets {
            if !providers.insert(&provider.id)
                || !valid_id(&provider.id)
                || provider
                    .remote_id
                    .as_deref()
                    .is_some_and(|id| !valid_id(id))
                || provider.id.contains(['/', ':'])
            {
                return Err(PresetError(
                    "invalid or duplicate provider ID in models.presets".into(),
                ));
            }
            let mut ids = BTreeSet::new();
            if provider
                .models
                .iter()
                .any(|m| !valid_id(&m.model.id) || !ids.insert(&m.model.id))
            {
                return Err(PresetError(format!(
                    "invalid or duplicate model ID in {}",
                    provider.id
                )));
            }
        }
        Ok(())
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub(super) fn patched_provider(
    inherited: Option<&ProviderPreset>,
    patch: &ProviderPatch,
) -> Result<ProviderPreset, PresetError> {
    let protocols = super::protocols::ProtocolInput {
        default_protocol: patch.default_protocol,
        supported_protocols: patch.supported_protocols.as_deref(),
        dialect: patch.dialect,
        default_thinking_mode: patch.default_thinking_mode,
        model_rules: patch.model_rules.as_deref(),
    }
    .resolve(
        inherited.map(|p| &p.protocols),
        &format!("models.presets.{}", patch.id),
    )
    .map_err(|e| PresetError(e.to_string()))?;
    let mut provider = ProviderPreset {
        id: patch.id.clone(),
        name: inherited.map_or_else(|| patch.id.clone(), |p| p.name.clone()),
        available: inherited.is_none_or(|p| p.available),
        base_url: inherited.map_or_else(String::new, |p| p.base_url.clone()),
        api_key_env: inherited.and_then(|p| p.api_key_env.clone()),
        models: inherited
            .filter(|p| p.protocols == protocols)
            .map_or_else(Vec::new, |p| p.models.clone()),
        protocols,
    };
    if let Some(name) = &patch.name {
        provider.name.clone_from(name);
    }
    if let Some(url) = &patch.base_url
        && &provider.base_url != url
    {
        provider.base_url.clone_from(url);
        // Never inherit an upstream credential suggestion across endpoints.
        provider.api_key_env = None;
    }
    if let Some(env) = &patch.api_key_env {
        provider.api_key_env = (!env.is_empty()).then(|| env.clone());
    }
    let valid_url = reqwest::Url::parse(&provider.base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if !valid_url
        || provider.name.trim().is_empty()
        || provider.name.chars().any(char::is_control)
        || provider
            .api_key_env
            .as_ref()
            .is_some_and(|v| !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        return Err(PresetError(format!(
            "invalid name, URL or API key variable for {}",
            patch.id
        )));
    }
    Ok(provider)
}
