//! Capability micro-contract for the `Config` module.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::{sync::Arc, time::SystemTime};

use thiserror::Error;

use crate::contracts::model::ModelDescriptor;
use crate::core::envelope::{Command, Event};
use crate::core::error::SystemError;
use crate::core::id::{ProfileId, SecretString};
use crate::domain::execution::PolicyMode;
use crate::domain::model::{ModelCapabilities, ProfileSnapshot, ThinkingEffort, ThinkingMode};

/// Wire format used by an individual model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    /// Chat Completions API.
    ChatCompletions,
    /// Responses API.
    Responses,
    /// Anthropic Messages API.
    Messages,
    /// Gemini `GenerateContent` API.
    GenerateContent,
}

/// Provider-specific differences within a wire protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolDialect {
    /// Use the unmodified protocol.
    #[default]
    Standard,
    /// `DeepSeek` extensions for Chat Completions and Responses.
    #[serde(rename = "deepseek")]
    DeepSeek,
}

/// A provider-local protocol choice for models with a common ID prefix.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRule {
    /// Case-sensitive prefix of the full wire model ID.
    pub id_prefix: String,
    /// Protocol selected when no model-specific protocol is set.
    pub protocol: ModelProtocol,
    /// Optional reasoning encoding for a model family.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_mode: Option<ThinkingMode>,
}

/// Local routing policy shared by the picker and provider instances.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProviderProtocols {
    /// Protocol used when no declaration or prefix matches.
    pub default_protocol: ModelProtocol,
    /// Permitted protocols, including the default.
    pub supported_protocols: Vec<ModelProtocol>,
    /// Encoding behavior shared by the provider's protocols.
    pub dialect: ProtocolDialect,
    /// Reasoning encoding for the default protocol unless a model rule overrides it.
    pub default_thinking_mode: ThinkingMode,
    /// Longest matching prefix wins.
    pub model_rules: Vec<ModelRule>,
}

impl ProviderProtocols {
    /// A provider using one standard wire format.
    #[must_use]
    pub fn single(protocol: ModelProtocol) -> Self {
        Self {
            default_protocol: protocol,
            supported_protocols: vec![protocol],
            dialect: ProtocolDialect::Standard,
            default_thinking_mode: ThinkingMode::Default,
            model_rules: Vec::new(),
        }
    }

    /// Tiers the selected encoder can represent distinctly.
    #[must_use]
    pub const fn supported_efforts(&self, protocol: ModelProtocol) -> &'static [ThinkingEffort] {
        use ThinkingEffort::{High, Low, Max, Medium, Minimal, Off};
        if matches!(self.dialect, ProtocolDialect::DeepSeek) {
            return &[Off, Low, High, Max];
        }
        match protocol {
            ModelProtocol::ChatCompletions
            | ModelProtocol::Responses
            | ModelProtocol::GenerateContent => &[Off, Minimal, Low, Medium, High, Max],
            ModelProtocol::Messages => &[Off, Low, Medium, High, Max],
        }
    }

    /// Resolve the wire format and family defaults before model capability overrides.
    #[must_use]
    pub fn model_defaults(
        &self,
        id: &str,
        explicit: Option<ModelProtocol>,
        template: Option<ModelProtocol>,
    ) -> (ModelProtocol, ThinkingMode) {
        let rule = self
            .model_rules
            .iter()
            .filter(|rule| id.starts_with(&rule.id_prefix))
            .max_by_key(|rule| rule.id_prefix.len());
        let protocol = explicit
            .or(template)
            .or_else(|| rule.map(|r| r.protocol))
            .unwrap_or(self.default_protocol);
        let mode = rule
            .filter(|r| r.protocol == protocol)
            .and_then(|r| r.thinking_mode)
            .unwrap_or(if protocol == self.default_protocol {
                self.default_thinking_mode
            } else {
                ThinkingMode::Default
            });
        (protocol, mode)
    }
}

/// Specification and capabilities of a configured model under a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    /// Canonical model identifier (e.g., `"claude-sonnet-4-5"`).
    pub id: String,
    /// Optional human-friendly display name.
    pub display_name: Option<String>,
    /// Resolved wire protocol, independent of optional tools.
    pub protocol: ModelProtocol,
    /// Declared model capabilities.
    pub capabilities: ModelCapabilities,
}

/// Supported third-party account authorization schemes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OAuthScheme {
    /// `OpenAI` "Sign in with `ChatGPT`" dynamic PKCE OAuth (`chatgpt.tokens.use.direct`).
    OpenAiChatGpt,
    /// `xAI` Grok OAuth Device Flow (`SuperGrok` / `X Premium+`).
    Xai,
    /// `Kimi` Code (China) OAuth Device Flow (`auth.kimi.com` / `api.kimi.com/coding/v1`).
    KimiCodeCn,
    /// `Kimi` Code (Global) OAuth Device Flow (`auth.kimi.ai` / `api.kimi.ai/coding/v1`).
    KimiCodeGlobal,
    /// `GitHub` Copilot OAuth Device Flow with two-stage token exchange.
    GitHubCopilot,
}

/// Approved `OpenAI` OAuth API base URL.
pub const OPENAI_OAUTH_BASE_URL: &str = "https://api.openai.com/v1";
/// Approved `OpenRouter` API base URL for newly provisioned keys.
pub const OPENROUTER_API_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Approved `xAI` OAuth API base URL.
pub const XAI_OAUTH_BASE_URL: &str = "https://api.x.ai/v1";
/// Approved `Kimi` Code (China) OAuth API base URL.
pub const KIMI_CODE_CN_BASE_URL: &str = "https://api.kimi.com/coding/v1";
/// Approved `Kimi` Code (Global) OAuth API base URL.
pub const KIMI_CODE_GLOBAL_BASE_URL: &str = "https://api.kimi.ai/coding/v1";
/// Default `GitHub` Copilot individual `SaaS` API base URL.
pub const GITHUB_COPILOT_BASE_URL: &str = "https://api.individual.githubcopilot.com";

impl OAuthScheme {
    /// All defined OAuth schemes in display order.
    pub const ALL: &'static [Self] = &[
        Self::OpenAiChatGpt,
        Self::Xai,
        Self::KimiCodeCn,
        Self::KimiCodeGlobal,
        Self::GitHubCopilot,
    ];

    /// Stable lowercase identifier used in config files and CLI output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChatGpt => "open_ai_chat_gpt",
            Self::Xai => "xai",
            Self::KimiCodeCn => "kimi_code_cn",
            Self::KimiCodeGlobal => "kimi_code_global",
            Self::GitHubCopilot => "github_copilot",
        }
    }

    /// Whether token refresh and request-time injection are implemented for this scheme.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(
            self,
            Self::OpenAiChatGpt
                | Self::Xai
                | Self::KimiCodeCn
                | Self::KimiCodeGlobal
                | Self::GitHubCopilot
        )
    }
}

/// Checks that a configured provider base URL is an approved credential destination.
#[must_use]
pub fn oauth_base_url_allowed(scheme: OAuthScheme, base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    if !strict_https_url(&url) {
        return false;
    }
    let trimmed = url.path().trim_end_matches('/');
    match scheme {
        OAuthScheme::OpenAiChatGpt => url.host_str() == Some("api.openai.com") && trimmed == "/v1",
        OAuthScheme::Xai => url.host_str() == Some("api.x.ai") && trimmed == "/v1",
        OAuthScheme::KimiCodeCn => {
            url.host_str() == Some("api.kimi.com") && trimmed == "/coding/v1"
        }
        OAuthScheme::KimiCodeGlobal => {
            url.host_str() == Some("api.kimi.ai") && trimmed == "/coding/v1"
        }
        OAuthScheme::GitHubCopilot => {
            copilot_api_host(url.host_str()) && matches!(trimmed, "" | "/v1")
        }
    }
}

/// Checks that a final model request URL is an approved credential destination.
#[must_use]
pub fn oauth_request_url_allowed(scheme: OAuthScheme, request_url: &str) -> bool {
    let Ok(url) = url::Url::parse(request_url.trim()) else {
        return false;
    };
    if !strict_https_url(&url) {
        return false;
    }
    let path = url.path();
    match scheme {
        OAuthScheme::OpenAiChatGpt => {
            url.host_str() == Some("api.openai.com") && path_in_prefix(path, "/v1")
        }
        OAuthScheme::Xai => url.host_str() == Some("api.x.ai") && path_in_prefix(path, "/v1"),
        OAuthScheme::KimiCodeCn => {
            url.host_str() == Some("api.kimi.com") && path_in_prefix(path, "/coding/v1")
        }
        OAuthScheme::KimiCodeGlobal => {
            url.host_str() == Some("api.kimi.ai") && path_in_prefix(path, "/coding/v1")
        }
        OAuthScheme::GitHubCopilot => copilot_api_host(url.host_str()) && path.starts_with('/'),
    }
}

fn path_in_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn strict_https_url(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn copilot_api_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    if host == "api.githubcopilot.com" {
        return true;
    }
    host.strip_suffix(".githubcopilot.com").is_some_and(|sub| {
        !sub.is_empty() && !sub.starts_with('.') && !sub.ends_with('.') && !sub.contains("..")
    })
}

/// Dynamic OAuth reference stored on a provider instead of a static API key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthBinding {
    /// OAuth provider protocol and token endpoint family.
    pub scheme: OAuthScheme,
    /// Logical account slot key inside `auth.toml`.
    #[serde(default = "default_oauth_account")]
    pub account: String,
}

fn default_oauth_account() -> String {
    "default".to_owned()
}

/// Non-sensitive summary of a stored OAuth account for CLI/TUI display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAccountSummary {
    /// OAuth scheme.
    pub scheme: OAuthScheme,
    /// Account slot identifier.
    pub account: String,
    /// Optional display label (e.g. email or account handle), never a secret.
    pub label: Option<String>,
    /// Token expiration timestamp (Unix epoch seconds), if known.
    pub expires_at_secs: Option<u64>,
    /// Granted scope names relevant to plan usage verification.
    pub scopes: Vec<String>,
    /// Whether a refresh token is persisted.
    pub has_refresh_token: bool,
}

/// Resolved short-lived bearer token and optional routing/header metadata from `vela-config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBearerToken {
    /// Bearer access token (redacted in `Debug`).
    pub token: SecretString,
    /// Optional Unix epoch seconds when the access token expires.
    pub expires_at_secs: Option<u64>,
    /// Optional dynamic API base URL returned during token exchange (e.g., `GitHub` Copilot).
    pub base_url: Option<String>,
    /// Additional non-authorization HTTP headers required by the provider scheme.
    pub extra_headers: Vec<(String, String)>,
}

impl ResolvedBearerToken {
    /// Constructs a plain bearer token with no endpoint override or extra headers.
    #[must_use]
    pub const fn bearer(token: SecretString, expires_at_secs: Option<u64>) -> Self {
        Self {
            token,
            expires_at_secs,
            base_url: None,
            extra_headers: Vec::new(),
        }
    }
}

/// Resolves (and refreshes if needed) an OAuth bearer token for a configured provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthResolveToken {
    /// OAuth scheme.
    pub scheme: OAuthScheme,
    /// Account slot inside `auth.toml`.
    pub account: String,
    /// When `true`, forces refresh if the stored token still matches `rejected_fingerprint`.
    pub force_refresh: bool,
    /// Optional SHA-256 hex digest of a token that just failed with HTTP 401.
    pub rejected_fingerprint: Option<String>,
}

impl Command for AuthResolveToken {
    type Reply = Result<ResolvedBearerToken, SystemError>;
}

/// Lists non-sensitive summaries of persisted OAuth accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthListAccounts;

impl Command for AuthListAccounts {
    type Reply = Result<Vec<AuthAccountSummary>, SystemError>;
}

/// Removes persisted credentials for an OAuth account slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthLogout {
    /// OAuth scheme.
    pub scheme: OAuthScheme,
    /// Account slot inside `auth.toml`.
    pub account: String,
}

impl Command for AuthLogout {
    type Reply = Result<(), SystemError>;
}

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
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebSearchConfig {
    /// Preserve the current provider's native search behavior.
    #[default]
    Hosted,
    /// Disable both native search and the built-in function.
    Off,
    /// Expose one local function backed by the selected route.
    Tool {
        /// Fully qualified model:provider route.
        model: String,
        /// Total budget including retries and native continuations.
        #[serde(default = "default_search_timeout_ms")]
        timeout_ms: u64,
    },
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

/// Backwards compatible import of skill summaries.
pub use super::skill::SkillSummary;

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

/// Lists all available profile summaries without sensitive credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigListProfiles;

impl Command for ConfigListProfiles {
    type Reply = Result<Vec<ProfileSummary>, SystemError>;
}

/// One provider template and its curated model list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Stable preset identifier.
    pub id: String,
    /// Label used in the provider picker.
    pub name: String,
    /// Whether the preset's protocol requirements are implemented.
    pub available: bool,
    /// Local routing defaults for this preset.
    pub protocols: ProviderProtocols,
    /// Default upstream URL.
    pub base_url: String,
    /// Suggested environment variable for the API key.
    pub api_key_env: Option<String>,
    /// Suggested models, in picker order.
    pub models: Vec<ModelSpec>,
}

/// Candidate templates for the model picker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelPresets {
    /// Monotonic version of the directory within this kernel instance.
    pub revision: u64,
    /// Available templates in picker order, without user credentials.
    pub providers: Vec<ProviderPreset>,
    /// Model annotations keyed by preset ID and exact wire model ID.
    pub metadata: BTreeMap<String, BTreeMap<String, PresetModelInfo>>,
}

/// A preset source could not produce a valid snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("model presets: {0}")]
pub struct PresetError(pub String);

/// Highest-priority contributor to a model template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresetSource {
    /// Shipped with Vela.
    #[default]
    Builtin,
    /// Verified provider release from the deployment channel.
    Published,
    /// Validated models.dev data, including cached records.
    Remote,
    /// Local user override or custom model.
    User,
}

/// Metadata for the picker, never persisted as inference configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresetModelInfo {
    /// Last source that contributed fields.
    pub source: PresetSource,
    /// Upstream has marked the model as deprecated.
    pub deprecated: bool,
}

/// Current directory health, including the last successful remote check.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PresetSyncStatus {
    /// Monotonic sequence for status updates, including failed checks.
    pub revision: u64,
    /// Whether a remote check is running.
    pub refreshing: bool,
    /// Enable automatic remote checks.
    pub auto_update: bool,
    /// Last successful HTTP validation, including 304 responses.
    pub checked_at: Option<SystemTime>,
    /// Number of visible providers.
    pub providers: usize,
    /// Number of visible models.
    pub models: usize,
    /// Number of visible models marked deprecated.
    pub deprecated: usize,
    /// Most recent load or synchronization failure.
    pub last_error: Option<PresetError>,
}

/// Explicitly check configured preset sources, even if automatic checks are disabled.
#[derive(Debug, Clone, Copy)]
pub struct ConfigRefreshPresets;
impl Command for ConfigRefreshPresets {
    type Reply = Result<PresetSyncStatus, PresetError>;
}

/// Local provider policy available to the model picker, without credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSummary {
    /// Preset originally selected for this instance.
    pub preset_id: Option<String>,
    /// Effective protocol policy, including user overrides.
    pub protocols: ProviderProtocols,
    /// Exact preset model IDs that override the policy's prefix or default.
    pub template_protocols: BTreeMap<String, ModelProtocol>,
}

impl ProviderSummary {
    /// Preview the same protocol a manually entered model would use after saving.
    #[must_use]
    pub fn protocol_for(&self, id: &str, explicit: Option<ModelProtocol>) -> ModelProtocol {
        self.protocols
            .model_defaults(id, explicit, self.template_protocols.get(id).copied())
            .0
    }
}

/// Credential-free profiles and model routes from one configuration revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredModels {
    /// Templates available for explicit addition.
    pub presets: Arc<ModelPresets>,
    /// Health of the optional remote feed.
    pub sync_status: PresetSyncStatus,
    /// User-global permission mode, when configured.
    pub policy_mode: Option<PolicyMode>,
    /// Configuration revision used for all entries.
    pub revision: u64,
    /// Configured instances by name, including those with no models.
    pub providers: BTreeMap<String, ProviderSummary>,
    /// Available model routes.
    pub models: Vec<ModelDescriptor>,
    /// Configured run profiles.
    pub profiles: Vec<ProfileSummary>,
}

/// Reads the current profiles and configured model routes from Config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigGetModels;

impl Command for ConfigGetModels {
    type Reply = Result<ConfiguredModels, SystemError>;
}

/// Credential choice for a new provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderCredential {
    /// No credential, for example for a local endpoint.
    None,
    /// Environment variable that supplies the credential.
    Environment(String),
    /// Key stored in the user's global configuration.
    Inline(SecretString),
    /// Dynamic OAuth account binding persisted in `auth.toml`.
    OAuth(OAuthBinding),
}

/// Values entered in the custom model form. Other capabilities come from local defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomModel {
    /// Exact upstream ID.
    pub id: String,
    /// Use local template and prefix defaults when omitted.
    pub protocol: Option<ModelProtocol>,
    /// Optional display label.
    pub display_name: Option<String>,
    /// Optional context window override.
    pub context_window: Option<u32>,
    /// Accept images in addition to text.
    pub image_input: bool,
    /// Enable local function calling.
    pub tool_calling: bool,
    /// User-selected reasoning options.
    pub thinking: crate::ThinkingCapability,
}

/// User-global configuration edit submitted by an in-process frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelConfigEdit {
    /// Add a provider instance, optionally associated with a built-in preset.
    AddProvider {
        /// Unique instance name.
        name: String,
        /// Routing policy selected by the provider form.
        protocols: ProviderProtocols,
        /// Upstream endpoint.
        base_url: String,
        /// Credential configuration.
        credential: ProviderCredential,
        /// Source preset ID.
        preset_id: Option<String>,
    },
    /// Add manually entered models to a configured provider.
    AddModels {
        /// Provider instance name.
        provider: String,
        /// Models to add in a single transaction.
        models: Vec<CustomModel>,
    },
    /// Save the selected IDs and their differences from bundled defaults.
    AddPresetModels {
        /// Configured provider instance.
        provider: String,
        /// Exact model IDs in display order.
        ids: Vec<String>,
        /// Reject an edit if the templates changed since selection.
        preset_revision: u64,
    },
    /// Create a profile for an existing model that has no selectable profile.
    EnsureProfile {
        /// Provider instance name.
        provider: String,
        /// Existing model ID.
        model: String,
    },
    /// Persist the selected default model (creating a profile when needed).
    SetDefaultModel {
        /// Provider instance name.
        provider: String,
        /// Existing model ID.
        model: String,
    },
    /// Remove a provider and migrate affected user-global profile references.
    RemoveProvider {
        /// Provider instance name.
        provider: String,
        /// Explicit replacement route `(provider, model ID)`, if needed.
        replacement: Option<(String, String)>,
    },
    /// Set the model-wide effort preference. An absent effort uses upstream defaults.
    SetThinking {
        /// Provider instance name.
        provider: String,
        /// Model ID under that provider.
        model: String,
        /// Explicit effort or upstream default.
        effort: Option<ThinkingEffort>,
        /// Also switch the persisted default model to this model.
        make_default: bool,
    },
}

/// Applies a validated, atomic user-global edit and returns the new configuration snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEditModels {
    /// Revision read by the editor. It remains valid until the configured
    /// providers, profiles or default profile change.
    pub revision: u64,
    /// Requested change.
    pub edit: ModelConfigEdit,
}

impl Command for ConfigEditModels {
    type Reply = Result<ConfiguredModels, ConfigReloadError>;
}

/// Persists the user-global permission mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigSetPolicyMode {
    /// New value of `core.policy_mode`.
    pub policy_mode: PolicyMode,
}

impl Command for ConfigSetPolicyMode {
    type Reply = Result<GlobalPolicyMode, ConfigReloadError>;
}

/// User-global permission mode at a configuration revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalPolicyMode {
    /// Active configuration revision.
    pub revision: u64,
    /// Configured permission mode. An absent value falls back to the run or profile mode.
    pub policy_mode: Option<PolicyMode>,
}

impl Event for GlobalPolicyMode {}

/// Triggers an atomic configuration reload and validation pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigReload;

impl Command for ConfigReload {
    type Reply = Result<ConfigReloadReply, ConfigReloadError>;
}

/// Retrieves the latest static policy rules snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigGetPolicyRules;

impl Command for ConfigGetPolicyRules {
    type Reply = Result<PolicyStaticConfig, SystemError>;
}

/// Retrieves the latest context budget configuration snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfigGetContextConfig;

impl Command for ConfigGetContextConfig {
    type Reply = Result<ContextConfig, SystemError>;
}

/// Broadcast after `ConfigReload` validates and atomically switches to a new revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigUpdated {
    /// Newly active configuration revision.
    pub revision: u64,
    /// Sections modified in this revision.
    pub changed_sections: Vec<ConfigSection>,
}

impl Event for ConfigUpdated {}

#[cfg(test)]
mod oauth_tests {
    use super::*;

    #[test]
    fn oauth_url_allowlist_accepts_approved_endpoints() {
        for (scheme, url) in [
            (OAuthScheme::OpenAiChatGpt, OPENAI_OAUTH_BASE_URL),
            (OAuthScheme::Xai, XAI_OAUTH_BASE_URL),
            (OAuthScheme::KimiCodeCn, KIMI_CODE_CN_BASE_URL),
            (OAuthScheme::KimiCodeGlobal, KIMI_CODE_GLOBAL_BASE_URL),
            (OAuthScheme::GitHubCopilot, GITHUB_COPILOT_BASE_URL),
            (
                OAuthScheme::GitHubCopilot,
                "https://api.enterprise.githubcopilot.com",
            ),
        ] {
            assert!(oauth_base_url_allowed(scheme, url), "{scheme:?} {url}");
        }
        for (scheme, url) in [
            (
                OAuthScheme::GitHubCopilot,
                "https://api.business.githubcopilot.com/chat/completions",
            ),
            (
                OAuthScheme::KimiCodeCn,
                "https://api.kimi.com/coding/v1/chat/completions",
            ),
            (OAuthScheme::Xai, "https://api.x.ai/v1/responses"),
        ] {
            assert!(oauth_request_url_allowed(scheme, url), "{scheme:?} {url}");
        }
    }

    #[test]
    fn oauth_url_allowlist_rejects_unapproved_endpoints() {
        // Cross-region, wrong scheme, port, userinfo, query, and lookalike hosts must fail.
        for (scheme, url) in [
            (OAuthScheme::KimiCodeCn, KIMI_CODE_GLOBAL_BASE_URL),
            (OAuthScheme::Xai, OPENAI_OAUTH_BASE_URL),
            (
                OAuthScheme::GitHubCopilot,
                "https://githubcopilot.com.evil.example",
            ),
        ] {
            assert!(!oauth_base_url_allowed(scheme, url), "{scheme:?} {url}");
        }
        for (scheme, url) in [
            (
                OAuthScheme::GitHubCopilot,
                "http://api.individual.githubcopilot.com/chat/completions",
            ),
            (
                OAuthScheme::GitHubCopilot,
                "https://api.individual.githubcopilot.com:8443/chat/completions",
            ),
            (OAuthScheme::Xai, "https://api.x.ai/v1/responses?leak=1"),
            (
                OAuthScheme::KimiCodeGlobal,
                "https://user@api.kimi.ai/coding/v1/chat/completions",
            ),
        ] {
            assert!(!oauth_request_url_allowed(scheme, url), "{scheme:?} {url}");
        }
    }
}
