//! Immutable configuration state and orthogonal sub-config definitions.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use vela_protocol::contracts::config::{
    ConfigSection, ConfiguredModels, ContextConfig, GlobalPolicyMode, HybridSnapshot,
    HybridSummary, ModelPresets, ModelSpec, PolicyStaticConfig, ProfileSummary, ProviderConfig,
    ProviderSnapshot, ProviderSummary,
};
use vela_protocol::contracts::model::ModelDescriptor;
use vela_protocol::{
    ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, SystemError, ToolFilter,
};

use crate::diagnostics::{ConfigDiagnostic, ProviderCredentialStatus, build_redacted_diagnostic};

/// Default profile identifier used when callers omit an explicit profile.
pub const DEFAULT_PROFILE_ID: &str = "default";
/// Default maximum concurrent sub-agents per step.
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: u32 = 4;
/// Default global active run limit.
pub const DEFAULT_MAX_ACTIVE_RUNS: u32 = 32;
/// Default maximum steps per run for the built-in default profile.
pub const DEFAULT_MAX_STEPS: u32 = 256;
/// Default provider request timeout in seconds.
pub const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 120;
/// Default provider transient retry count.
pub const DEFAULT_PROVIDER_MAX_RETRIES: u32 = 2;
/// Default bounded provider request queue capacity.
pub const DEFAULT_PROVIDER_MAX_QUEUED: u32 = 64;
/// Default gateway WebSocket bind address (loopback only).
pub const DEFAULT_WS_BIND_ADDR: &str = "127.0.0.1:0";
/// Default maximum WebSocket frame size in bytes (4 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Default per-connection outbound queue capacity in `Gateway`.
pub const DEFAULT_CONNECTION_QUEUE_CAPACITY: usize = 256;
/// Default external/extension tool execution budget in milliseconds.
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 30_000;
/// Absolute backstop ceiling for external/extension tool execution (2h).
pub const DEFAULT_MAX_TOOL_TIMEOUT_MS: u64 = 7_200_000;

/// Core runtime parameters consumed by `Orchestrator` and process initialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreConfig {
    /// Fallback profile resolved when `ConfigGetProfile.profile_id` is `None`.
    pub default_profile: ProfileId,
    /// User-global policy choice for new runs without an explicit mode.
    pub policy_mode: Option<PolicyMode>,
    /// Optional base profile for single-level read-only sub-agents.
    pub subagent_profile: Option<ProfileId>,
    /// Maximum concurrent sub-agents active within a single step.
    pub max_concurrent_subagents_per_step: u32,
    /// Global limit on concurrently active runs across all sessions.
    pub max_active_runs: u32,
    /// Minimum tracing log level filter.
    pub log_level: String,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            default_profile: default_profile_id(),
            policy_mode: None,
            subagent_profile: None,
            max_concurrent_subagents_per_step: DEFAULT_MAX_CONCURRENT_SUBAGENTS,
            max_active_runs: DEFAULT_MAX_ACTIVE_RUNS,
            log_level: "info".to_owned(),
        }
    }
}

/// Validated agent profile definition held inside [`ConfigState`].
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileConfig {
    /// Pre-resolved system prompt text (combined from `system_prompt_file` and `system_prompt`).
    pub system_prompt: String,
    /// Resolved source path when `system_prompt_file` was configured.
    pub system_prompt_file: Option<PathBuf>,
    /// Target model identifier (`"model"` or `"model:provider"`).
    pub model_id: String,
    /// Effective tool allowlist/denylist filter.
    pub tool_allowlist: ToolFilter,
    /// Effective permission policy mode.
    pub policy_mode: PolicyMode,
    /// Maximum allowed model inference steps per run.
    pub max_steps: u32,
    /// Model sampling and reasoning options.
    pub model_options: ModelOptions,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            system_prompt_file: None,
            model_id: DEFAULT_PROFILE_ID.to_owned(),
            tool_allowlist: ToolFilter::All,
            policy_mode: PolicyMode::default(),
            max_steps: DEFAULT_MAX_STEPS,
            model_options: ModelOptions::default(),
        }
    }
}

/// Storage backend selection for the `Session` module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SessionBackend {
    /// Durable `SQLite` WAL persistence backend.
    #[default]
    Sqlite,
    /// Volatile in-memory backend for tests and ephemeral sessions.
    InMemory,
}

/// `SQLite` synchronous durability setting for `Session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SqliteSynchronous {
    /// `PRAGMA synchronous = NORMAL` (balanced WAL performance and safety).
    #[default]
    Normal,
    /// `PRAGMA synchronous = FULL` (maximum power-loss durability).
    Full,
}

/// Session persistence configuration consumed by `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    /// Active persistence backend.
    pub backend: SessionBackend,
    /// Optional base directory for persisted session databases.
    pub data_dir: Option<PathBuf>,
    /// `SQLite` durability mode.
    pub sqlite_synchronous: SqliteSynchronous,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            backend: SessionBackend::Sqlite,
            data_dir: None,
            sqlite_synchronous: SqliteSynchronous::Normal,
        }
    }
}

/// Edge transport configuration consumed by `Gateway`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Loopback bind address for `LocalWebSocketTransport`.
    pub ws_bind_addr: String,
    /// Maximum incoming WebSocket frame size in bytes.
    pub max_frame_bytes: usize,
    /// Bounded outbound frame queue capacity per external connection.
    pub connection_queue_capacity: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            ws_bind_addr: DEFAULT_WS_BIND_ADDR.to_owned(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            connection_queue_capacity: DEFAULT_CONNECTION_QUEUE_CAPACITY,
        }
    }
}

pub use vela_protocol::contracts::mcp::McpServerConfig;

/// Static extension and MCP configuration consumed by `Tool` and plugin bridges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionsConfig {
    /// Additional user-approved absolute skill roots in priority order.
    pub skill_dirs: Vec<PathBuf>,
    /// Default timeout in milliseconds for external/extension tools.
    pub default_tool_timeout_ms: u64,
    /// Hard maximum timeout ceiling in milliseconds.
    pub max_tool_timeout_ms: u64,
    /// Named MCP server declarations.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl Default for ExtensionsConfig {
    fn default() -> Self {
        Self {
            default_tool_timeout_ms: DEFAULT_TOOL_TIMEOUT_MS,
            max_tool_timeout_ms: DEFAULT_MAX_TOOL_TIMEOUT_MS,
            skill_dirs: Vec::new(),
            mcp_servers: BTreeMap::new(),
        }
    }
}

/// User overrides stay separate from defaults fetched after startup.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PresetBinding {
    pub id: String,
    pub route: crate::pipeline::merge::ProviderRoute,
    pub efforts: BTreeMap<String, crate::pipeline::raw::RawEffortPreference>,
}

/// Immutable, fully validated configuration snapshot owned by `Config`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigState {
    /// Monotonically increasing revision of the effective runtime configuration.
    pub revision: u64,
    /// Core runtime settings.
    pub core: CoreConfig,
    /// Resolved hybrid multi-model delegation routing (`brain` / `eye` / `hand`).
    pub hybrid: HybridSnapshot,
    /// Global search routing, never controlled by a workspace.
    pub web_search: vela_protocol::contracts::config::WebSearchConfig,
    /// Provider configurations keyed by provider name (includes `SecretString` credentials).
    pub providers: HashMap<String, ProviderConfig>,
    /// Registered agent profiles keyed by [`ProfileId`].
    pub profiles: HashMap<ProfileId, ProfileConfig>,
    /// Static policy rules and protected paths.
    pub policy: PolicyStaticConfig,
    /// Context budget and compaction watermark configuration.
    pub context: ContextConfig,
    /// Session storage backend configuration.
    pub session: SessionConfig,
    /// Gateway transport settings.
    pub gateway: GatewayConfig,
    /// Extension and MCP server declarations.
    pub extensions: ExtensionsConfig,
    pub(crate) credential_statuses: BTreeMap<String, ProviderCredentialStatus>,
    pub(crate) catalog: std::sync::Arc<ModelPresets>,
    pub(crate) preset_bindings: BTreeMap<String, PresetBinding>,
    pub(crate) builtin_default: bool,
    pub(crate) model_settings: crate::pipeline::models::ModelSettings,
}

impl Default for ConfigState {
    fn default() -> Self {
        let mut profiles = HashMap::new();
        profiles.insert(default_profile_id(), ProfileConfig::default());
        Self {
            revision: 1,
            core: CoreConfig::default(),
            hybrid: HybridSnapshot {
                revision: 1,
                ..HybridSnapshot::default()
            },
            web_search: vela_protocol::contracts::config::WebSearchConfig::default(),
            providers: HashMap::new(),
            profiles,
            policy: PolicyStaticConfig {
                revision: 1,
                ..PolicyStaticConfig::default()
            },
            context: ContextConfig {
                revision: 1,
                ..ContextConfig::default()
            },
            session: SessionConfig::default(),
            gateway: GatewayConfig::default(),
            extensions: ExtensionsConfig::default(),
            credential_statuses: BTreeMap::new(),
            catalog: std::sync::Arc::default(),
            preset_bindings: BTreeMap::new(),
            builtin_default: true,
            model_settings: crate::pipeline::models::ModelSettings::default(),
        }
    }
}

impl ConfigState {
    /// Sets the active revision consistently across `self`, `policy`, `context`, and `hybrid`.
    pub fn set_revision(&mut self, revision: u64) {
        self.revision = revision;
        self.policy.revision = revision;
        self.context.revision = revision;
        self.hybrid.revision = revision;
    }

    /// Resolves `profile_id` (falling back to `core.default_profile` only when `None`) into a
    /// frozen [`ProfileSnapshot`].
    ///
    /// # Errors
    ///
    /// Returns [`SystemError::ProfileNotFound`] if the requested or default profile is missing.
    pub fn resolve_profile(
        &self,
        profile_id: Option<&ProfileId>,
    ) -> Result<ProfileSnapshot, SystemError> {
        let resolved_id = profile_id.unwrap_or(&self.core.default_profile);
        let profile = self
            .profiles
            .get(resolved_id)
            .ok_or_else(|| SystemError::ProfileNotFound(resolved_id.clone()))?;

        Ok(ProfileSnapshot {
            profile_id: resolved_id.clone(),
            config_revision: self.revision,
            system_prompt: profile.system_prompt.clone(),
            model_id: profile.model_id.clone(),
            tool_allowlist: profile.tool_allowlist.clone(),
            policy_mode: profile.policy_mode,
            max_steps: profile.max_steps,
            model_options: profile.model_options.clone(),
        })
    }

    /// Builds a [`ProviderSnapshot`] containing real `SecretString` credentials for `Model`.
    #[must_use]
    pub fn provider_snapshot(&self) -> ProviderSnapshot {
        ProviderSnapshot {
            revision: self.revision,
            providers: self.providers.clone(),
            web_search: self.web_search.clone(),
        }
    }

    /// Returns sorted non-sensitive profile summaries for UI/CLI listing.
    #[must_use]
    pub fn list_profile_summaries(&self) -> Vec<ProfileSummary> {
        let mut summaries: Vec<ProfileSummary> = self
            .profiles
            .iter()
            .map(|(id, cfg)| ProfileSummary {
                profile_id: id.clone(),
                model_id: cfg.model_id.clone(),
                policy_mode: cfg.policy_mode,
                thinking_effort: cfg.model_options.thinking_effort,
                is_default: id == &self.core.default_profile,
            })
            .collect();
        summaries.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        summaries
    }

    pub(crate) fn templates(&self, provider: &str) -> &[ModelSpec] {
        let Some(binding) = self.preset_bindings.get(provider) else {
            return &[];
        };
        self.catalog
            .providers
            .iter()
            .find(|p| {
                p.available
                    && p.id == binding.id
                    && p.protocols == self.providers[provider].protocols
            })
            .map_or(&[], |p| p.models.as_slice())
    }

    pub(crate) fn configured_models(
        &self,
        presets: std::sync::Arc<vela_protocol::contracts::config::ModelPresets>,
        sync_status: vela_protocol::contracts::config::PresetSyncStatus,
    ) -> ConfiguredModels {
        let mut entries: Vec<_> = self.providers.iter().collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        let models = entries
            .iter()
            .flat_map(|&(name, provider)| {
                provider.models.iter().map(move |model| ModelDescriptor {
                    provider: name.clone(),
                    model_id: model.id.clone(),
                    display_name: model.display_name.clone(),
                    capabilities: model.capabilities.clone(),
                })
            })
            .collect();
        ConfiguredModels {
            presets,
            sync_status,
            revision: self.revision,
            policy_mode: self.core.policy_mode,
            hybrid: self.hybrid_summary(),
            providers: entries
                .into_iter()
                .map(|(name, provider)| {
                    let binding = self.preset_bindings.get(name);
                    let protocols = &provider.protocols;
                    let template_protocols = self
                        .templates(name)
                        .iter()
                        .filter(|m| m.protocol != protocols.model_defaults(&m.id, None, None).0)
                        .map(|m| (m.id.clone(), m.protocol))
                        .collect();
                    let summary = ProviderSummary {
                        preset_id: binding.map(|b| b.id.clone()),
                        protocols: protocols.clone(),
                        template_protocols,
                    };
                    (name.clone(), summary)
                })
                .collect(),
            profiles: self.list_profile_summaries(),
            models,
        }
    }

    pub(crate) const fn global_policy_mode(&self) -> GlobalPolicyMode {
        GlobalPolicyMode {
            revision: self.revision,
            policy_mode: self.core.policy_mode,
        }
    }

    /// Builds a display-formatted (`provider/model`) summary of hybrid delegation roles.
    #[must_use]
    pub fn hybrid_summary(&self) -> HybridSummary {
        let fmt = |route: &Option<vela_protocol::contracts::config::HybridRoleRoute>| {
            route
                .as_ref()
                .map(vela_protocol::contracts::config::HybridRoleRoute::display_route)
        };
        HybridSummary {
            brain: fmt(&self.hybrid.brain),
            eye: fmt(&self.hybrid.eye),
            hand: fmt(&self.hybrid.hand),
            eye_reuses_hand: self.hybrid.eye_reuses_hand,
        }
    }

    /// Returns a credential-redacted diagnostic view safe for logging and external filesystem.
    #[must_use]
    pub fn redacted_diagnostic(&self) -> ConfigDiagnostic {
        build_redacted_diagnostic(self)
    }

    /// Computes which [`ConfigSection`]s differ between `self` and `other`, ignoring revision counters.
    #[must_use]
    pub fn diff_sections(&self, other: &Self) -> Vec<ConfigSection> {
        let mut changed = Vec::new();
        if self.core != other.core {
            changed.push(ConfigSection::Core);
        }
        if self.web_search != other.web_search
            || self.providers != other.providers
            || self.preset_bindings != other.preset_bindings
        {
            changed.push(ConfigSection::Providers);
        }
        if self.profiles != other.profiles || self.builtin_default != other.builtin_default {
            changed.push(ConfigSection::Profiles);
        }
        if !policy_content_eq(&self.policy, &other.policy) {
            changed.push(ConfigSection::Policy);
        }
        if !context_content_eq(&self.context, &other.context) {
            changed.push(ConfigSection::Context);
        }
        if self.gateway != other.gateway {
            changed.push(ConfigSection::Gateway);
        }
        if self.extensions != other.extensions {
            changed.push(ConfigSection::Extensions);
        }
        if !hybrid_content_eq(&self.hybrid, &other.hybrid) {
            changed.push(ConfigSection::Hybrid);
        }
        changed
    }

    /// Returns `true` when runtime configuration changed. Picker settings are versioned separately.
    #[must_use]
    pub fn has_effective_changes(&self, other: &Self) -> bool {
        !self.diff_sections(other).is_empty() || self.session != other.session
    }
}

fn policy_content_eq(lhs: &PolicyStaticConfig, rhs: &PolicyStaticConfig) -> bool {
    lhs.allow == rhs.allow && lhs.deny == rhs.deny && lhs.protected_paths == rhs.protected_paths
}

fn context_content_eq(lhs: &ContextConfig, rhs: &ContextConfig) -> bool {
    lhs.mask_watermark_ratio == rhs.mask_watermark_ratio
        && lhs.compact_watermark_ratio == rhs.compact_watermark_ratio
        && lhs.protected_recent_steps_mask == rhs.protected_recent_steps_mask
        && lhs.protected_recent_steps_compact == rhs.protected_recent_steps_compact
        && lhs.max_cached_sessions == rhs.max_cached_sessions
}

fn hybrid_content_eq(lhs: &HybridSnapshot, rhs: &HybridSnapshot) -> bool {
    lhs.brain == rhs.brain
        && lhs.eye == rhs.eye
        && lhs.hand == rhs.hand
        && lhs.eye_reuses_hand == rhs.eye_reuses_hand
}

pub(crate) fn default_profile_id() -> ProfileId {
    ProfileId::default()
}
