//! Provider, model, and OAuth form state types for the model manager.

use std::collections::BTreeSet;

use vela_core::auth::providers::{self, AuthFlowKind, OAuthProviderSpec};
use vela_protocol::ThinkingEffort;
use vela_protocol::contracts::config::{ModelProtocol, ProviderPreset, ProviderProtocols};

use super::super::ConfigSlice;
use super::Field;

#[allow(
    clippy::enum_variant_names,
    reason = "OAuth is the standard protocol name matching ProviderCredential::OAuth"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Auth {
    None,
    Environment,
    Inline,
    OAuth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OAuthStage {
    Starting,
    Waiting {
        auth_url: String,
        browser_opened: bool,
    },
    DeviceCode {
        verification_uri: String,
        user_code: String,
        browser_opened: bool,
        expires_in_secs: u64,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthLoginState {
    pub(crate) id: u64,
    pub(crate) target: crate::state::oauth::OAuthTarget,
    pub(crate) stage: OAuthStage,
    pub(crate) callback: Field,
    pub(crate) manual: bool,
}

impl OAuthLoginState {
    pub(crate) fn new(id: u64, target: crate::state::oauth::OAuthTarget) -> Self {
        Self {
            id,
            target,
            stage: OAuthStage::Starting,
            callback: Field::default(),
            manual: false,
        }
    }

    pub(crate) fn auth_url(&self) -> Option<&str> {
        match &self.stage {
            OAuthStage::Waiting { auth_url, .. } => Some(auth_url.as_str()),
            OAuthStage::DeviceCode {
                verification_uri, ..
            } => Some(verification_uri.as_str()),
            OAuthStage::Starting | OAuthStage::Failed(_) => None,
        }
    }

    pub(crate) fn user_code(&self) -> Option<&str> {
        match &self.stage {
            OAuthStage::DeviceCode { user_code, .. } => Some(user_code.as_str()),
            OAuthStage::Starting | OAuthStage::Waiting { .. } | OAuthStage::Failed(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderForm {
    pub(crate) preset_id: Option<String>,
    pub(crate) name: Field,
    pub(crate) url: Field,
    pub(crate) key_env: Field,
    pub(crate) key: Field,
    pub(crate) oauth_account: Box<Field>,
    pub(crate) protocols: ProviderProtocols,
    pub(crate) auth: Auth,
    pub(crate) oauth_ready: bool,
    pub(crate) oauth_label: Option<String>,
    pub(crate) provisioned_openrouter_key: bool,
}

impl ProviderForm {
    pub(crate) fn oauth_spec(&self) -> Option<&'static OAuthProviderSpec> {
        self.preset_id.as_deref().and_then(providers::by_preset_id)
    }

    pub(crate) fn supports_oauth(&self) -> bool {
        self.oauth_spec().is_some()
    }

    pub(crate) fn is_key_provisioning(&self) -> bool {
        self.oauth_spec()
            .is_some_and(|spec| spec.flow == AuthFlowKind::PkceApiKey)
    }

    pub(crate) fn new(preset: Option<&ProviderPreset>, config: &ConfigSlice) -> Self {
        let id = preset.map_or("", |preset| preset.id.as_str());
        let name = if id.is_empty() || !config.providers.contains_key(id) {
            id.to_owned()
        } else {
            (2..=config.providers.len().saturating_add(1))
                .map(|suffix| format!("{id}-{suffix}"))
                .find(|name| !config.providers.contains_key(name))
                .unwrap_or_default()
        };
        let env = preset.and_then(|preset| preset.api_key_env.as_deref());
        Self {
            preset_id: preset.map(|preset| preset.id.clone()),
            name: Field::new(&name),
            url: Field::new(preset.map_or("", |preset| preset.base_url.as_str())),
            key_env: Field::new(env.unwrap_or_default()),
            key: Field {
                masked: true,
                ..Field::default()
            },
            oauth_account: Box::new(Field::new("default")),
            protocols: preset.map_or_else(
                || ProviderProtocols::single(ModelProtocol::ChatCompletions),
                |p| p.protocols.clone(),
            ),
            auth: if preset.is_some() && env.is_none() {
                Auth::None
            } else {
                Auth::Inline
            },
            oauth_ready: false,
            oauth_label: None,
            provisioned_openrouter_key: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelForm {
    pub(crate) provider: String,
    pub(crate) protocol: Option<ModelProtocol>,
    pub(crate) id: Field,
    pub(crate) name: Field,
    pub(crate) context: Field,
    pub(crate) tool_calling: bool,
    pub(crate) thinking: bool,
    pub(crate) image_input: bool,
    pub(crate) efforts: BTreeSet<ThinkingEffort>,
}

impl ModelForm {
    pub(crate) fn allowed_efforts(&self, config: &ConfigSlice) -> &'static [ThinkingEffort] {
        let Some(provider) = config.providers.get(&self.provider) else {
            return &[];
        };
        let protocol = provider.protocol_for(self.id.buffer.as_str().trim(), self.protocol);
        provider.protocols.supported_efforts(protocol)
    }

    pub(crate) fn cycle_protocol(&mut self, config: &ConfigSlice) {
        let Some(provider) = config.providers.get(&self.provider) else {
            return;
        };
        let choices = &provider.protocols.supported_protocols;
        self.protocol = match self.protocol {
            None => choices.first().copied(),
            Some(current) => choices
                .iter()
                .position(|p| *p == current)
                .and_then(|i| choices.get(i + 1))
                .copied(),
        };
        let allowed = self.allowed_efforts(config);
        self.efforts.retain(|e| allowed.contains(e));
    }

    pub(crate) fn new(provider: String) -> Self {
        Self {
            provider,
            protocol: None,
            id: Field::default(),
            name: Field::default(),
            context: Field::default(),
            tool_calling: true,
            thinking: false,
            image_input: false,
            efforts: BTreeSet::new(),
        }
    }
}

pub(crate) const fn effort_key(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "effort-off",
        ThinkingEffort::Minimal => "effort-minimal",
        ThinkingEffort::Low => "effort-low",
        ThinkingEffort::Medium => "effort-medium",
        ThinkingEffort::High => "effort-high",
        ThinkingEffort::XHigh => "effort-xhigh",
        ThinkingEffort::Max => "effort-max",
    }
}

pub(crate) fn presets(config: &ConfigSlice) -> &[ProviderPreset] {
    config
        .presets
        .as_ref()
        .map_or(&[], |snapshot| snapshot.providers.as_slice())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormField {
    ProviderName,
    Url,
    ApiKey,
    OAuthAccount,
    OAuthCallback,
    ModelId,
    ModelName,
    Context,
}
