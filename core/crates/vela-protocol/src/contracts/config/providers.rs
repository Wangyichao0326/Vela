//! Provider, profile, policy, context, and reload configuration snapshots and queries.

use std::collections::HashMap;
use std::path::PathBuf;

use thiserror::Error;

use crate::core::envelope::Command;
use crate::core::error::SystemError;
use crate::core::id::{ProfileId, SecretString};
use crate::domain::execution::PolicyMode;
use crate::domain::model::{ProfileSnapshot, ThinkingEffort};

use super::auth::OAuthBinding;
use super::protocol::{ModelSpec, ProviderProtocols};

/// Runtime configuration for a single LLM provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    /// Permitted wire formats and local routing defaults.
    pub protocols: ProviderProtocols,
    /// Base endpoint URL.
    pub base_url: String,
    /// Resolved API key credential (redacted in `Debug` output).
    pub api_key: Option<SecretString>,
    /// Optional dynamic OAuth account binding resolved via `vela-config`.
    pub oauth: Option<OAuthBinding>,
    /// Configured model specifications.
    pub models: Vec<ModelSpec>,
    /// Request timeout in seconds.
    pub timeout_secs: u64,
    /// Maximum transient retry attempts.
    pub max_retries: u32,
    /// Maximum concurrent in-flight requests allowed for this provider.
    pub max_concurrent_requests: Option<u32>,
    /// Maximum bounded request queue capacity for this provider.
    pub max_queued_requests: Option<u32>,
}

/// Global search selection. Only the tool path sends queries to a separate model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebSearchConfig {
    /// Preserve the current provider's native search behavior.
    Hosted,
    /// Disable both native search and the built-in function.
    Off,
    /// Expose one local function backed by the selected route, or by the calling session's model when omitted.
    Tool {
        /// Fully qualified `model:provider` route. When `None`, uses the active session's model if eligible.
        #[serde(default)]
        model: Option<String>,
        /// Total budget including retries and native continuations.
        #[serde(default = "default_search_timeout_ms")]
        timeout_ms: u64,
    },
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self::Tool {
            model: None,
            timeout_ms: default_search_timeout_ms(),
        }
    }
}

const fn default_search_timeout_ms() -> u64 {
    60_000
}

/// Snapshot of all configured providers at a specific configuration revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSnapshot {
    /// Search mode and backend, refreshed with provider configuration.
    pub web_search: WebSearchConfig,
    /// Monotonic configuration revision.
    pub revision: u64,
    /// Map from provider name to provider configuration.
    pub providers: HashMap<String, ProviderConfig>,
}

/// Non-sensitive summary of a registered profile for UI/CLI listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSummary {
    /// Profile identifier.
    pub profile_id: ProfileId,
    /// Configured model identifier.
    pub model_id: String,
    /// Effective policy mode.
    pub policy_mode: PolicyMode,
    /// Reasoning effort sent to the model by this profile.
    pub thinking_effort: Option<ThinkingEffort>,
    /// Whether this profile is the configured default profile.
    pub is_default: bool,
}

/// Configuration sections tracked for targeted reload notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigSection {
    /// Core runtime settings (`default_profile`, timeouts, concurrency limits).
    Core,
    /// LLM provider definitions and credentials.
    Providers,
    /// Agent profiles.
    Profiles,
    /// Static policy allow/deny rules and workspace boundaries.
    Policy,
    /// Context budget and compaction watermarks.
    Context,
    /// Gateway transports and limits.
    Gateway,
    /// External extension and MCP declarations.
    Extensions,
    /// Hybrid multi-model delegation routing (`brain` / `eye` / `hand`).
    Hybrid,
}

/// Reply returned when a hot reload succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigReloadReply {
    /// New active configuration revision.
    pub revision: u64,
    /// Sections whose effective configuration changed.
    pub changed_sections: Vec<ConfigSection>,
}

/// Failure returned when `ConfigReload` rejects invalid or unsafe configuration.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("config reload failed at {location}: {message}")]
pub struct ConfigReloadError {
    /// Configuration file or field path associated with the failure.
    pub location: String,
    /// Human-readable validation or IO error message.
    pub message: String,
}

/// Static policy rule configuration snapshot consumed by `Policy`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PolicyStaticConfig {
    /// Active configuration revision.
    pub revision: u64,
    /// Static allow rule patterns.
    pub allow: Vec<String>,
    /// Static deny rule patterns.
    pub deny: Vec<String>,
    /// Extra protected path prefixes always denied.
    pub protected_paths: Vec<PathBuf>,
}

/// User-approved additional roots for the skill index.
pub struct ConfigGetSkillDirs;

impl Command for ConfigGetSkillDirs {
    type Reply = Vec<PathBuf>;
}

/// Context budget and progressive-disclosure configuration consumed by `Context`.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextConfig {
    /// Active configuration revision.
    pub revision: u64,
    /// Window utilization ratio triggering batch observation masking (default `0.65`).
    pub mask_watermark_ratio: f32,
    /// Window utilization ratio triggering fallback LLM compaction (default `0.82`).
    pub compact_watermark_ratio: f32,
    /// Number of recent steps protected from masking.
    pub protected_recent_steps_mask: usize,
    /// Number of recent steps preserved verbatim after compaction.
    pub protected_recent_steps_compact: usize,
    /// Maximum cached sessions in `SessionHistoryCache`.
    pub max_cached_sessions: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            revision: 0,
            mask_watermark_ratio: 0.65,
            compact_watermark_ratio: 0.82,
            protected_recent_steps_mask: 4,
            protected_recent_steps_compact: 4,
            max_cached_sessions: 32,
        }
    }
}

/// Resolves and returns a frozen [`ProfileSnapshot`] for a run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigGetProfile {
    /// Explicit profile identifier, or `None` to resolve `core.default_profile`.
    pub profile_id: Option<ProfileId>,
}

impl Command for ConfigGetProfile {
    type Reply = Result<ProfileSnapshot, SystemError>;
}

/// Retrieves the active provider configurations including resolved credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigGetProviders;

impl Command for ConfigGetProviders {
    type Reply = Result<ProviderSnapshot, SystemError>;
}

/// Resolved internal route and saved reasoning preference for a hybrid delegation role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridRoleRoute {
    /// Internal model route (`"model:provider"`).
    pub model_id: String,
    /// Reasoning effort preference inherited from the target model's saved settings.
    pub thinking_effort: Option<ThinkingEffort>,
}

impl HybridRoleRoute {
    /// Returns the user-facing `"provider/model"` form of [`Self::model_id`].
    #[must_use]
    pub fn display_route(&self) -> String {
        match self.model_id.rsplit_once(':') {
            Some((model, provider)) => format!("{provider}/{model}"),
            None => self.model_id.clone(),
        }
    }
}

/// Active hybrid multi-model routing snapshot.
///
/// Hybrid mode activates implicitly whenever `eye` or `hand` is configured (no separate toggle).
/// When `eye` is omitted while `hand` is set, `eye` reuses `hand`'s model under a read-only shell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HybridSnapshot {
    /// Active configuration revision.
    pub revision: u64,
    /// Optional explicit `[hybrid].brain` route (`"model:provider"`).
    pub brain: Option<HybridRoleRoute>,
    /// Effective read-only research model (`delegate_eye` / `delegate_task`).
    pub eye: Option<HybridRoleRoute>,
    /// Configured writable execution model (`delegate_hand`).
    pub hand: Option<HybridRoleRoute>,
    /// `true` when `eye` was implicitly populated from `hand`.
    pub eye_reuses_hand: bool,
}

impl HybridSnapshot {
    /// Returns `true` when hybrid delegation is active (either `eye` or `hand` is configured).
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.eye.is_some() || self.hand.is_some()
    }

    /// Returns `true` when `delegate_hand` is available.
    #[must_use]
    pub const fn has_hand(&self) -> bool {
        self.hand.is_some()
    }
}

/// Retrieves the latest resolved hybrid delegation routing snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigGetHybrid;

impl Command for ConfigGetHybrid {
    type Reply = Result<HybridSnapshot, SystemError>;
}

/// Lists all available profile summaries without sensitive credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigListProfiles;

impl Command for ConfigListProfiles {
    type Reply = Result<Vec<ProfileSummary>, SystemError>;
}
