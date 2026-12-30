//! Model configuration summaries, edits, policy commands, and reload events.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::contracts::model::ModelDescriptor;
use crate::core::envelope::{Command, Event};
use crate::core::error::SystemError;
use crate::core::id::SecretString;
use crate::domain::execution::PolicyMode;
use crate::domain::model::ThinkingEffort;

use super::auth::OAuthBinding;
use super::presets::{ModelPresets, PresetSyncStatus};
use super::protocol::{ModelProtocol, ProviderProtocols};
use super::providers::{
    ConfigReloadError, ConfigReloadReply, ConfigSection, ContextConfig, PolicyStaticConfig,
    ProfileSummary,
};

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

/// Delegated hybrid worker role assignable to a configured model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DelegateRole {
    /// Read-only research worker (`delegate_eye`).
    Eye,
    /// Writable execution worker (`delegate_hand`).
    Hand,
}

/// Non-sensitive hybrid role routing summary exposed to pickers/UIs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HybridSummary {
    /// Configured explicit `[hybrid].brain` route (`"provider/model"`), if any.
    pub brain: Option<String>,
    /// Effective `eye` route (`"provider/model"`), including automatic fallback to `hand`.
    pub eye: Option<String>,
    /// Configured `hand` route (`"provider/model"`), if any.
    pub hand: Option<String>,
    /// `true` when `eye` is automatically reusing `hand`.
    pub eye_reuses_hand: bool,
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
    /// Resolved hybrid delegation roles (`brain` / `eye` / `hand`).
    pub hybrid: HybridSummary,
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
    /// Assign or clear a hybrid delegation role (`eye` or `hand`) in `state.toml`.
    SetDelegateRole {
        /// Target delegation role.
        role: DelegateRole,
        /// `(provider, model)` route to assign, or `None` to clear this role.
        route: Option<(String, String)>,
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
