//! Provider, credential, model specification, and capability validation.

use std::collections::{BTreeMap, HashMap};

use vela_protocol::SecretString;
use vela_protocol::contracts::config::{ConfigReloadError, ModelPresets, ProviderConfig};

use crate::diagnostics::ProviderCredentialStatus;
use crate::loader::EnvSource;
use crate::pipeline::{MergedProvider, RawCredential, reload_err};
use crate::state::PresetBinding;

pub(crate) struct BuiltProviders {
    pub(crate) providers: HashMap<String, ProviderConfig>,
    pub(crate) preset_bindings: BTreeMap<String, PresetBinding>,
    pub(crate) statuses: BTreeMap<String, ProviderCredentialStatus>,
}

pub(crate) fn build_providers(
    raw_providers: &BTreeMap<String, MergedProvider>,
    env: &dyn EnvSource,
    catalog: &ModelPresets,
) -> Result<BuiltProviders, ConfigReloadError> {
    let mut providers = HashMap::with_capacity(raw_providers.len());
    let mut statuses = BTreeMap::new();
    let mut preset_bindings = BTreeMap::new();

    for (name, raw) in raw_providers {
        if name.trim().is_empty() {
            return Err(reload_err("providers", "provider name must not be empty"));
        }
        let preset = raw
            .preset_id
            .as_deref()
            .and_then(|id| catalog.providers.iter().find(|p| p.id == id && p.available));
        if let Some(id) = &raw.preset_id
            && preset.is_none()
            && raw.route.base_url.is_none()
        {
            return Err(reload_err(
                format!("providers.{name}.preset"),
                format!(
                    "unknown built-in preset `{id}`; custom providers require `default_protocol` and `base_url`"
                ),
            ));
        }
        let (base_url, protocols, models) = raw.route.resolve(name, preset)?;

        let timeout_secs = raw.effective_timeout_secs();
        if timeout_secs == 0 {
            return Err(reload_err(
                format!("providers.{name}.timeout_secs"),
                "timeout_secs must be >= 1",
            ));
        }
        if raw.max_concurrent_requests == Some(0) {
            return Err(reload_err(
                format!("providers.{name}.max_concurrent_requests"),
                "max_concurrent_requests must be >= 1",
            ));
        }
        if raw.max_queued_requests == Some(0) {
            return Err(reload_err(
                format!("providers.{name}.max_queued_requests"),
                "max_queued_requests must be >= 1",
            ));
        }

        let (api_key, cred_status) = resolve_credential(name, raw.credential.as_ref(), env)?;
        if let Some(id) = &raw.preset_id {
            preset_bindings.insert(
                name.clone(),
                PresetBinding {
                    id: id.clone(),
                    route: raw.route.clone(),
                    efforts: raw.thinking_efforts.clone(),
                },
            );
        }
        statuses.insert(name.clone(), cred_status);
        providers.insert(
            name.clone(),
            ProviderConfig {
                protocols,
                base_url,
                api_key,
                models,
                timeout_secs,
                max_retries: raw.effective_max_retries(),
                max_concurrent_requests: raw.max_concurrent_requests,
                max_queued_requests: Some(raw.effective_max_queued()),
            },
        );
    }

    Ok(BuiltProviders {
        providers,
        preset_bindings,
        statuses,
    })
}

fn resolve_credential(
    provider: &str,
    cred: Option<&RawCredential>,
    env: &dyn EnvSource,
) -> Result<(Option<SecretString>, ProviderCredentialStatus), ConfigReloadError> {
    match cred {
        None => Ok((None, ProviderCredentialStatus::None)),
        Some(RawCredential::Env(var_name)) => match env.get_var(var_name) {
            Some(val) if !val.is_empty() => Ok((
                Some(SecretString::new(val)),
                ProviderCredentialStatus::EnvLoaded {
                    var_name: var_name.clone(),
                },
            )),
            _ => Ok((
                None,
                ProviderCredentialStatus::EnvUnset {
                    var_name: var_name.clone(),
                },
            )),
        },
        Some(RawCredential::Inline(secret)) => {
            if secret.trim().is_empty() {
                return Err(reload_err(
                    format!("providers.{provider}.api_key"),
                    "inline api_key must not be empty",
                ));
            }
            Ok((
                Some(SecretString::new(secret)),
                ProviderCredentialStatus::InlineRedacted,
            ))
        }
    }
}
