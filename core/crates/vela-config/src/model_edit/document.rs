//! Table surgery for a single model configuration edit.

use serde::Serialize;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};
use vela_protocol::PolicyMode;
use vela_protocol::contracts::config::{
    ConfigReloadError, CustomModel, DelegateRole, ModelConfigEdit, ModelPresets, ModelSpec,
    ProtocolDialect, ProviderCredential, ProviderProtocols,
};

use super::Documents;
use super::routes::{RebindScope, builtin_default_route, rebind_global_profiles, resolve_route};
use crate::pipeline::raw::RawEffortPreference;
use crate::pipeline::{
    capabilities::{ModelResolver, difference},
    reload_err,
};
use crate::saved::MANAGED_PREFIX;
use crate::state::{ConfigState, DEFAULT_PROFILE_ID};

pub(super) fn set_policy_mode(
    docs: &mut Documents,
    mode: PolicyMode,
) -> Result<(), ConfigReloadError> {
    if docs
        .configured
        .policy_mode
        .is_some_and(|current| current.0 == mode)
    {
        return Ok(());
    }
    let name = match mode {
        PolicyMode::Interactive => "interactive",
        PolicyMode::WorkspaceAuto => "workspace_auto",
        PolicyMode::FullAuto => "full_auto",
    };
    let core = docs
        .core
        .entry("core")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| reload_err("core", "expected a TOML table"))?;
    if let Some(previous) = core.get_mut("policy_mode").and_then(Item::as_value_mut) {
        // Keep any spacing and trailing comment on the user's setting.
        let mut next = Value::from(name);
        next.decor_mut().clone_from(previous.decor());
        *previous = next;
    } else {
        core.insert("policy_mode", value(name));
    }
    Ok(())
}

pub(super) fn edit_document(
    docs: &mut Documents,
    state: &ConfigState,
    edit: &ModelConfigEdit,
    presets: &ModelPresets,
) -> Result<(), ConfigReloadError> {
    match edit {
        ModelConfigEdit::AddProvider {
            name,
            protocols,
            base_url,
            credential,
            preset_id,
        } => {
            validate_add_provider(state, name, base_url)?;
            let provider = provider_table(&mut docs.providers, name)?;
            let template = state
                .catalog
                .providers
                .iter()
                .find(|p| p.available && Some(&p.id) == preset_id.as_ref());
            if template.is_none_or(|p| p.protocols != *protocols) {
                insert_protocols(provider, protocols)?;
            }
            if template.is_none_or(|p| p.base_url != *base_url) {
                provider.insert("base_url", value(base_url.as_str()));
            }
            if let Some(id) = preset_id {
                provider.insert("preset", value(id.as_str()));
            }
            insert_credential(provider, credential)
        }
        ModelConfigEdit::AddPresetModels {
            provider,
            ids,
            preset_revision,
        } => {
            let models = selected_models(state, provider, ids, *preset_revision, presets)?;
            add_models(docs, state, provider, &models)
        }
        ModelConfigEdit::AddModels { provider, models } => {
            let models = models
                .iter()
                .map(|form| custom_model(state, provider, form))
                .collect::<Result<Vec<_>, _>>()?;
            add_models(docs, state, provider, &models)
        }
        ModelConfigEdit::EnsureProfile { provider, model } => {
            let spec = find_model(state, provider, model)?;
            add_profile(docs, state, provider, spec).map(|_| ())
        }
        ModelConfigEdit::SetDefaultModel { provider, model } => {
            set_default_model(docs, state, provider, model)
        }
        ModelConfigEdit::RemoveProvider {
            provider,
            replacement,
        } => remove_provider(docs, state, provider, replacement.as_ref()),
        ModelConfigEdit::SetThinking {
            provider,
            model,
            effort,
            make_default,
        } => {
            find_model(state, provider, model)?;
            docs.saved
                .thinking_efforts
                .entry(provider.clone())
                .or_default()
                .insert(
                    model.clone(),
                    effort.map_or(RawEffortPreference::Default, RawEffortPreference::Explicit),
                );
            if *make_default {
                set_default_model(docs, state, provider, model)?;
            }
            Ok(())
        }
        ModelConfigEdit::SetDelegateRole { role, route } => {
            set_delegate_role(docs, state, *role, route.as_ref())
        }
    }
}

fn set_delegate_role(
    docs: &mut Documents,
    state: &ConfigState,
    role: DelegateRole,
    route: Option<&(String, String)>,
) -> Result<(), ConfigReloadError> {
    let encoded = if let Some((provider, model)) = route {
        let spec = find_model(state, provider, model)?;
        if !spec.capabilities.tool_calling {
            return Err(reload_err(
                "hybrid",
                format!("model `{provider}/{model}` must support tool_calling for hybrid mode"),
            ));
        }
        Some(format!("{provider}/{model}"))
    } else {
        None
    };
    let (baseline, saved_baseline, saved_override) = match role {
        DelegateRole::Eye => (
            docs.configured_hybrid.as_ref().and_then(|h| h.eye.clone()),
            &mut docs.saved.hybrid.configured_eye,
            &mut docs.saved.hybrid.eye,
        ),
        DelegateRole::Hand => (
            docs.configured_hybrid.as_ref().and_then(|h| h.hand.clone()),
            &mut docs.saved.hybrid.configured_hand,
            &mut docs.saved.hybrid.hand,
        ),
    };
    match encoded {
        Some(val) if baseline.as_deref() == Some(val.as_str()) => {
            // The `core.toml` baseline already routes there; drop any stale override instead of
            // persisting a duplicate into `state.toml`.
            *saved_baseline = None;
            *saved_override = None;
        }
        Some(val) => {
            *saved_baseline = baseline;
            *saved_override = Some(val);
        }
        None if baseline.is_some() => {
            *saved_baseline = baseline;
            *saved_override = Some(String::new());
        }
        None => {
            *saved_baseline = None;
            *saved_override = None;
        }
    }
    Ok(())
}

fn providers_table(doc: &mut DocumentMut) -> Result<&mut dyn TableLike, ConfigReloadError> {
    doc.entry("providers")
        .or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or_else(|| reload_err("providers", "expected a TOML table"))
}

fn provider_table<'a>(
    doc: &'a mut DocumentMut,
    name: &str,
) -> Result<&'a mut dyn TableLike, ConfigReloadError> {
    providers_table(doc)?
        .entry(name)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| reload_err(format!("providers.{name}"), "expected a TOML table"))
}

fn validate_add_provider(
    state: &ConfigState,
    name: &str,
    base_url: &str,
) -> Result<(), ConfigReloadError> {
    if name.is_empty()
        || name
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, ':' | '/'))
    {
        return Err(reload_err(
            "providers",
            "provider name must be nonempty and cannot contain spaces, / or :",
        ));
    }
    if state.providers.contains_key(name) {
        return Err(reload_err("providers", "provider name is already in use"));
    }
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err(reload_err(
            "providers.base_url",
            "use an HTTP or HTTPS base URL",
        ));
    }
    Ok(())
}

fn insert_protocols(
    provider: &mut dyn TableLike,
    policy: &ProviderProtocols,
) -> Result<(), ConfigReloadError> {
    let values = policy
        .serialize(toml_edit::ser::ValueSerializer::new())
        .map_err(|e| reload_err("providers", e.to_string()))?;
    let fields = values
        .as_inline_table()
        .ok_or_else(|| reload_err("providers", "invalid protocol policy"))?;
    for (field, item) in fields {
        let implicit = match field {
            "supported_protocols" => policy.supported_protocols == [policy.default_protocol],
            "dialect" => policy.dialect == ProtocolDialect::Standard,
            "default_thinking_mode" => {
                policy.default_thinking_mode == vela_protocol::ThinkingMode::Default
            }
            "model_rules" => policy.model_rules.is_empty(),
            _ => false,
        };
        if !implicit {
            provider.insert(field, value(item.clone()));
        }
    }
    Ok(())
}

fn insert_credential(
    provider: &mut dyn TableLike,
    credential: &ProviderCredential,
) -> Result<(), ConfigReloadError> {
    match credential {
        ProviderCredential::None => {}
        ProviderCredential::Environment(env) => {
            provider.insert("api_key_env", value(env.as_str()));
        }
        ProviderCredential::Inline(secret) => {
            if secret.expose().starts_with("env:") {
                return Err(reload_err(
                    "providers.api_key",
                    "inline key cannot start with env:",
                ));
            }
            provider.insert("api_key", value(secret.expose()));
        }
        ProviderCredential::OAuth(binding) => {
            if binding.account.trim().is_empty() {
                return Err(reload_err(
                    "providers.oauth.account",
                    "oauth account must not be empty",
                ));
            }
            let mut table = InlineTable::new();
            table.insert("scheme", Value::from(binding.scheme.as_str()));
            table.insert("account", Value::from(binding.account.as_str()));
            provider.insert("oauth", value(table));
        }
    }
    Ok(())
}

fn ensure_provider(state: &ConfigState, provider: &str) -> Result<(), ConfigReloadError> {
    if !state.providers.contains_key(provider) {
        return Err(reload_err("providers", "provider is no longer configured"));
    }
    Ok(())
}

fn selected_models(
    state: &ConfigState,
    provider: &str,
    ids: &[String],
    revision: u64,
    presets: &ModelPresets,
) -> Result<Vec<ModelSpec>, ConfigReloadError> {
    let invalid_selection = || {
        reload_err(
            "models",
            "model presets changed; review the selection and retry",
        )
    };
    if presets.revision != revision {
        return Err(invalid_selection());
    }
    let binding = state
        .preset_bindings
        .get(provider)
        .ok_or_else(invalid_selection)?;
    let config = state
        .providers
        .get(provider)
        .ok_or_else(invalid_selection)?;
    let template = presets
        .providers
        .iter()
        .find(|p| p.available && p.id == binding.id && p.protocols == config.protocols)
        .ok_or_else(invalid_selection)?;
    ids.iter()
        .map(|id| {
            if presets
                .metadata
                .get(&binding.id)
                .and_then(|models| models.get(id))
                .is_some_and(|m| m.deprecated)
            {
                return Err(reload_err(
                    "models",
                    "this model has been retired; choose another model",
                ));
            }
            template
                .models
                .iter()
                .find(|m| &m.id == id)
                .cloned()
                .ok_or_else(invalid_selection)
        })
        .collect()
}

fn local_resolver<'a>(
    state: &'a ConfigState,
    provider: &str,
) -> Result<ModelResolver<'a>, ConfigReloadError> {
    let config = state
        .providers
        .get(provider)
        .ok_or_else(|| reload_err("providers", "provider is no longer configured"))?;
    let models = state.templates(provider);
    Ok(ModelResolver::new(&config.protocols, models))
}

fn custom_model(
    state: &ConfigState,
    provider: &str,
    form: &CustomModel,
) -> Result<ModelSpec, ConfigReloadError> {
    use vela_protocol::Modality;
    let mut model = local_resolver(state, provider)?.baseline(&form.id, form.protocol);
    if form.display_name.is_some() {
        model.display_name.clone_from(&form.display_name);
    }
    let caps = &mut model.capabilities;
    caps.context_window = form.context_window.or(caps.context_window);
    caps.tool_calling = form.tool_calling;
    caps.input_modalities = vec![Modality::Text];
    if form.image_input {
        caps.input_modalities.push(Modality::Image);
    }
    caps.thinking.clone_from(&form.thinking);
    Ok(model)
}

fn add_models(
    docs: &mut Documents,
    state: &ConfigState,
    provider: &str,
    models: &[ModelSpec],
) -> Result<(), ConfigReloadError> {
    ensure_provider(state, provider)?;
    if provider.contains(':') || models.is_empty() {
        return Err(reload_err(
            "providers.models",
            "select models and use a provider name without a colon",
        ));
    }
    for model in models {
        if model.id.trim() != model.id || model.id.chars().any(char::is_control) {
            return Err(reload_err("providers.models", "invalid model ID"));
        }
        // Keep existing unqualified profiles routed when this ID becomes ambiguous.
        if let Some((old_provider, id)) = resolve_route(state, &model.id)
            && id == model.id
            && old_provider != provider
        {
            rebind_global_profiles(
                &mut docs.core,
                state,
                RebindScope::PinModel {
                    provider: old_provider,
                    model: id,
                },
            )?;
        }
    }
    // Adding the first model to an earlier provider would change the implicit default.
    if let Some((old_provider, old_model)) = builtin_default_route(state)
        && provider < old_provider
        && state.providers[provider].models.is_empty()
    {
        docs.pin_model(Some((old_provider, old_model)));
    }
    let provider_table = provider_table(&mut docs.providers, provider)?;
    let mut entries = match provider_table.get("models") {
        None => Array::new(),
        Some(item) if item.is_array_of_tables() => item
            .clone()
            .into_value()
            .ok()
            .and_then(|value| value.as_array().cloned())
            .ok_or_else(|| reload_err("providers.models", "expected a model array"))?,
        Some(item) => item
            .as_array()
            .cloned()
            .ok_or_else(|| reload_err("providers.models", "expected a model array"))?,
    };
    let resolver = local_resolver(state, provider)?;
    for model in models {
        let path = format!("providers.{provider}.models[{}]", entries.len());
        entries.push(model_value(model, &resolver, &path)?);
    }
    provider_table.insert("models", value(entries));
    for model in models {
        add_profile(docs, state, provider, model)?;
    }
    Ok(())
}

fn find_model<'a>(
    state: &'a ConfigState,
    provider: &str,
    model: &str,
) -> Result<&'a ModelSpec, ConfigReloadError> {
    state
        .providers
        .get(provider)
        .and_then(|config| config.models.iter().find(|spec| spec.id == model))
        .ok_or_else(|| reload_err("providers.models", "model is no longer configured"))
}

fn default_profile_pins_model(doc: &DocumentMut, default_profile: &str) -> bool {
    doc.get("profiles")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|profiles| profiles.get(default_profile))
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|profile| profile.get("model_id"))
        .is_some()
}

fn set_default_model(
    docs: &mut Documents,
    state: &ConfigState,
    provider: &str,
    model: &str,
) -> Result<(), ConfigReloadError> {
    let spec = find_model(state, provider, model)?;
    let default_profile = state.core.default_profile.as_str();
    if default_profile == DEFAULT_PROFILE_ID
        && !default_profile_pins_model(&docs.core, default_profile)
    {
        let profile = docs
            .configured
            .default_profile
            .as_deref()
            .filter(|name| *name != DEFAULT_PROFILE_ID)
            .map(|_| DEFAULT_PROFILE_ID.to_owned());
        docs.select(profile, Some(format!("{provider}/{model}")));
        return Ok(());
    }

    let existing = state
        .profiles
        .iter()
        .filter(|(_, profile)| resolve_route(state, &profile.model_id) == Some((provider, model)))
        .min_by_key(|(id, _)| {
            (
                id.as_str() != default_profile,
                id.as_str().starts_with(MANAGED_PREFIX),
                id.as_str(),
            )
        })
        .map(|(id, _)| id.as_str().to_owned());

    let target_profile = if let Some(name) = existing {
        name
    } else {
        add_profile(docs, state, provider, spec)?
    };
    docs.select_profile(Some(target_profile));
    Ok(())
}

fn add_profile(
    docs: &mut Documents,
    state: &ConfigState,
    provider: &str,
    model: &ModelSpec,
) -> Result<String, ConfigReloadError> {
    let profiles = &mut docs.saved.profiles;
    let route = format!("{}:{provider}", model.id);
    let base = format!("{MANAGED_PREFIX}{provider}/{}", model.id);
    let last_suffix = state
        .profiles
        .len()
        .saturating_add(profiles.len())
        .saturating_add(1);
    let name = std::iter::once(base.clone())
        .chain((2..=last_suffix).map(|suffix| format!("{base}#{suffix}")))
        .find(|name| {
            !profiles.contains_key(name) && !state.profiles.keys().any(|id| id.as_str() == name)
        })
        .ok_or_else(|| reload_err("profiles", "no available profile ID"))?;
    profiles.insert(name.clone(), route);
    Ok(name)
}

fn model_value(
    model: &ModelSpec,
    resolver: &ModelResolver<'_>,
    path: &str,
) -> Result<Value, ConfigReloadError> {
    let mut base = resolver.baseline(&model.id, None);
    let mut entry = InlineTable::new();
    entry.insert("id", Value::from(model.id.as_str()));
    if let Some(name) = &model.display_name
        && model.display_name != base.display_name
    {
        entry.insert("display_name", Value::from(name.as_str()));
    }
    if model.protocol != base.protocol {
        let protocol = model
            .protocol
            .serialize(toml_edit::ser::ValueSerializer::new())
            .map_err(|err| reload_err(format!("{path}.protocol"), err.to_string()))?;
        entry.insert("protocol", protocol);
        base = resolver.baseline(&model.id, Some(model.protocol));
    }
    let changes = difference(&model.capabilities, &base.capabilities, path)?;
    if !changes.is_empty() {
        let value = changes
            .serialize(toml_edit::ser::ValueSerializer::new())
            .map_err(|err| reload_err(format!("{path}.capabilities"), err.to_string()))?;
        entry.insert("capabilities", value);
    }
    if entry.len() == 1 {
        return Ok(Value::from(model.id.as_str()));
    }
    Ok(Value::InlineTable(entry))
}

fn remove_provider(
    docs: &mut Documents,
    state: &ConfigState,
    provider: &str,
    replacement: Option<&(String, String)>,
) -> Result<(), ConfigReloadError> {
    ensure_provider(state, provider)?;
    let replacement = replacement.map(|(name, id)| (name.as_str(), id.as_str()));
    if let Some((name, id)) = replacement
        && (name == provider || resolve_route(state, &format!("{id}:{name}")) != Some((name, id)))
    {
        return Err(reload_err("providers", "replacement model is unavailable"));
    }
    let removing_last = replacement.is_none()
        && state
            .providers
            .iter()
            .all(|(name, config)| name == provider || config.models.is_empty());
    rebind_defaults(docs, provider, replacement, removing_last)?;
    rebind_hybrid(docs, provider, replacement);
    rebind_global_profiles(
        &mut docs.core,
        state,
        RebindScope::RemoveProvider {
            provider,
            replacement,
        },
    )?;
    // The built-in model and the active profile can refer to different providers.
    let selection = docs.saved.selection.as_ref();
    let replace_model = selection
        .and_then(|choice| choice.model.as_deref())
        .and_then(|route| route.split_once('/'))
        .or_else(|| builtin_default_route(state))
        .is_some_and(|(owner, _)| owner == provider);
    let replace_profile = selection
        .and_then(|choice| choice.profile.as_ref())
        .and_then(|name| docs.saved.profiles.get(name))
        .and_then(|route| route.rsplit_once(':'))
        .is_some_and(|(_, owner)| owner == provider);
    if replace_profile {
        if let Some((next_provider, next_model)) = replacement {
            set_default_model(docs, state, next_provider, next_model)?;
        } else {
            docs.select_profile(None);
        }
    }
    if replace_model {
        docs.pin_model(replacement);
    }
    docs.saved.profiles.retain(|_, route| {
        route
            .rsplit_once(':')
            .is_none_or(|(_, owner)| owner != provider)
    });
    docs.saved.thinking_efforts.remove(provider);
    providers_table(&mut docs.providers)?.remove(provider);
    Ok(())
}

fn rebind_defaults(
    docs: &mut Documents,
    provider: &str,
    replacement: Option<(&str, &str)>,
    removing_last: bool,
) -> Result<(), ConfigReloadError> {
    let Some(core) = docs
        .core
        .get_mut("core")
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return Ok(());
    };
    let base = &mut docs.configured;
    if base
        .default_model
        .as_deref()
        .and_then(|id| id.split_once('/'))
        .is_some_and(|(owner, _)| owner == provider)
    {
        if let Some((owner, id)) = replacement {
            let route = format!("{owner}/{id}");
            core.insert("default_model", value(route.as_str()));
            base.default_model = Some(route);
        } else if removing_last {
            core.remove("default_model");
            base.default_model = None;
        } else {
            return Err(reload_err(
                "core.default_model",
                "choose a replacement model",
            ));
        }
    }
    if let Some(choice) = &mut docs.saved.selection {
        choice.configured_model.clone_from(&base.default_model);
    }
    Ok(())
}

fn rebind_hybrid(docs: &mut Documents, provider: &str, replacement: Option<(&str, &str)>) {
    let matches_provider = |route: &str| {
        route
            .split_once('/')
            .is_some_and(|(owner, _)| owner == provider)
    };
    let next_route = replacement.map(|(owner, id)| format!("{owner}/{id}"));
    if let Some(table) = docs
        .core
        .get_mut("hybrid")
        .and_then(toml_edit::Item::as_table_like_mut)
        && let Some(base) = docs.configured_hybrid.as_mut()
    {
        for (key, slot) in [
            ("brain", &mut base.brain),
            ("eye", &mut base.eye),
            ("hand", &mut base.hand),
        ] {
            if slot.as_deref().is_some_and(matches_provider) {
                if let Some(route) = &next_route {
                    table.insert(key, value(route.as_str()));
                    *slot = Some(route.clone());
                } else {
                    table.remove(key);
                    *slot = None;
                }
            }
        }
    }
    if let Some(choice) = &mut docs.saved.selection {
        choice.configured_brain = docs
            .configured_hybrid
            .as_ref()
            .and_then(|h| h.brain.clone());
    }
    for (baseline, saved_baseline, saved_override) in [
        (
            docs.configured_hybrid.as_ref().and_then(|h| h.eye.clone()),
            &mut docs.saved.hybrid.configured_eye,
            &mut docs.saved.hybrid.eye,
        ),
        (
            docs.configured_hybrid.as_ref().and_then(|h| h.hand.clone()),
            &mut docs.saved.hybrid.configured_hand,
            &mut docs.saved.hybrid.hand,
        ),
    ] {
        if saved_override
            .as_deref()
            .is_some_and(|r| !r.is_empty() && matches_provider(r))
        {
            if let Some(route) = &next_route {
                *saved_baseline = baseline;
                *saved_override = Some(route.clone());
            } else {
                *saved_baseline = None;
                *saved_override = None;
            }
        } else if saved_baseline.is_some() {
            if baseline.is_none() && saved_override.as_deref() == Some("") {
                *saved_override = None;
            }
            *saved_baseline = baseline;
        }
    }
}
