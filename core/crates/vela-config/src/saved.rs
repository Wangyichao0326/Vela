//! Only the selections and generated routes that the UI needs across restarts.
//! No endpoints, credentials, permission rules or user profile bodies are stored here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pipeline::{
    MergedConfig, MergedProfile,
    raw::{RawCoreConfig, RawEffortPreference},
};

pub(crate) const MANAGED_PREFIX: &str = "vela-model:";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SavedState {
    pub selection: Option<Selection>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_efforts: BTreeMap<String, BTreeMap<String, RawEffortPreference>>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub configured_profile: Option<String>,
    pub configured_model: Option<String>,
    pub profile: Option<String>,
    pub model: Option<String>,
}

fn available(config: &MergedConfig, provider: &str, id: &str) -> bool {
    config
        .providers
        .get(provider)
        .is_some_and(|entry| entry.route.models.contains(id))
}

impl SavedState {
    /// A change to an explicit user default invalidates the corresponding UI override.
    /// Removing a model by hand must not leave dangling, generated profile references.
    pub fn apply(&mut self, config: &mut MergedConfig, configured: &RawCoreConfig) {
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
        self.selection.take_if(|choice| {
            choice.configured_model != configured.default_model
                || choice.configured_profile != configured.default_profile
                || choice.model.as_deref().is_some_and(|route| {
                    !route
                        .split_once('/')
                        .is_some_and(|(provider, id)| available(config, provider, id))
                })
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
            }
        }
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
