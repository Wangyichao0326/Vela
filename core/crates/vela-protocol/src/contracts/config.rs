//! Capability micro-contract for the `Config` module.

mod auth;
mod models;
mod presets;
mod protocol;
mod providers;

/// Backwards compatible import of skill summaries.
pub use super::skill::SkillSummary;
pub use auth::{
    AuthAccountSummary, AuthListAccounts, AuthLogout, AuthResolveToken, GITHUB_COPILOT_BASE_URL,
    KIMI_CODE_CN_BASE_URL, KIMI_CODE_GLOBAL_BASE_URL, OAuthBinding, OAuthScheme,
    OPENAI_OAUTH_BASE_URL, OPENROUTER_API_BASE_URL, ResolvedBearerToken, XAI_OAUTH_BASE_URL,
    oauth_base_url_allowed, oauth_request_url_allowed,
};
pub use models::{
    ConfigEditModels, ConfigGetContextConfig, ConfigGetModels, ConfigGetPolicyRules, ConfigReload,
    ConfigSetPolicyMode, ConfigUpdated, ConfiguredModels, CustomModel, DelegateRoleChange,
    GlobalPolicyMode, HybridSummary, ModelConfigEdit, ProviderCredential, ProviderSummary,
};
pub use presets::{
    ConfigRefreshPresets, ModelPresets, PresetError, PresetModelInfo, PresetSource,
    PresetSyncStatus, ProviderPreset,
};
pub use protocol::{ModelProtocol, ModelRule, ModelSpec, ProtocolDialect, ProviderProtocols};
pub use providers::{
    ConfigGetHybrid, ConfigGetProfile, ConfigGetProviders, ConfigGetSkillDirs, ConfigListProfiles,
    ConfigReloadError, ConfigReloadReply, ConfigSection, ContextConfig, HybridRoleRoute,
    HybridSnapshot, PolicyStaticConfig, ProfileSummary, ProviderConfig, ProviderSnapshot,
    WebSearchConfig,
};
