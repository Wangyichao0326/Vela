//! Credential-redacted diagnostic snapshots safe for logging and `Gateway` filesystem.

use std::fmt;

use vela_protocol::ProfileId;
use vela_protocol::contracts::config::{OAuthScheme, ProfileSummary, ProviderProtocols};

use crate::state::ConfigState;

/// Redacted representation of how a provider's API key was configured and resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderCredentialStatus {
    /// Loaded from an environment variable reference.
    EnvLoaded {
        /// Environment variable name.
        var_name: String,
    },
    /// Environment variable reference was declared, but the variable is unset or empty.
    EnvUnset {
        /// Environment variable name.
        var_name: String,
    },
    /// Inline credential configured directly (never exposed in diagnostics).
    InlineRedacted,
    /// Dynamic OAuth account binding referencing `auth.toml`.
    OAuth {
        /// OAuth provider scheme.
        scheme: OAuthScheme,
        /// Logical account slot name.
        account: String,
    },
    /// No credential configured for this provider.
    None,
}

impl fmt::Display for ProviderCredentialStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvLoaded { var_name } => write!(f, "env:{var_name} (loaded)"),
            Self::EnvUnset { var_name } => write!(f, "env:{var_name} (unset)"),
            Self::InlineRedacted => f.write_str("***"),
            Self::OAuth { scheme, account } => write!(f, "oauth:{}:{account}", scheme.as_str()),
            Self::None => f.write_str("none"),
        }
    }
}

/// Redacted summary of a single provider safe for logs and `Gateway` filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDiagnostic {
    /// Provider name.
    pub name: String,
    /// Upstream wire protocol family.
    pub protocols: ProviderProtocols,
    /// Configured base URL.
    pub base_url: String,
    /// Redacted credential status string (e.g., `"***"` or `"env:OPENAI_API_KEY (loaded)"`).
    pub credential_display: String,
    /// Configured model identifiers.
    pub model_ids: Vec<String>,
}

/// Redacted diagnostic snapshot of [`ConfigState`] free of raw credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Active configuration revision.
    pub revision: u64,
    /// Default profile identifier.
    pub default_profile: ProfileId,
    /// Redacted provider summaries sorted by provider name.
    pub providers: Vec<ProviderDiagnostic>,
    /// Non-sensitive profile summaries sorted by profile identifier.
    pub profiles: Vec<ProfileSummary>,
}

pub(crate) fn build_redacted_diagnostic(state: &ConfigState) -> ConfigDiagnostic {
    let mut providers: Vec<ProviderDiagnostic> = state
        .providers
        .iter()
        .map(|(name, cfg)| {
            let status = state
                .credential_statuses
                .get(name)
                .cloned()
                .unwrap_or_else(|| {
                    if cfg.api_key.is_some() {
                        ProviderCredentialStatus::InlineRedacted
                    } else {
                        ProviderCredentialStatus::None
                    }
                });
            ProviderDiagnostic {
                name: name.clone(),
                protocols: cfg.protocols.clone(),
                base_url: cfg.base_url.clone(),
                credential_display: status.to_string(),
                model_ids: cfg.models.iter().map(|m| m.id.clone()).collect(),
            }
        })
        .collect();
    providers.sort_by(|a, b| a.name.cmp(&b.name));

    ConfigDiagnostic {
        revision: state.revision,
        default_profile: state.core.default_profile.clone(),
        providers,
        profiles: state.list_profile_summaries(),
    }
}
