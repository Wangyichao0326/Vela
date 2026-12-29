//! Declarative registry of built-in OAuth / browser sign-in provider integrations.

use vela_protocol::contracts::config::OAuthScheme;

use crate::loader::EnvSource;

/// Interactive authorization mechanism used by an OAuth provider integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFlowKind {
    /// Browser PKCE flow with loopback HTTP callback (and manual callback paste fallback).
    PkceCallback,
    /// Browser PKCE flow that provisions a user-owned API key saved inline into `providers.toml`.
    PkceApiKey,
    /// RFC 8628 OAuth 2.0 Device Authorization Grant (verification URL + user code polling).
    DeviceCode,
}

/// Static metadata describing one supported OAuth provider integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OAuthProviderSpec {
    /// Matching preset ID inside `presets/models.toml`.
    pub preset_id: &'static str,
    /// Dynamic OAuth scheme persisted in `auth.toml`, or `None` for API-key provisioning.
    pub scheme: Option<OAuthScheme>,
    /// Interactive login flow type.
    pub flow: AuthFlowKind,
    /// Default provider instance name suggested in the TUI form and CLI hints.
    pub default_provider_name: &'static str,
    /// Primary provider identifier accepted by `vela auth login|logout`.
    pub cli_name: &'static str,
    /// Additional aliases accepted by `vela auth` and preset picker search.
    pub cli_aliases: &'static [&'static str],
    /// Optional environment variable overriding the built-in public `client_id`.
    pub client_id_env: Option<&'static str>,
    /// Whether this integration relies on a community / unofficial public CLI or extension client.
    pub unofficial: bool,
    /// Fluent message key for the OAuth picker entry label.
    pub label_key: &'static str,
    /// Fluent message key explaining where credentials are stored.
    pub storage_key: &'static str,
    /// Additional keywords matched by preset picker search.
    pub search_terms: &'static str,
    /// Whether `vela auth logout` can remove persisted tokens from `auth.toml`.
    pub supports_logout: bool,
}

impl OAuthProviderSpec {
    /// Whether `raw` matches [`Self::cli_name`] or any entry in [`Self::cli_aliases`].
    #[must_use]
    pub fn matches_cli(&self, raw: &str) -> bool {
        let needle = raw.trim().to_ascii_lowercase();
        self.cli_name == needle || self.cli_aliases.contains(&needle.as_str())
    }
}

/// All built-in OAuth integrations in picker display order.
pub const OAUTH_PROVIDERS: &[OAuthProviderSpec] = &[
    OAuthProviderSpec {
        preset_id: "openai",
        scheme: Some(OAuthScheme::OpenAiChatGpt),
        flow: AuthFlowKind::PkceCallback,
        default_provider_name: "openai-sub",
        cli_name: "openai",
        cli_aliases: &["chatgpt"],
        client_id_env: None,
        unofficial: false,
        label_key: "model-oauth-preset-openai",
        storage_key: "model-oauth-storage-openai",
        search_terms: "OpenAI ChatGPT subscription OAuth 订阅 登录",
        supports_logout: true,
    },
    OAuthProviderSpec {
        preset_id: "openrouter",
        scheme: None,
        flow: AuthFlowKind::PkceApiKey,
        default_provider_name: "openrouter",
        cli_name: "openrouter",
        cli_aliases: &[],
        client_id_env: None,
        unofficial: false,
        label_key: "model-oauth-preset-openrouter",
        storage_key: "model-oauth-storage-openrouter",
        search_terms: "OpenRouter browser sign-in OAuth 浏览器 登录",
        supports_logout: false,
    },
    OAuthProviderSpec {
        preset_id: "xai",
        scheme: Some(OAuthScheme::Xai),
        flow: AuthFlowKind::DeviceCode,
        default_provider_name: "xai-sub",
        cli_name: "xai",
        cli_aliases: &["grok", "supergrok"],
        client_id_env: Some("VELA_XAI_CLIENT_ID"),
        unofficial: true,
        label_key: "model-oauth-preset-xai",
        storage_key: "model-oauth-storage-device",
        search_terms: "xAI Grok SuperGrok X Premium device OAuth 订阅 登录",
        supports_logout: true,
    },
    OAuthProviderSpec {
        preset_id: "kimi-code-plan-cn",
        scheme: Some(OAuthScheme::KimiCodeCn),
        flow: AuthFlowKind::DeviceCode,
        default_provider_name: "kimi-code-cn-sub",
        cli_name: "kimi-cn",
        cli_aliases: &["kimi", "kimi-code", "kimi-code-cn", "kimi-code-plan-cn"],
        client_id_env: Some("VELA_KIMI_CODE_CLIENT_ID"),
        unofficial: true,
        label_key: "model-oauth-preset-kimi-cn",
        storage_key: "model-oauth-storage-device",
        search_terms: "Kimi Code China CN Moonshot device OAuth 订阅 登录 国内",
        supports_logout: true,
    },
    OAuthProviderSpec {
        preset_id: "kimi-code-plan-global",
        scheme: Some(OAuthScheme::KimiCodeGlobal),
        flow: AuthFlowKind::DeviceCode,
        default_provider_name: "kimi-code-global-sub",
        cli_name: "kimi-global",
        cli_aliases: &["kimi-code-global", "kimi-code-plan-global"],
        client_id_env: Some("VELA_KIMI_CODE_CLIENT_ID"),
        unofficial: true,
        label_key: "model-oauth-preset-kimi-global",
        storage_key: "model-oauth-storage-device",
        search_terms: "Kimi Code Global International Moonshot device OAuth 订阅 登录 国际",
        supports_logout: true,
    },
    OAuthProviderSpec {
        preset_id: "github-copilot",
        scheme: Some(OAuthScheme::GitHubCopilot),
        flow: AuthFlowKind::DeviceCode,
        default_provider_name: "github-copilot",
        cli_name: "copilot",
        cli_aliases: &["github-copilot", "github"],
        client_id_env: Some("VELA_GITHUB_COPILOT_CLIENT_ID"),
        unofficial: true,
        label_key: "model-oauth-preset-copilot",
        storage_key: "model-oauth-storage-copilot",
        search_terms: "GitHub Copilot VS Code device OAuth 订阅 登录",
        supports_logout: true,
    },
];

/// Looks up an OAuth provider descriptor by its `presets/models.toml` preset ID.
#[must_use]
pub fn by_preset_id(preset_id: &str) -> Option<&'static OAuthProviderSpec> {
    OAUTH_PROVIDERS.iter().find(|p| p.preset_id == preset_id)
}

/// Looks up an OAuth provider descriptor by persisted [`OAuthScheme`].
#[must_use]
pub fn by_scheme(scheme: OAuthScheme) -> Option<&'static OAuthProviderSpec> {
    OAUTH_PROVIDERS.iter().find(|p| p.scheme == Some(scheme))
}

/// Looks up an OAuth provider descriptor by CLI name or alias (case-insensitive).
#[must_use]
pub fn by_cli_name(raw: &str) -> Option<&'static OAuthProviderSpec> {
    OAUTH_PROVIDERS.iter().find(|p| p.matches_cli(raw))
}

/// Resolves an effective `client_id` from process environment override or built-in default.
#[must_use]
pub fn resolve_client_id(default_id: &str, env_var: Option<&str>) -> String {
    resolve_client_id_with(default_id, env_var, &crate::ProcessEnv)
}

/// Resolves an effective `client_id` using an injectable [`EnvSource`].
#[must_use]
pub fn resolve_client_id_with(
    default_id: &str,
    env_var: Option<&str>,
    env: &dyn EnvSource,
) -> String {
    if let Some(name) = env_var
        && let Some(val) = env.get_var(name)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    default_id.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MapEnv;
    use std::collections::BTreeSet;

    #[test]
    fn registry_ids_schemes_and_cli_names_are_unique() {
        let mut presets = BTreeSet::new();
        let mut cli_names = BTreeSet::new();
        let mut schemes = BTreeSet::new();
        for spec in OAUTH_PROVIDERS {
            assert!(presets.insert(spec.preset_id));
            assert!(cli_names.insert(spec.cli_name));
            for alias in spec.cli_aliases {
                assert!(cli_names.insert(*alias), "duplicate cli alias `{alias}`");
            }
            if let Some(scheme) = spec.scheme {
                assert!(schemes.insert(scheme));
                assert_eq!(by_scheme(scheme), Some(spec));
            }
            assert_eq!(by_preset_id(spec.preset_id), Some(spec));
            assert_eq!(by_cli_name(spec.cli_name), Some(spec));
        }
        for &scheme in OAuthScheme::ALL {
            assert!(by_scheme(scheme).is_some(), "missing spec for {scheme:?}");
        }
    }

    #[test]
    fn client_id_override_trims_and_ignores_blank_values() {
        let empty = MapEnv::new().with_var("TEST_CID", "   ");
        assert_eq!(
            resolve_client_id_with("builtin-id", Some("TEST_CID"), &empty),
            "builtin-id"
        );
        let custom = MapEnv::new().with_var("TEST_CID", "  custom-id  ");
        assert_eq!(
            resolve_client_id_with("builtin-id", Some("TEST_CID"), &custom),
            "custom-id"
        );
        assert_eq!(
            resolve_client_id_with("builtin-id", None, &custom),
            "builtin-id"
        );
    }
}
