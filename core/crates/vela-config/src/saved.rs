//! Only the selections and generated routes that the UI needs across restarts.
//! No endpoints, credentials, permission rules or user profile bodies are stored here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pipeline::{
    MergedConfig, MergedProfile,
    raw::{RawCoreConfig, RawEffortPreference, RawHybridConfig},
};

pub(crate) const MANAGED_PREFIX: &str = "vela-model:";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SavedState {
    pub selection: Option<Selection>,
    #[serde(skip_serializing_if = "SavedHybrid::is_empty")]
    pub hybrid: SavedHybrid,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_efforts: BTreeMap<String, BTreeMap<String, RawEffortPreference>>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SavedHybrid {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_eye: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_hand: Option<String>,
    /// `None` follows `core.toml`; `Some("")` explicitly clears; `Some("provider/model")` overrides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eye: Option<String>,
    /// `None` follows `core.toml`; `Some("")` explicitly clears; `Some("provider/model")` overrides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hand: Option<String>,
}

impl SavedHybrid {
    pub(crate) fn is_empty(&self) -> bool {
        self.configured_eye.is_none()
            && self.configured_hand.is_none()
            && self.eye.is_none()
            && self.hand.is_none()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub configured_profile: Option<String>,
    pub configured_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_brain: Option<String>,
    pub profile: Option<String>,
    pub model: Option<String>,
}

fn available(config: &MergedConfig, provider: &str, id: &str) -> bool {
    config
        .providers
        .get(provider)
        .is_some_and(|entry| entry.route.models.contains(id))
}

fn route_available(config: &MergedConfig, route: &str) -> bool {
    route
        .split_once('/')
        .is_some_and(|(provider, id)| available(config, provider, id))
}

fn apply_hybrid_role(
    config: &MergedConfig,
    baseline: Option<&String>,
    saved_baseline: &mut Option<String>,
    override_value: &mut Option<String>,
    target: &mut Option<String>,
) {
    if saved_baseline.as_deref() != baseline.map(String::as_str) {
        *saved_baseline = None;
        *override_value = None;
        return;
    }
    if override_value
        .as_deref()
        .is_some_and(|route| !route.is_empty() && !route_available(config, route))
    {
        *saved_baseline = None;
        *override_value = None;
        return;
    }
    match override_value.as_deref() {
        Some("") => *target = None,
        Some(route) => *target = Some(route.to_owned()),
        None => {}
    }
}

impl SavedState {
    /// A change to an explicit user default invalidates the corresponding UI override.
    /// Removing a model by hand must not leave dangling, generated profile references.
    pub fn apply(
        &mut self,
        config: &mut MergedConfig,
        configured: &RawCoreConfig,
        configured_hybrid: Option<&RawHybridConfig>,
    ) {
        self.profiles.retain(|name, route| {
            name.starts_with(MANAGED_PREFIX)
                && !config.profiles.contains_key(name)
                && route
                    .rsplit_once(':')
                    .is_some_and(|(id, provider)| available(config, provider, id))
        });
        for (name, route) in &self.profiles {
            config.profiles.insert(
                name.clone(),
                MergedProfile {
                    model_id: Some(route.clone()),
                    ..Default::default()
                },
            );
        }
        let configured_brain = configured_hybrid.and_then(|h| h.brain.as_deref());
        self.selection.take_if(|choice| {
            choice.configured_model != configured.default_model
                || choice.configured_profile != configured.default_profile
                || choice.configured_brain.as_deref() != configured_brain
                || choice
                    .model
                    .as_deref()
                    .is_some_and(|route| !route_available(config, route))
                || choice
                    .profile
                    .as_ref()
                    .is_some_and(|name| !config.profiles.contains_key(name))
        });
        if let Some(choice) = &self.selection {
            if let Some(name) = &choice.profile {
                config.core.default_profile.clone_from(name);
            }
            if let Some(route) = &choice.model {
                config.core.default_model = Some(route.clone());
                config.brain_overridden = true;
            }
        }
        let mut eye = config.hybrid.eye.clone();
        let mut hand = config.hybrid.hand.clone();
        apply_hybrid_role(
            config,
            configured_hybrid.and_then(|h| h.eye.as_ref()),
            &mut self.hybrid.configured_eye,
            &mut self.hybrid.eye,
            &mut eye,
        );
        apply_hybrid_role(
            config,
            configured_hybrid.and_then(|h| h.hand.as_ref()),
            &mut self.hybrid.configured_hand,
            &mut self.hybrid.hand,
            &mut hand,
        );
        config.hybrid.eye = eye;
        config.hybrid.hand = hand;
        self.thinking_efforts.retain(|name, efforts| {
            efforts.retain(|id, _| available(config, name, id));
            !efforts.is_empty()
        });
        for (name, efforts) in &self.thinking_efforts {
            if let Some(provider) = config.providers.get_mut(name) {
                provider.thinking_efforts.clone_from(efforts);
            }
        }
    }
}
