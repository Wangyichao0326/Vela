//! Cross-field validation and final `ConfigState` construction.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use vela_protocol::contracts::config::{
    ConfigReloadError, ContextConfig, HybridRoleRoute, HybridSnapshot, ModelPresets, ModelSpec,
    PolicyStaticConfig, ProviderConfig, WebSearchConfig,
};
use vela_protocol::{ProfileId, ThinkingEffort};

use crate::loader::EnvSource;
use crate::pipeline::merge::MergedHybrid;
use crate::pipeline::{
    MergedConfig, MergedCore, MergedProfile, MergedProvider, reload_err, resolve_system_prompt,
};
use crate::state::{
    ConfigState, CoreConfig, DEFAULT_PROFILE_ID, ExtensionsConfig, GatewayConfig, ProfileConfig,
};

use super::provider::build_providers;

pub(crate) fn validate_and_build(
    merged: MergedConfig,
    working_directory: Option<&Path>,
    env: &dyn EnvSource,
    catalog: std::sync::Arc<ModelPresets>,
) -> Result<ConfigState, ConfigReloadError> {
    let built = build_providers(&merged.providers, env, &catalog)?;
    let hybrid = build_hybrid(&merged.hybrid, &built.providers, &merged.providers)?;
    let effective_default_model = if merged.brain_overridden {
        merged.core.default_model.as_deref()
    } else {
        merged
            .hybrid
            .brain
            .as_deref()
            .or(merged.core.default_model.as_deref())
    };
    let mut profiles = build_profiles(
        &merged.profiles,
        &built.providers,
        working_directory,
        effective_default_model,
    )?;
    apply_thinking_preferences(&merged, &built.providers, &mut profiles)?;
    let core = validate_core(&merged.core, &profiles)?;
    validate_context(&merged.context)?;
    validate_gateway(&merged.gateway)?;
    validate_extensions(&merged.extensions)?;

    validate_search(
        &merged.web_search,
        &built.providers,
        merged.extensions.max_tool_timeout_ms,
    )?;

    Ok(ConfigState {
        catalog,
        web_search: merged.web_search,
        revision: 1,
        model_settings: merged.models,
        core,
        hybrid,
        providers: built.providers,
        profiles,
        policy: PolicyStaticConfig {
            revision: 1,
            allow: merged.policy.allow,
            deny: merged.policy.deny,
            protected_paths: merged.policy.protected_paths,
        },
        context: ContextConfig {
            revision: 1,
            ..merged.context
        },
        session: merged.session,
        gateway: merged.gateway,
        extensions: merged.extensions,
        credential_statuses: built.statuses,
        builtin_default: merged.profiles[DEFAULT_PROFILE_ID].is_builtin_default
            && merged.core.default_model.is_none(),
        preset_bindings: built.preset_bindings,
    })
}

fn validate_search(
    search: &WebSearchConfig,
    providers: &HashMap<String, ProviderConfig>,
    max_timeout: u64,
) -> Result<(), ConfigReloadError> {
    if let WebSearchConfig::Tool { model, timeout_ms } = search {
        if let Some(model) = model {
            let supported = model.rsplit_once(':').is_some_and(|(id, name)| {
                providers.get(name).is_some_and(|p| {
                    p.models
                        .iter()
                        .any(|m| m.id == id && m.capabilities.hosted_web_search)
                })
            });
            if !supported {
                return Err(reload_err(
                    "web_search.model",
                    format!(
                        "invalid model `{model}`; expected a configured `model:provider` with `capabilities.hosted_web_search = true`"
                    ),
                ));
            }
        }
        if *timeout_ms == 0 || *timeout_ms > max_timeout {
            return Err(reload_err(
                "web_search.timeout_ms",
                "must be positive and within extensions.max_tool_timeout_ms",
            ));
        }
    }

    Ok(())
}

/// Rebind only the already loaded accounts. Refresh never reads user TOML,
/// project settings, prompt files or environment credentials.
pub(crate) fn refresh_catalog(
    state: &ConfigState,
    catalog: ModelPresets,
) -> Result<ConfigState, ConfigReloadError> {
    let mut next = state.clone();
    for (name, binding) in &state.preset_bindings {
        let preset = catalog
            .providers
            .iter()
            .find(|p| p.available && p.id == binding.id);
        let (base_url, protocols, models) = binding.route.resolve(name, preset)?;
        let target = next
            .providers
            .get_mut(name)
            .ok_or_else(|| reload_err("providers", "missing account"))?;
        target.base_url = base_url;
        target.protocols = protocols;
        target.models = models;
        for (id, preference) in &binding.efforts {
            if let Some(effort) = preference.effort()
                && !target.models.iter().any(|m| {
                    &m.id == id && m.capabilities.thinking.supported_efforts.contains(&effort)
                })
            {
                return Err(reload_err(
                    format!("thinking_efforts.{name}.{id}"),
                    "update conflicts with saved thinking effort",
                ));
            }
        }
    }
    for (name, profile) in &next.profiles {
        if let Some(effort) = profile.model_options.thinking_effort {
            validate_thinking_effort(
                name.as_str(),
                effort,
                &resolve_model_specs(&next.providers, &profile.model_id),
            )?;
        }
    }
    validate_search(
        &next.web_search,
        &next.providers,
        next.extensions.max_tool_timeout_ms,
    )?;
    validate_hybrid_capabilities(&next.hybrid, &next.providers)?;
    next.catalog = std::sync::Arc::new(catalog);
    Ok(next)
}

fn build_hybrid(
    raw: &MergedHybrid,
    providers: &HashMap<String, ProviderConfig>,
    merged_providers: &BTreeMap<String, MergedProvider>,
) -> Result<HybridSnapshot, ConfigReloadError> {
    let resolve_role = |field: &str, value: Option<&str>| {
        value
            .map(|route| resolve_hybrid_route(field, route, providers, merged_providers))
            .transpose()
    };
    let brain = resolve_role("hybrid.brain", raw.brain.as_deref())?;
    let explicit_eye = resolve_role("hybrid.eye", raw.eye.as_deref())?;
    let hand = resolve_role("hybrid.hand", raw.hand.as_deref())?;
    let eye_reuses_hand = explicit_eye.is_none() && hand.is_some();
    let eye = explicit_eye.or_else(|| hand.clone());
    Ok(HybridSnapshot {
        revision: 1,
        brain,
        eye,
        hand,
        eye_reuses_hand,
    })
}

fn resolve_hybrid_route(
    location: &str,
    route: &str,
    providers: &HashMap<String, ProviderConfig>,
    merged_providers: &BTreeMap<String, MergedProvider>,
) -> Result<HybridRoleRoute, ConfigReloadError> {
    let (provider_name, model_name) = route
        .split_once('/')
        .ok_or_else(|| reload_err(location, "expected provider/model"))?;
    let spec = providers
        .get(provider_name)
        .and_then(|p| p.models.iter().find(|m| m.id == model_name))
        .ok_or_else(|| {
            reload_err(
                location,
                format!("model `{model_name}` is not configured on provider `{provider_name}`"),
            )
        })?;
    if !spec.capabilities.tool_calling {
        return Err(reload_err(
            location,
            format!(
                "model `{provider_name}/{model_name}` must support tool_calling for hybrid mode"
            ),
        ));
    }
    let thinking_effort = merged_providers
        .get(provider_name)
        .and_then(|p| p.thinking_efforts.get(model_name))
        .and_then(|pref| pref.effort());
    Ok(HybridRoleRoute {
        model_id: format!("{model_name}:{provider_name}"),
        thinking_effort,
    })
}

fn validate_hybrid_capabilities(
    hybrid: &HybridSnapshot,
    providers: &HashMap<String, ProviderConfig>,
) -> Result<(), ConfigReloadError> {
    // An `eye` that reuses `hand` would only repeat the same route under a misleading field.
    let eye = if hybrid.eye_reuses_hand {
        None
    } else {
        hybrid.eye.as_ref()
    };
    for (field, role) in [
        ("hybrid.brain", hybrid.brain.as_ref()),
        ("hybrid.eye", eye),
        ("hybrid.hand", hybrid.hand.as_ref()),
    ] {
        let Some(route) = role else {
            continue;
        };
        let specs = resolve_model_specs(providers, &route.model_id);
        let Some(spec) = specs.first() else {
            return Err(reload_err(
                field,
                format!("model `{}` is no longer available", route.display_route()),
            ));
        };
        if !spec.capabilities.tool_calling {
            return Err(reload_err(
                field,
                format!(
                    "model `{}` must support tool_calling for hybrid mode",
                    route.display_route()
                ),
            ));
        }
    }
    Ok(())
}

fn build_profiles(
    raw_profiles: &BTreeMap<String, MergedProfile>,
    providers: &HashMap<String, ProviderConfig>,
    working_directory: Option<&Path>,
    default_model: Option<&str>,
) -> Result<HashMap<ProfileId, ProfileConfig>, ConfigReloadError> {
    let default_route = default_model
        .map(|route| {
            let (provider, model) = route
                .split_once('/')
                .ok_or_else(|| reload_err("core.default_model", "expected provider/model"))?;
            if !providers
                .get(provider)
                .is_some_and(|p| p.models.iter().any(|m| m.id == model))
            {
                return Err(reload_err(
                    "core.default_model",
                    format!("model `{model}` is not configured on provider `{provider}`"),
                ));
            }
            Ok(format!("{model}:{provider}"))
        })
        .transpose()?;
    let mut profiles = HashMap::with_capacity(raw_profiles.len());
    for (name, raw) in raw_profiles {
        let profile_id = ProfileId::new(name)
            .map_err(|err| reload_err(format!("profiles.{name}"), err.to_string()))?;
        let model_id = match (&raw.model_id, &default_route) {
            (None, Some(route)) => route.clone(),
            _ => resolve_profile_model_id(name, raw, providers)?,
        };
        validate_profile_bounds(name, raw)?;

        let specs = resolve_model_specs(providers, &model_id);
        if !raw.is_builtin_default && !providers.is_empty() && specs.is_empty() {
            return Err(reload_err(
                format!("profiles.{name}.model_id"),
                format!("model `{model_id}` is not defined in any configured provider"),
            ));
        }
        if !raw.is_builtin_default && providers.is_empty() {
            return Err(reload_err(
                format!("profiles.{name}.model_id"),
                format!(
                    "model `{model_id}` cannot be resolved because no providers are configured"
                ),
            ));
        }
        let (system_prompt, resolved_file) = resolve_system_prompt(name, raw, working_directory)?;
        profiles.insert(
            profile_id,
            ProfileConfig {
                system_prompt,
                system_prompt_file: resolved_file,
                model_id,
                tool_allowlist: raw.tool_allowlist.clone(),
                policy_mode: raw.policy_mode,
                max_steps: raw.max_steps,
                model_options: raw.model_options.clone(),
            },
        );
    }
    Ok(profiles)
}

fn resolve_profile_model_id(
    name: &str,
    raw: &MergedProfile,
    providers: &HashMap<String, ProviderConfig>,
) -> Result<String, ConfigReloadError> {
    if let Some(ref explicit) = raw.model_id {
        if explicit.trim().is_empty() {
            return Err(reload_err(
                format!("profiles.{name}.model_id"),
                "model_id must not be empty",
            ));
        }
        return Ok(explicit.clone());
    }

    if raw.is_builtin_default {
        return Ok(first_configured_model(providers).unwrap_or_else(|| "default".to_owned()));
    }

    Err(reload_err(
        format!("profiles.{name}.model_id"),
        "profile must specify `model_id`",
    ))
}

fn apply_thinking_preferences(
    merged: &MergedConfig,
    providers: &HashMap<String, ProviderConfig>,
    profiles: &mut HashMap<ProfileId, ProfileConfig>,
) -> Result<(), ConfigReloadError> {
    for (provider, raw) in &merged.providers {
        for (model, preference) in &raw.thinking_efforts {
            let path = format!("thinking_efforts.{provider}.{model}");
            let spec = providers[provider]
                .models
                .iter()
                .find(|spec| &spec.id == model)
                .ok_or_else(|| {
                    reload_err(
                        &path,
                        format!("model `{model}` is not configured on provider `{provider}`"),
                    )
                })?;
            let capability = &spec.capabilities.thinking;
            let effort = preference.effort();
            if effort.is_some_and(|value| !capability.supported_efforts.contains(&value)) {
                return Err(reload_err(
                    path,
                    format!(
                        "model `{model}` on provider `{provider}` does not support thinking effort {effort:?}"
                    ),
                ));
            }
            for profile in profiles.values_mut() {
                let specs = resolve_model_specs(providers, profile.model_id.trim());
                if let [resolved] = specs.as_slice()
                    && std::ptr::eq(*resolved, spec)
                {
                    profile.model_options.thinking_effort = effort;
                }
            }
        }
    }
    for (id, profile) in profiles.iter() {
        if let Some(effort) = profile.model_options.thinking_effort {
            let specs = resolve_model_specs(providers, &profile.model_id);
            validate_thinking_effort(id.as_str(), effort, &specs)?;
        }
    }
    Ok(())
}

fn first_configured_model(providers: &HashMap<String, ProviderConfig>) -> Option<String> {
    let mut names: Vec<&String> = providers.keys().collect();
    names.sort();
    for prov_name in names {
        if let Some(spec) = providers.get(prov_name).and_then(|p| p.models.first()) {
            return Some(format!("{}:{prov_name}", spec.id));
        }
    }
    None
}

fn resolve_model_specs<'a>(
    providers: &'a HashMap<String, ProviderConfig>,
    model_id: &str,
) -> Vec<&'a ModelSpec> {
    if let Some((model_name, provider_name)) = model_id.rsplit_once(':')
        && let Some(provider) = providers.get(provider_name)
    {
        return provider
            .models
            .iter()
            .filter(|spec| spec.id == model_name)
            .collect();
    }

    providers
        .values()
        .flat_map(|p| p.models.iter())
        .filter(|spec| spec.id == model_id)
        .collect()
}

fn validate_thinking_effort(
    profile_name: &str,
    effort: ThinkingEffort,
    specs: &[&ModelSpec],
) -> Result<(), ConfigReloadError> {
    if specs.is_empty() {
        return Ok(());
    }
    for spec in specs {
        let cap = &spec.capabilities.thinking;
        if !cap.supported {
            return Err(reload_err(
                format!("profiles.{profile_name}.model_options.thinking_effort"),
                format!("model `{}` does not support thinking mode", spec.id),
            ));
        }
        if !cap.allows_request(effort) {
            return Err(reload_err(
                format!("profiles.{profile_name}.model_options.thinking_effort"),
                format!(
                    "model `{}` does not support thinking effort {effort:?}",
                    spec.id
                ),
            ));
        }
    }
    Ok(())
}

fn validate_profile_bounds(name: &str, raw: &MergedProfile) -> Result<(), ConfigReloadError> {
    if raw.max_steps == 0 {
        return Err(reload_err(
            format!("profiles.{name}.max_steps"),
            "max_steps must be >= 1",
        ));
    }
    if let Some(temp) = raw.model_options.temperature
        && (!temp.is_finite() || temp < 0.0)
    {
        return Err(reload_err(
            format!("profiles.{name}.model_options.temperature"),
            "temperature must be finite and >= 0.0",
        ));
    }
    if let Some(top_p) = raw.model_options.top_p
        && (!top_p.is_finite() || top_p <= 0.0 || top_p > 1.0)
    {
        return Err(reload_err(
            format!("profiles.{name}.model_options.top_p"),
            "top_p must be finite and within (0.0, 1.0]",
        ));
    }
    if raw.model_options.max_tokens == Some(0) {
        return Err(reload_err(
            format!("profiles.{name}.model_options.max_tokens"),
            "max_tokens must be >= 1",
        ));
    }
    Ok(())
}

fn validate_core(
    raw: &MergedCore,
    profiles: &HashMap<ProfileId, ProfileConfig>,
) -> Result<CoreConfig, ConfigReloadError> {
    let default_profile = ProfileId::new(&raw.default_profile)
        .map_err(|err| reload_err("core.default_profile", err.to_string()))?;
    if !profiles.contains_key(&default_profile) {
        return Err(reload_err(
            "core.default_profile",
            format!("default profile `{default_profile}` does not exist in profiles"),
        ));
    }

    let subagent_profile = match raw.subagent_profile.as_deref() {
        Some(name) => {
            let id = ProfileId::new(name)
                .map_err(|err| reload_err("core.subagent_profile", err.to_string()))?;
            if !profiles.contains_key(&id) {
                return Err(reload_err(
                    "core.subagent_profile",
                    format!("subagent profile `{id}` does not exist in profiles"),
                ));
            }
            Some(id)
        }
        None => None,
    };

    if raw.max_concurrent_subagents_per_step == 0 {
        return Err(reload_err(
            "core.max_concurrent_subagents_per_step",
            "max_concurrent_subagents_per_step must be >= 1",
        ));
    }
    if raw.max_active_runs == 0 {
        return Err(reload_err(
            "core.max_active_runs",
            "max_active_runs must be >= 1",
        ));
    }
    if raw.log_level.trim().is_empty() {
        return Err(reload_err("core.log_level", "log_level must not be empty"));
    }

    Ok(CoreConfig {
        default_profile,
        policy_mode: raw.policy_mode,
        subagent_profile,
        max_concurrent_subagents_per_step: raw.max_concurrent_subagents_per_step,
        max_active_runs: raw.max_active_runs,
        log_level: raw.log_level.clone(),
    })
}

fn validate_context(ctx: &ContextConfig) -> Result<(), ConfigReloadError> {
    if !ctx.mask_watermark_ratio.is_finite()
        || ctx.mask_watermark_ratio <= 0.0
        || ctx.mask_watermark_ratio >= 1.0
    {
        return Err(reload_err(
            "context.mask_watermark_ratio",
            "mask_watermark_ratio must be within (0.0, 1.0)",
        ));
    }
    if !ctx.compact_watermark_ratio.is_finite()
        || ctx.compact_watermark_ratio <= ctx.mask_watermark_ratio
        || ctx.compact_watermark_ratio > 1.0
    {
        return Err(reload_err(
            "context.compact_watermark_ratio",
            "compact_watermark_ratio must be > mask_watermark_ratio and <= 1.0",
        ));
    }
    if ctx.max_cached_sessions == 0 {
        return Err(reload_err(
            "context.max_cached_sessions",
            "max_cached_sessions must be >= 1",
        ));
    }
    Ok(())
}

fn validate_gateway(gw: &GatewayConfig) -> Result<(), ConfigReloadError> {
    if gw.ws_bind_addr.trim().is_empty() {
        return Err(reload_err(
            "gateway.ws_bind_addr",
            "ws_bind_addr must not be empty",
        ));
    }
    if gw.max_frame_bytes == 0 {
        return Err(reload_err(
            "gateway.max_frame_bytes",
            "max_frame_bytes must be >= 1",
        ));
    }
    if gw.connection_queue_capacity == 0 {
        return Err(reload_err(
            "gateway.connection_queue_capacity",
            "connection_queue_capacity must be >= 1",
        ));
    }
    Ok(())
}

fn validate_extensions(ext: &ExtensionsConfig) -> Result<(), ConfigReloadError> {
    if ext.default_tool_timeout_ms == 0 {
        return Err(reload_err(
            "extensions.default_tool_timeout_ms",
            "default_tool_timeout_ms must be >= 1",
        ));
    }
    if ext.max_tool_timeout_ms < ext.default_tool_timeout_ms {
        return Err(reload_err(
            "extensions.max_tool_timeout_ms",
            "max_tool_timeout_ms must be >= default_tool_timeout_ms",
        ));
    }
    if ext.skill_dirs.iter().any(|dir| !dir.is_absolute()) {
        return Err(reload_err(
            "extensions.skill_dirs",
            "skill directories must be absolute",
        ));
    }
    for (name, server) in &ext.mcp_servers {
        if name.is_empty()
            || name.len() > 56
            || name.contains("__")
            || name.ends_with('_')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(reload_err(
                "extensions.mcp_servers",
                format!(
                    "invalid MCP server name `{name}` (must be 1..=56 chars of [A-Za-z0-9_-], without `__` or trailing `_`)"
                ),
            ));
        }
        if let Some(url) = &server.url {
            validate_http(name, server, url)?;
        } else if server.command.trim().is_empty() || server.bearer_token_env.is_some() {
            return Err(reload_err(
                format!("extensions.mcp_servers.{name}.command"),
                "stdio requires a command and does not accept bearer_token_env",
            ));
        }
        if let Some(timeout_ms) = server.timeout_ms
            && (timeout_ms == 0 || timeout_ms > ext.max_tool_timeout_ms)
        {
            return Err(reload_err(
                format!("extensions.mcp_servers.{name}.timeout_ms"),
                "mcp server timeout_ms must be within 1..=max_tool_timeout_ms",
            ));
        }
    }
    Ok(())
}

fn validate_http(
    name: &str,
    server: &crate::McpServerConfig,
    url: &str,
) -> Result<(), ConfigReloadError> {
    let valid = url::Url::parse(url).is_ok_and(|u| {
        let local = match u.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        (u.scheme() == "https" || u.scheme() == "http" && local)
            && u.has_host()
            && u.username().is_empty()
            && u.password().is_none()
            && u.fragment().is_none()
    });
    if !valid
        || !server.command.is_empty()
        || !server.args.is_empty()
        || !server.env.is_empty()
        || server.bearer_token_env.as_ref().is_some_and(|key| {
            key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
    {
        return Err(reload_err(
            format!("extensions.mcp_servers.{name}.url"),
            "provide an HTTPS URL (HTTP only for loopback), optional bearer_token_env and no stdio settings",
        ));
    }
    Ok(())
}
