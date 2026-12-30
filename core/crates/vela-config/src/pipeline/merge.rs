//! Global configuration layer merging and intermediate merged state types.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::capabilities::ModelSpecList;
use vela_protocol::contracts::config::{
    ConfigReloadError, ContextConfig, ModelProtocol, ModelRule, ModelSpec, OAuthBinding,
    ProtocolDialect, ProviderPreset, ProviderProtocols,
};
use vela_protocol::{ModelOptions, PolicyMode, ThinkingMode, ToolFilter};

use super::merge_sections::{merge_context, merge_extensions, merge_gateway, merge_session};
use super::raw::{
    RawConfig, RawCoreConfig, RawEffortPreference, RawModelOptions, RawPolicyConfig,
    RawProfileConfig, RawProviderConfig,
};
use crate::state::{
    DEFAULT_MAX_ACTIVE_RUNS, DEFAULT_MAX_CONCURRENT_SUBAGENTS, DEFAULT_MAX_STEPS,
    DEFAULT_PROFILE_ID, DEFAULT_PROVIDER_MAX_QUEUED, DEFAULT_PROVIDER_MAX_RETRIES,
    DEFAULT_PROVIDER_TIMEOUT_SECS, ExtensionsConfig, GatewayConfig, SessionConfig,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptFileOrigin {
    pub(crate) path: PathBuf,
    pub(crate) base_dir: Option<PathBuf>,
    pub(crate) is_project: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RawCredential {
    Env(String),
    Inline(String),
    OAuth(OAuthBinding),
}

/// Original instance overrides. Re-resolve these for every catalog revision.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ProviderRoute {
    pub base_url: Option<String>,
    pub default_protocol: Option<ModelProtocol>,
    pub supported_protocols: Option<Vec<ModelProtocol>>,
    pub dialect: Option<ProtocolDialect>,
    pub default_thinking_mode: Option<ThinkingMode>,
    pub model_rules: Option<Vec<ModelRule>>,
    pub models: ModelSpecList,
}

impl ProviderRoute {
    pub fn resolve(
        &self,
        name: &str,
        preset: Option<&ProviderPreset>,
    ) -> Result<(String, ProviderProtocols, Vec<ModelSpec>), ConfigReloadError> {
        let protocols = super::protocols::ProtocolInput {
            default_protocol: self.default_protocol,
            supported_protocols: self.supported_protocols.as_deref(),
            dialect: self.dialect,
            default_thinking_mode: self.default_thinking_mode,
            model_rules: self.model_rules.as_deref(),
        }
        .resolve(preset.map(|p| &p.protocols), &format!("providers.{name}"))?;
        let base_url = self
            .base_url
            .as_deref()
            .or_else(|| preset.map(|p| p.base_url.as_str()))
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                reload_err(
                    format!("providers.{name}.base_url"),
                    "provider `base_url` must not be empty (or specify a valid `preset`)",
                )
            })?;
        let templates = preset
            .filter(|p| p.protocols == protocols)
            .map_or(&[][..], |p| p.models.as_slice());
        let models = self.models.resolve(name, &protocols, templates)?;
        Ok((base_url.to_owned(), protocols, models))
    }
}

#[derive(Clone, Default)]
pub(crate) struct MergedProvider {
    pub(crate) route: ProviderRoute,
    pub(crate) preset_id: Option<String>,
    pub(crate) thinking_efforts: BTreeMap<String, RawEffortPreference>,
    pub(crate) credential: Option<RawCredential>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) max_retries: Option<u32>,
    pub(crate) max_concurrent_requests: Option<u32>,
    pub(crate) max_queued_requests: Option<u32>,
}

impl MergedProvider {
    pub(crate) fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_SECS)
    }

    pub(crate) fn effective_max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(DEFAULT_PROVIDER_MAX_RETRIES)
    }

    pub(crate) fn effective_max_queued(&self) -> u32 {
        self.max_queued_requests
            .unwrap_or(DEFAULT_PROVIDER_MAX_QUEUED)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MergedCore {
    pub(crate) default_profile: String,
    pub(crate) default_model: Option<String>,
    pub(crate) policy_mode: Option<PolicyMode>,
    pub(crate) subagent_profile: Option<String>,
    pub(crate) max_concurrent_subagents_per_step: u32,
    pub(crate) max_active_runs: u32,
    pub(crate) log_level: String,
}

impl Default for MergedCore {
    fn default() -> Self {
        Self {
            default_profile: DEFAULT_PROFILE_ID.to_owned(),
            default_model: None,
            policy_mode: None,
            subagent_profile: None,
            max_concurrent_subagents_per_step: DEFAULT_MAX_CONCURRENT_SUBAGENTS,
            max_active_runs: DEFAULT_MAX_ACTIVE_RUNS,
            log_level: "info".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MergedProfile {
    pub(crate) system_prompt: Option<String>,
    pub(crate) system_prompt_file: Option<PromptFileOrigin>,
    pub(crate) model_id: Option<String>,
    pub(crate) tool_allowlist: ToolFilter,
    /// Permission policy used for tool execution.
    pub(crate) policy_mode: PolicyMode,
    pub(crate) max_steps: u32,
    pub(crate) model_options: ModelOptions,
    pub(crate) is_builtin_default: bool,
}

impl Default for MergedProfile {
    fn default() -> Self {
        Self {
            system_prompt: None,
            system_prompt_file: None,
            model_id: None,
            tool_allowlist: ToolFilter::All,
            policy_mode: PolicyMode::default(),
            max_steps: DEFAULT_MAX_STEPS,
            model_options: ModelOptions::default(),
            is_builtin_default: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MergedPolicy {
    pub(crate) allow: Vec<String>,
    pub(crate) deny: Vec<String>,
    pub(crate) protected_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MergedHybrid {
    pub(crate) brain: Option<String>,
    pub(crate) eye: Option<String>,
    pub(crate) hand: Option<String>,
}

#[derive(Clone)]
pub(crate) struct MergedConfig {
    pub(crate) core: MergedCore,
    pub(crate) hybrid: MergedHybrid,
    pub(crate) brain_overridden: bool,
    pub(crate) web_search: vela_protocol::contracts::config::WebSearchConfig,
    pub(crate) models: super::models::ModelSettings,
    pub(crate) providers: BTreeMap<String, MergedProvider>,
    pub(crate) profiles: BTreeMap<String, MergedProfile>,
    pub(crate) policy: MergedPolicy,
    pub(crate) context: ContextConfig,
    pub(crate) session: SessionConfig,
    pub(crate) gateway: GatewayConfig,
    pub(crate) extensions: ExtensionsConfig,
}

impl Default for MergedConfig {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            DEFAULT_PROFILE_ID.to_owned(),
            MergedProfile {
                is_builtin_default: true,
                ..MergedProfile::default()
            },
        );
        Self {
            core: MergedCore::default(),
            hybrid: MergedHybrid::default(),
            brain_overridden: false,
            web_search: vela_protocol::contracts::config::WebSearchConfig::default(),
            models: super::models::ModelSettings::default(),
            providers: BTreeMap::new(),
            profiles,
            policy: MergedPolicy::default(),
            context: ContextConfig::default(),
            session: SessionConfig::default(),
            gateway: GatewayConfig::default(),
            extensions: ExtensionsConfig::default(),
        }
    }
}

pub(crate) fn merge_global_layer(
    raw: RawConfig,
    providers: BTreeMap<String, RawProviderConfig>,
    presets: Vec<super::models::ProviderPatch>,
    origin_dir: Option<&Path>,
) -> Result<MergedConfig, ConfigReloadError> {
    let mut merged = MergedConfig::default();
    merge_core(&mut merged.core, raw.core);
    if let Some(hybrid) = raw.hybrid {
        merged.hybrid = MergedHybrid {
            brain: hybrid.brain,
            eye: hybrid.eye,
            hand: hybrid.hand,
        };
    }
    if let Some(search) = raw.web_search {
        merged.web_search = search;
    }
    let updates = raw.models.unwrap_or_default();
    merged.models = super::models::ModelSettings {
        auto_update: updates.auto_update,
        refresh_interval_hours: updates.refresh_interval_hours,
        presets,
    };
    merged
        .models
        .validate()
        .map_err(|e| reload_err("models", e.0))?;
    if !merged.models.presets.is_empty() {
        super::presets::compose(None, &merged.models)
            .map_err(|e| reload_err("models.presets", e.0))?;
    }
    for (name, prov) in providers {
        let mut entry = MergedProvider::default();
        merge_provider(&mut entry, prov, &name)?;
        merged.providers.insert(name, entry);
    }
    for (name, prof) in raw.profiles {
        let entry = merged.profiles.entry(name).or_default();
        entry.is_builtin_default = false;
        merge_profile(entry, prof, origin_dir, false);
    }
    merge_global_policy(&mut merged.policy, raw.policy);
    merge_context(&mut merged.context, &raw.context);
    merge_session(&mut merged.session, raw.session);
    merge_gateway(&mut merged.gateway, raw.gateway);
    merge_extensions(&mut merged.extensions, raw.extensions);
    Ok(merged)
}

pub(crate) fn merge_core(target: &mut MergedCore, raw: RawCoreConfig) {
    if raw.default_model.is_some() {
        target.default_model = raw.default_model;
    }
    if let Some(val) = raw.default_profile {
        target.default_profile = val;
    }
    if let Some(mode) = raw.policy_mode {
        target.policy_mode = Some(mode.0);
    }
    if let Some(val) = raw.subagent_profile {
        target.subagent_profile = Some(val);
    }
    if let Some(val) = raw.max_concurrent_subagents_per_step {
        target.max_concurrent_subagents_per_step = val;
    }
    if let Some(val) = raw.max_active_runs {
        target.max_active_runs = val;
    }
    if let Some(val) = raw.log_level {
        target.log_level = val;
    }
}

fn merge_provider(
    target: &mut MergedProvider,
    raw: RawProviderConfig,
    name: &str,
) -> Result<(), ConfigReloadError> {
    let cred_count = usize::from(raw.api_key.is_some())
        + usize::from(raw.api_key_env.is_some())
        + usize::from(raw.oauth.is_some());
    if cred_count > 1 {
        return Err(reload_err(
            format!("providers.{name}"),
            "cannot specify more than one of `api_key`, `api_key_env`, and `oauth` in the same layer",
        ));
    }
    target.route = ProviderRoute {
        base_url: raw.base_url,
        default_protocol: raw.default_protocol,
        supported_protocols: raw.supported_protocols,
        dialect: raw.dialect,
        default_thinking_mode: raw.default_thinking_mode,
        model_rules: raw.model_rules,
        models: raw.models.unwrap_or_default(),
    };
    target.preset_id = raw.preset;
    if let Some(api_key) = raw.api_key {
        target.credential = Some(parse_api_key_value(&api_key, name)?);
    }
    if let Some(var_name) = raw.api_key_env {
        if var_name.trim().is_empty() {
            return Err(reload_err(
                format!("providers.{name}.api_key_env"),
                "api_key_env must not be empty",
            ));
        }
        target.credential = Some(RawCredential::Env(var_name));
    }
    if let Some(oauth) = raw.oauth {
        if oauth.account.trim().is_empty() {
            return Err(reload_err(
                format!("providers.{name}.oauth.account"),
                "oauth.account must not be empty",
            ));
        }
        target.credential = Some(RawCredential::OAuth(oauth));
    }
    if let Some(val) = raw.timeout_secs {
        target.timeout_secs = Some(val);
    }
    if let Some(val) = raw.max_retries {
        target.max_retries = Some(val);
    }
    if let Some(val) = raw.max_concurrent_requests {
        target.max_concurrent_requests = Some(val);
    }
    if let Some(val) = raw.max_queued_requests {
        target.max_queued_requests = Some(val);
    }
    Ok(())
}

fn parse_api_key_value(raw: &str, provider: &str) -> Result<RawCredential, ConfigReloadError> {
    if let Some(var_name) = raw.strip_prefix("env:") {
        if var_name.trim().is_empty() {
            return Err(reload_err(
                format!("providers.{provider}.api_key"),
                "env: reference must include an environment variable name",
            ));
        }
        return Ok(RawCredential::Env(var_name.to_owned()));
    }
    Ok(RawCredential::Inline(raw.to_owned()))
}

fn merge_profile(
    target: &mut MergedProfile,
    raw: RawProfileConfig,
    origin_dir: Option<&Path>,
    is_project: bool,
) {
    if let Some(filter) = raw.tool_allowlist.as_ref() {
        target.tool_allowlist = filter.0.clone();
    }
    if let Some(mode) = raw.policy_mode {
        target.policy_mode = mode.0;
    }
    merge_profile_non_security(target, raw, origin_dir, is_project);
}

pub(crate) fn merge_profile_non_security(
    target: &mut MergedProfile,
    raw: RawProfileConfig,
    origin_dir: Option<&Path>,
    is_project: bool,
) {
    if let Some(prompt) = raw.system_prompt {
        target.system_prompt = Some(prompt);
    }
    if let Some(file) = raw.system_prompt_file {
        target.system_prompt_file = Some(PromptFileOrigin {
            path: file,
            base_dir: origin_dir.map(Path::to_path_buf),
            is_project,
        });
    }
    if let Some(model_id) = raw.model_id {
        target.model_id = Some(model_id);
    }
    if let Some(max_steps) = raw.max_steps {
        target.max_steps = max_steps;
    }
    if let Some(opts) = raw.model_options {
        merge_model_options(&mut target.model_options, opts);
    }
}

fn merge_model_options(target: &mut ModelOptions, raw: RawModelOptions) {
    if let Some(temp) = raw.temperature {
        target.temperature = Some(temp);
    }
    if let Some(max_tokens) = raw.max_tokens {
        target.max_tokens = Some(max_tokens);
    }
    if let Some(top_p) = raw.top_p {
        target.top_p = Some(top_p);
    }
    if let Some(stops) = raw.stop_sequences {
        target.stop_sequences = stops;
    }
    if let Some(effort) = raw.thinking_effort {
        target.thinking_effort = Some(effort);
    }
}

fn merge_global_policy(target: &mut MergedPolicy, raw: RawPolicyConfig) {
    if let Some(allow) = raw.allow {
        target.allow = allow;
    }
    if let Some(deny) = raw.deny {
        target.deny = deny;
    }
    if let Some(paths) = raw.protected_paths {
        target.protected_paths = paths;
    }
}

pub(crate) fn reload_err(
    location: impl Into<String>,
    message: impl Into<String>,
) -> ConfigReloadError {
    ConfigReloadError {
        location: location.into(),
        message: message.into(),
    }
}
