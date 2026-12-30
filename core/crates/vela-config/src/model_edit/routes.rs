//! Resolve model routes and preserve user profiles when provider accounts change.

use toml_edit::{DocumentMut, Item, value};
use vela_protocol::ThinkingEffort;
use vela_protocol::contracts::config::{ConfigReloadError, ModelConfigEdit};

use crate::pipeline::reload_err;
use crate::state::{ConfigState, DEFAULT_PROFILE_ID};

pub(super) fn builtin_default_route(state: &ConfigState) -> Option<(&str, &str)> {
    if !state.builtin_default {
        return None;
    }
    let (_, profile) = state
        .profiles
        .iter()
        .find(|(id, _)| id.as_str() == DEFAULT_PROFILE_ID)?;
    resolve_route(state, &profile.model_id)
}

#[derive(Clone, Copy)]
pub(super) enum RebindScope<'a> {
    PinModel {
        provider: &'a str,
        model: &'a str,
    },
    RemoveProvider {
        provider: &'a str,
        replacement: Option<(&'a str, &'a str)>,
    },
}

pub(super) fn rebind_global_profiles(
    doc: &mut DocumentMut,
    state: &ConfigState,
    scope: RebindScope<'_>,
) -> Result<(), ConfigReloadError> {
    let (provider, pin_model, replacement) = match scope {
        RebindScope::PinModel { provider, model } => {
            (provider, Some(model), Some((provider, model)))
        }
        RebindScope::RemoveProvider {
            provider,
            replacement,
        } => (provider, None, replacement),
    };
    let Some(profiles) = doc.get_mut("profiles").and_then(Item::as_table_like_mut) else {
        return Ok(());
    };
    for (name, item) in profiles.iter_mut() {
        let Some(profile) = item.as_table_like_mut() else {
            continue;
        };
        let Some(configured) = profile.get("model_id").and_then(Item::as_str) else {
            continue;
        };
        let Some((owner, model)) = resolve_route(state, configured) else {
            continue;
        };
        if owner != provider
            || pin_model.is_some_and(|pin| pin != model || configured.trim() != pin)
        {
            continue;
        }
        if let Some((next_provider, next_model)) = replacement {
            profile.insert("model_id", value(format!("{next_model}:{next_provider}")));
            if pin_model.is_none()
                && let Some(options) = profile
                    .get_mut("model_options")
                    .and_then(Item::as_table_like_mut)
            {
                let caps = state
                    .providers
                    .get(next_provider)
                    .and_then(|cfg| cfg.models.iter().find(|spec| spec.id == next_model))
                    .map(|spec| &spec.capabilities.thinking);
                if let Some(configured) = options
                    .get("thinking_effort")
                    .and_then(Item::as_str)
                    .and_then(ThinkingEffort::from_name)
                    && !caps.is_some_and(|cap| cap.allows_request(configured))
                {
                    options.remove("thinking_effort");
                }
            }
        } else {
            return Err(reload_err(
                format!("profiles.{name}.model_id"),
                "choose a replacement model for this profile",
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_routes(
    before: &ConfigState,
    after: &ConfigState,
    edit: &ModelConfigEdit,
) -> Result<(), ConfigReloadError> {
    let default_target = match edit {
        ModelConfigEdit::SetDefaultModel { provider, model }
        | ModelConfigEdit::SetThinking {
            provider,
            model,
            make_default: true,
            ..
        }
        | ModelConfigEdit::SetHybridRoles {
            manager: Some((provider, model)),
            ..
        } => Some((provider.as_str(), model.as_str())),
        _ => None,
    };
    for (id, profile) in &before.profiles {
        let Some(old) = resolve_route(before, &profile.model_id) else {
            continue;
        };
        let Some(next) = after.profiles.get(id) else {
            continue;
        };
        let resolved = resolve_route(after, &next.model_id);
        if let ModelConfigEdit::RemoveProvider {
            provider,
            replacement,
        } = edit
            && old.0 == provider
        {
            let expected = replacement
                .as_ref()
                .map(|(provider, model)| (provider.as_str(), model.as_str()));
            if resolved == expected || (expected.is_none() && next.model_id == "default") {
                continue;
            }
        } else if let Some(target) = default_target
            && id.as_str() == DEFAULT_PROFILE_ID
            && resolved == Some(target)
        {
            continue;
        } else if resolved == Some(old) {
            continue;
        }
        return Err(reload_err(
            format!("profiles.{id}.model_id"),
            "this profile would lose its model route; check the workspace configuration",
        ));
    }
    Ok(())
}

pub(super) fn resolve_route<'a>(state: &'a ConfigState, id: &str) -> Option<(&'a str, &'a str)> {
    let id = id.trim();
    if let Some((model, provider)) = id.rsplit_once(':')
        && let Some((name, config)) = state.providers.get_key_value(provider)
    {
        let model = config.models.iter().find(|spec| spec.id == model)?;
        return Some((name, &model.id));
    }
    let mut routes = state.providers.iter().filter_map(|(name, config)| {
        config
            .models
            .iter()
            .find(|spec| spec.id == id)
            .map(|spec| (name.as_str(), spec.id.as_str()))
    });
    let route = routes.next()?;
    routes.next().is_none().then_some(route)
}
