//! Managed OAuth credential storage (`auth.toml`), PKCE/device flows, and singleflight refresh.

pub mod copilot;
pub mod device_flow;
pub mod kimi;
pub mod login;
pub mod openai;
pub mod openrouter;
pub mod pkce;
pub mod providers;
pub(crate) mod refresh;
mod store;
pub mod xai;

use std::fmt;

use vela_protocol::SystemError;
use vela_protocol::contracts::config::OAuthScheme;

pub use store::{
    AUTH_FILE_VERSION, AuthRecord, AuthStore, TokenMaterial, now_epoch_secs, token_fingerprint,
};

/// Logical lookup key for an OAuth account slot inside `auth.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountKey {
    /// OAuth provider scheme.
    pub scheme: OAuthScheme,
    /// Account slot identifier.
    pub account: String,
}

impl AccountKey {
    /// Builds a normalized key for `(scheme, account)`.
    #[must_use]
    pub fn new(scheme: OAuthScheme, account: impl Into<String>) -> Self {
        Self {
            scheme,
            account: account.into(),
        }
    }

    /// Stable TOML table key (`"<scheme>:<account>"`).
    #[must_use]
    pub fn table_key(&self) -> String {
        format!("{}:{}", self.scheme.as_str(), self.account)
    }
}

impl fmt::Display for AccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.scheme.as_str(), self.account)
    }
}

/// Errors produced by OAuth storage, login, and token refresh operations.
///
/// Messages intentionally exclude raw tokens, authorization codes, and PKCE verifiers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// No stored account matched the requested scheme and slot.
    #[error("no OAuth credentials found for `{key}`; run `vela auth login` first")]
    NotLoggedIn {
        /// Missing account key.
        key: String,
    },
    /// Refresh token was revoked or expired and requires interactive re-authentication.
    #[error("OAuth session expired for `{key}`: {reason}; please log in again")]
    ReauthRequired {
        /// Affected account key.
        key: String,
        /// Non-sensitive upstream error code or summary.
        reason: String,
    },
    /// Authorization succeeded for identity, but did not grant required plan usage scopes.
    #[error("missing required OAuth scope `{scope}`: {detail}")]
    MissingScope {
        /// Required scope name.
        scope: &'static str,
        /// User-facing guidance.
        detail: String,
    },
    /// OAuth callback or response validation failed.
    #[error("OAuth protocol error: {0}")]
    Protocol(String),
    /// Upstream HTTP or transport error.
    #[error("OAuth HTTP error: {0}")]
    Http(String),
    /// Local credential file IO or parse error.
    #[error("auth store error: {0}")]
    Store(String),
    /// Login flow was cancelled or timed out before completing.
    #[error("OAuth login cancelled or timed out")]
    Cancelled,
}

impl From<AuthError> for SystemError {
    fn from(err: AuthError) -> Self {
        Self::model_provider(err.to_string())
    }
}

/// Best-effort attempt to open `url` in the user's default browser without blocking.
///
/// Returns `true` if a platform launcher process was spawned.
#[must_use]
pub fn try_open_browser(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        opener::open_browser(parsed.as_str()).is_ok()
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = std::process::Command::new("open");
            c.arg(parsed.as_str());
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut cmd = {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(parsed.as_str());
            c
        };

        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
}

/// Generates a new persistent host identifier URI for `OpenAI` dynamic registration.
#[must_use]
pub fn new_host_id() -> String {
    format!("urn:uuid:{}", uuid::Uuid::new_v4())
}

/// Normalizes a stored host identifier to an `OpenAI`-accepted URI/DID format.
///
/// Existing `urn:` / `did:` identifiers are preserved; bare UUIDs are wrapped as `urn:uuid:<uuid>`.
#[must_use]
pub fn normalize_host_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("urn:") || trimmed.starts_with("did:") {
        return trimmed.to_owned();
    }
    if let Ok(parsed) = uuid::Uuid::parse_str(trimmed) {
        return format!("urn:uuid:{parsed}");
    }
    new_host_id()
}

/// Builds a shared HTTP client configured with a reasonable OAuth timeout.
#[must_use]
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_default()
}

/// Saves a provisioned `OpenRouter` key through the user-global config transaction.
///
/// # Errors
///
/// Returns [`AuthError::Store`] if the config loader cannot validate or commit the update.
pub fn save_openrouter_api_key(
    core_config_path: &std::path::Path,
    api_key: &vela_protocol::SecretString,
) -> Result<(), AuthError> {
    use crate::{ConfigLoader, ConfigOverrides};

    if !core_config_path.exists() {
        if let Some(parent) = core_config_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| AuthError::Store(format!("{}: {err}", parent.display())))?;
        }
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(core_config_path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                file.write_all(crate::loader::DEFAULT_CORE_TOML.as_bytes())
                    .map_err(|err| {
                        AuthError::Store(format!("{}: {err}", core_config_path.display()))
                    })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(AuthError::Store(format!(
                    "{}: {err}",
                    core_config_path.display()
                )));
            }
        }
    }
    let loader = ConfigLoader::with_process_env(ConfigOverrides {
        user_config_path: Some(core_config_path.to_path_buf()),
        ..Default::default()
    });
    crate::model_edit::save_openrouter_api_key(&loader, api_key)
        .map(|_| ())
        .map_err(|err| AuthError::Store(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConfigLoader, ConfigOverrides, MapEnv};
    use std::sync::Arc;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn save_openrouter_key_replaces_other_auth_modes_and_commits_with_transaction() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core.toml");
        std::fs::write(&core, "")?;
        let providers = dir.path().join("providers.toml");
        std::fs::write(
            &providers,
            "[providers.openrouter]\npreset = \"openrouter\"\napi_key_env = \"OPENROUTER_API_KEY\"\n",
        )?;
        save_openrouter_api_key(&core, &vela_protocol::SecretString::new("sk-or-v1-abc"))?;
        let text = std::fs::read_to_string(&providers)?;
        assert!(text.contains("preset = \"openrouter\""));
        assert!(text.contains("api_key = \"sk-or-v1-abc\""));
        assert!(!text.contains("api_key_env"));
        Ok(())
    }

    #[test]
    fn save_openrouter_key_rejects_custom_endpoint() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core.toml");
        std::fs::write(&core, "")?;
        let providers = dir.path().join("providers.toml");
        std::fs::write(
            &providers,
            "[providers.openrouter]\npreset = \"openrouter\"\nbase_url = \"https://evil.example/v1\"\n",
        )?;
        let err = save_openrouter_api_key(&core, &vela_protocol::SecretString::new("sk-or-v1-abc"))
            .err()
            .ok_or("expected custom endpoint rejection")?;
        assert!(err.to_string().contains("non-OpenRouter endpoint"));
        let text = std::fs::read_to_string(&providers)?;
        assert!(!text.contains("sk-or-v1-abc"));
        Ok(())
    }

    #[test]
    fn loader_parses_oauth_and_rejects_mixed_or_empty_credentials() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core.toml");
        std::fs::write(&core, "")?;
        let providers = dir.path().join("providers.toml");
        let loader = ConfigLoader::new(
            ConfigOverrides {
                user_config_path: Some(core),
                ..Default::default()
            },
            Arc::new(MapEnv::new()),
        );

        std::fs::write(
            &providers,
            "[providers.openai-sub]\npreset = \"openai\"\noauth = { scheme = \"open_ai_chat_gpt\", account = \"work\" }\n",
        )?;
        let state = loader.load()?;
        let oauth = state.providers["openai-sub"]
            .oauth
            .as_ref()
            .ok_or("missing oauth binding")?;
        assert_eq!(oauth.scheme, OAuthScheme::OpenAiChatGpt);
        assert_eq!(oauth.account, "work");
        assert!(state.providers["openai-sub"].api_key.is_none());

        std::fs::write(
            &providers,
            "[providers.bad]\npreset = \"openai\"\napi_key = \"sk-1\"\noauth = { scheme = \"open_ai_chat_gpt\" }\n",
        )?;
        assert!(loader.load().is_err());

        std::fs::write(
            &providers,
            "[providers.bad]\npreset = \"openai\"\noauth = { scheme = \"open_ai_chat_gpt\", account = \"  \" }\n",
        )?;
        assert!(loader.load().is_err());

        std::fs::write(
            &providers,
            "[providers.bad]\npreset = \"openai\"\noauth = { scheme = \"xai\" }\n",
        )?;
        assert!(loader.load().is_err());

        std::fs::write(
            &providers,
            "[providers.bad]\npreset = \"openai\"\nbase_url = \"https://evil.example/v1\"\noauth = { scheme = \"open_ai_chat_gpt\" }\n",
        )?;
        assert!(loader.load().is_err());
        Ok(())
    }
}
