//! Project-level workspace configuration merging and tighten-only security validation.

use std::collections::BTreeSet;
use std::path::Path;

use vela_protocol::contracts::config::ConfigReloadError;
use vela_protocol::{PolicyMode, ToolFilter};

use super::merge::{
    MergedConfig, MergedPolicy, merge_core, merge_profile_non_security, reload_err,
};
use super::merge_sections::{merge_context, merge_extensions, merge_gateway, merge_session};
use super::raw::{RawConfig, RawPolicyConfig, RawProfileConfig};

struct ProfileBaseline {
    mode: PolicyMode,
    filter: ToolFilter,
}

pub(crate) fn merge_project_layer(
    merged: &mut MergedConfig,
    raw: RawConfig,
    origin_dir: Option<&Path>,
) -> Result<(), ConfigReloadError> {
    if raw.hybrid.is_some() {
        return Err(reload_err("hybrid", "hybrid model routing is user-global"));
    }
    if raw.web_search.is_some() {
        return Err(reload_err(
            "web_search",
            "web search routing is user-global",
        ));
    }
    if raw.models.is_some() {
        return Err(reload_err(
            "models",
            "model presets and network settings are user-global",
        ));
    }
    if raw.core.policy_mode.is_some() {
        return Err(reload_err(
            "core.policy_mode",
            "permission mode is a user-global setting",
        ));
    }

    let baseline = merged
        .profiles
        .get(&merged.core.default_profile)
        .map_or_else(
            || ProfileBaseline {
                mode: PolicyMode::default(),
                filter: ToolFilter::All,
            },
            |p| ProfileBaseline {
                mode: p.policy_mode,
                filter: p.tool_allowlist.clone(),
            },
        );

    let pins_default_model = raw.core.default_model.is_some();
    merge_core(&mut merged.core, raw.core);
    if pins_default_model {
        // A workspace-level default model outranks the user-global `[hybrid].manager` pointer,
        // just like CLI `--model` and a saved picker choice do.
        merged.manager_overridden = true;
    }
    for (name, prof) in raw.profiles {
        merge_project_profile(merged, &name, prof, origin_dir, &baseline)?;
    }
    merge_project_policy(&mut merged.policy, raw.policy)?;
    merge_context(&mut merged.context, &raw.context);
    merge_session(&mut merged.session, raw.session);
    merge_gateway(&mut merged.gateway, raw.gateway);
    if raw.extensions.skill_dirs.is_some() {
        return Err(reload_err(
            "extensions.skill_dirs",
            "skill roots can only be set in user configuration",
        ));
    }
    if raw.extensions.mcp_servers.is_some() {
        return Err(reload_err(
            "extensions.mcp_servers",
            "MCP commands require user configuration",
        ));
    }
    merge_extensions(&mut merged.extensions, raw.extensions);
    Ok(())
}

fn merge_project_profile(
    merged: &mut MergedConfig,
    name: &str,
    prof: RawProfileConfig,
    origin_dir: Option<&Path>,
    default_baseline: &ProfileBaseline,
) -> Result<(), ConfigReloadError> {
    let existing = merged.profiles.get(name);
    let base_mode = existing.map_or(default_baseline.mode, |p| p.policy_mode);
    let base_filter = existing.map_or_else(
        || default_baseline.filter.clone(),
        |p| p.tool_allowlist.clone(),
    );

    if let Some(proj_mode) = prof.policy_mode
        && proj_mode.0.strictness_rank() < base_mode.strictness_rank()
    {
        return Err(reload_err(
            format!("profiles.{name}.policy_mode"),
            format!(
                "project config cannot relax policy_mode from {base_mode:?} to {:?}",
                proj_mode.0
            ),
        ));
    }

    if let Some(ref proj_filter) = prof.tool_allowlist {
        validate_project_tool_filter(
            &base_filter,
            &proj_filter.0,
            &format!("profiles.{name}.tool_allowlist"),
        )?;
    }

    let entry = merged.profiles.entry(name.to_owned()).or_default();
    entry.is_builtin_default = false;
    entry.policy_mode = prof.policy_mode.map_or(base_mode, |m| m.0);
    entry.tool_allowlist = prof
        .tool_allowlist
        .as_ref()
        .map_or(base_filter.clone(), |f| base_filter.tighten(&f.0));

    merge_profile_non_security(entry, prof, origin_dir, true);
    Ok(())
}

fn validate_project_tool_filter(
    base: &ToolFilter,
    project: &ToolFilter,
    location: &str,
) -> Result<(), ConfigReloadError> {
    match (base, project) {
        (ToolFilter::All, _)
        | (ToolFilter::Allow(_) | ToolFilter::Deny(_), ToolFilter::Deny(_)) => Ok(()),
        (ToolFilter::Allow(_), ToolFilter::All) => Err(reload_err(
            location,
            "project config cannot widen tool_allowlist from Allow(...) to All",
        )),
        (ToolFilter::Deny(_), ToolFilter::All) => Err(reload_err(
            location,
            "project config cannot clear global Deny tool_allowlist with All",
        )),
        (ToolFilter::Allow(allowed), ToolFilter::Allow(proj)) => {
            let allowed_set: BTreeSet<&str> = allowed.iter().map(String::as_str).collect();
            if let Some(extra) = proj.iter().find(|t| !allowed_set.contains(t.as_str())) {
                return Err(reload_err(
                    location,
                    format!("project config cannot allow tool `{extra}` outside global allowlist"),
                ));
            }
            Ok(())
        }
        (ToolFilter::Deny(denied), ToolFilter::Allow(proj)) => {
            let denied_set: BTreeSet<&str> = denied.iter().map(String::as_str).collect();
            if let Some(reopened) = proj.iter().find(|t| denied_set.contains(t.as_str())) {
                return Err(reload_err(
                    location,
                    format!("project config cannot re-enable globally denied tool `{reopened}`"),
                ));
            }
            Ok(())
        }
    }
}

fn merge_project_policy(
    target: &mut MergedPolicy,
    raw: RawPolicyConfig,
) -> Result<(), ConfigReloadError> {
    if let Some(proj_allow) = raw.allow {
        let base_allow: BTreeSet<&str> = target.allow.iter().map(String::as_str).collect();
        if let Some(extra) = proj_allow.iter().find(|r| !base_allow.contains(r.as_str())) {
            return Err(reload_err(
                "policy.allow",
                format!("project config cannot add static allow rule `{extra}`"),
            ));
        }
        target.allow = proj_allow;
    }
    if let Some(proj_deny) = raw.deny {
        append_unique(&mut target.deny, proj_deny);
    }
    if let Some(proj_paths) = raw.protected_paths {
        append_unique(&mut target.protected_paths, proj_paths);
    }
    Ok(())
}

fn append_unique<T: Eq>(target: &mut Vec<T>, extra: Vec<T>) {
    for item in extra {
        if !target.contains(&item) {
            target.push(item);
        }
    }
}
