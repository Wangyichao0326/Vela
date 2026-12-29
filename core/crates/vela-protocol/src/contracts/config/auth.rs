//! OAuth authorization schemes, URL allowlists, and credential commands.

use crate::core::envelope::Command;
use crate::core::error::SystemError;
use crate::core::id::SecretString;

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
