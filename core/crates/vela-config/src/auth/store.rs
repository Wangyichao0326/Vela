//! Atomic, redacted persistence for Vela-managed OAuth credentials (`auth.toml`).

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::{AuthAccountSummary, OAuthScheme};

use crate::files::config_guard;

use super::{AccountKey, AuthError};

/// Current schema version written to `auth.toml`.
pub const AUTH_FILE_VERSION: u32 = 1;

const HEADER: &str = "# Managed by Vela. Contains sensitive OAuth credentials.\n";

/// Sensitive token material stored for one OAuth account slot.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenMaterial {
    /// Bearer access token.
    pub access_token: SecretString,
    /// Optional refresh token (replaced atomically on rotation).
    pub refresh_token: Option<SecretString>,
    /// Token expiration timestamp in Unix epoch seconds.
    pub expires_at_secs: Option<u64>,
    /// Granted scope list.
    pub scopes: Vec<String>,
}

impl fmt::Debug for TokenMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenMaterial")
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("expires_at_secs", &self.expires_at_secs)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Complete persisted record for one OAuth account slot.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthRecord {
    /// OAuth provider scheme.
    pub scheme: OAuthScheme,
    /// Logical account slot name.
    pub account: String,
    /// Dynamically issued or configured OAuth client identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Persistent host UUID sent as `ext_agent_host_id` for `OpenAI` dynamic registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// Optional validated API base URL returned during token exchange (e.g., `GitHub` Copilot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// Non-secret provider-specific metadata (e.g., `device_id` for `Kimi` Code).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Raw access token string (redacted in `Debug`).
    access_token: String,
    /// Optional raw refresh token string (redacted in `Debug`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    /// Expiration timestamp in Unix epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_secs: Option<u64>,
    /// Granted scopes associated with the current access token.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Optional non-sensitive display label (e.g., email address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl fmt::Debug for AuthRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthRecord")
            .field("scheme", &self.scheme)
            .field("account", &self.account)
            .field("client_id", &self.client_id)
            .field("host_id", &self.host_id)
            .field("api_base_url", &self.api_base_url)
            .field("metadata", &self.metadata)
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("expires_at_secs", &self.expires_at_secs)
            .field("scopes", &self.scopes)
            .field("label", &self.label)
            .finish()
    }
}

impl AuthRecord {
    /// Constructs a new [`AuthRecord`] from validated [`TokenMaterial`].
    #[must_use]
    pub fn new(scheme: OAuthScheme, account: impl Into<String>, tokens: TokenMaterial) -> Self {
        Self {
            scheme,
            account: account.into(),
            client_id: None,
            host_id: None,
            api_base_url: None,
            metadata: BTreeMap::new(),
            access_token: tokens.access_token.expose().to_owned(),
            refresh_token: tokens.refresh_token.map(|s| s.expose().to_owned()),
            expires_at_secs: tokens.expires_at_secs,
            scopes: tokens.scopes,
            label: None,
        }
    }

    /// Returns the account's lookup key.
    #[must_use]
    pub fn key(&self) -> AccountKey {
        AccountKey::new(self.scheme, self.account.clone())
    }

    /// Returns the access token wrapped in [`SecretString`].
    #[must_use]
    pub fn access_token(&self) -> SecretString {
        SecretString::new(&self.access_token)
    }

    /// Returns the refresh token wrapped in [`SecretString`], if present.
    #[must_use]
    pub fn refresh_token(&self) -> Option<SecretString> {
        self.refresh_token.as_deref().map(SecretString::new)
    }

    /// Replaces token material while preserving client metadata and account identity.
    pub fn apply_tokens(&mut self, tokens: TokenMaterial) {
        tokens
            .access_token
            .expose()
            .clone_into(&mut self.access_token);
        if let Some(refresh) = tokens.refresh_token {
            self.refresh_token = Some(refresh.expose().to_owned());
        }
        self.expires_at_secs = tokens.expires_at_secs;
        if !tokens.scopes.is_empty() {
            self.scopes = tokens.scopes;
        }
    }

    /// Returns a non-sensitive summary suitable for CLI/TUI display.
    #[must_use]
    pub fn summary(&self) -> AuthAccountSummary {
        AuthAccountSummary {
            scheme: self.scheme,
            account: self.account.clone(),
            label: self.label.clone(),
            expires_at_secs: self.expires_at_secs,
            scopes: self.scopes.clone(),
            has_refresh_token: self.refresh_token.is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_id: Option<String>,
    #[serde(default)]
    accounts: BTreeMap<String, AuthRecord>,
}

const fn default_version() -> u32 {
    AUTH_FILE_VERSION
}

impl Default for AuthFile {
    fn default() -> Self {
        Self {
            version: AUTH_FILE_VERSION,
            host_id: None,
            device_id: None,
            accounts: BTreeMap::new(),
        }
    }
}

/// File-backed credential store for `auth.toml`.
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
}

impl AuthStore {
    /// Creates an [`AuthStore`] pointing at `path` (usually `CompanionPaths::auth`).
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Path to the managed `auth.toml` file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads one stored account record without locking for writes.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if `auth.toml` exists but cannot be read or parsed.
    pub fn get(&self, key: &AccountKey) -> Result<Option<AuthRecord>, AuthError> {
        let _guard =
            config_guard(&self.path, false).map_err(|err| AuthError::Store(err.message))?;
        let file = read_auth_file(&self.path)?;
        Ok(file.accounts.get(&key.table_key()).cloned())
    }

    /// Lists non-sensitive summaries of all stored accounts sorted by key.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if `auth.toml` exists but cannot be read or parsed.
    pub fn list_summaries(&self) -> Result<Vec<AuthAccountSummary>, AuthError> {
        let _guard =
            config_guard(&self.path, false).map_err(|err| AuthError::Store(err.message))?;
        let file = read_auth_file(&self.path)?;
        Ok(file.accounts.values().map(AuthRecord::summary).collect())
    }

    /// Returns the persistent machine-level `ext_agent_host_id`, creating one if absent.
    ///
    /// Normalizes legacy bare UUIDs to `urn:uuid:<uuid>` and persists atomically so
    /// failed login attempts and multiple account slots share one stable identifier.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if locking, reading, or atomic persistence fails.
    pub fn host_id(&self) -> Result<String, AuthError> {
        let _guard = config_guard(&self.path, true).map_err(|err| AuthError::Store(err.message))?;
        let mut file = read_auth_file(&self.path)?;
        let existing = file
            .host_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                file.accounts
                    .values()
                    .find_map(|r| r.host_id.as_deref().filter(|s| !s.trim().is_empty()))
            });
        let normalized = match existing {
            Some(raw) => super::normalize_host_id(raw),
            None => super::new_host_id(),
        };
        if file.host_id.as_deref() != Some(normalized.as_str()) {
            file.version = AUTH_FILE_VERSION;
            file.host_id = Some(normalized.clone());
            write_auth_file(&self.path, &file)?;
        }
        Ok(normalized)
    }

    /// Returns a persistent bare UUID device identifier independent from [`Self::host_id`].
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if locking, reading, or atomic persistence fails.
    pub fn device_id(&self) -> Result<String, AuthError> {
        let _guard = config_guard(&self.path, true).map_err(|err| AuthError::Store(err.message))?;
        let mut file = read_auth_file(&self.path)?;
        if let Some(existing) = file.device_id.as_deref()
            && let Ok(parsed) = uuid::Uuid::parse_str(existing.trim())
        {
            return Ok(parsed.to_string());
        }
        let generated = uuid::Uuid::new_v4().to_string();
        file.version = AUTH_FILE_VERSION;
        file.device_id = Some(generated.clone());
        write_auth_file(&self.path, &file)?;
        Ok(generated)
    }

    /// Inserts or replaces an account record atomically with `0600` permissions on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if locking, serialization, or atomic persistence fails.
    pub fn upsert(&self, record: &AuthRecord) -> Result<(), AuthError> {
        let _guard = config_guard(&self.path, true).map_err(|err| AuthError::Store(err.message))?;
        let mut file = read_auth_file(&self.path)?;
        file.version = AUTH_FILE_VERSION;
        file.accounts
            .insert(record.key().table_key(), record.clone());
        write_auth_file(&self.path, &file)
    }

    /// Replaces a record only when the stored value still matches `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if locking, serialization, or atomic persistence fails.
    pub fn replace_if_unchanged(
        &self,
        key: &AccountKey,
        expected: &AuthRecord,
        updated: &AuthRecord,
    ) -> Result<bool, AuthError> {
        if updated.key() != *key {
            return Err(AuthError::Store(
                "refusing to write an OAuth record under a different account key".to_owned(),
            ));
        }
        let _guard = config_guard(&self.path, true).map_err(|err| AuthError::Store(err.message))?;
        let mut file = read_auth_file(&self.path)?;
        if file.accounts.get(&key.table_key()) != Some(expected) {
            return Ok(false);
        }
        file.version = AUTH_FILE_VERSION;
        file.accounts.insert(key.table_key(), updated.clone());
        write_auth_file(&self.path, &file)?;
        Ok(true)
    }

    /// Deletes an account record if present.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Store`] if locking or atomic persistence fails.
    pub fn remove(&self, key: &AccountKey) -> Result<bool, AuthError> {
        let _guard = config_guard(&self.path, true).map_err(|err| AuthError::Store(err.message))?;
        let mut file = read_auth_file(&self.path)?;
        let removed = file.accounts.remove(&key.table_key()).is_some();
        if removed {
            write_auth_file(&self.path, &file)?;
        }
        Ok(removed)
    }
}

/// Computes a stable SHA-256 hex fingerprint for a secret token without exposing it.
#[must_use]
pub fn token_fingerprint(secret: &SecretString) -> String {
    let digest = Sha256::digest(secret.expose().as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Returns the current Unix epoch timestamp in seconds.
#[must_use]
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_auth_file(path: &Path) -> Result<AuthFile, AuthError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(AuthFile::default()),
        Err(err) => return Err(AuthError::Store(format!("{}: {err}", path.display()))),
    };
    if text.trim().is_empty() {
        return Ok(AuthFile::default());
    }
    toml::from_str(&text).map_err(|err| {
        let message = err.message().replace(['\n', '\r'], " ");
        if let Some(span) = err.span() {
            let prefix = text.get(..span.start).unwrap_or(&text);
            let line = prefix.split('\n').count();
            let column = prefix
                .rsplit('\n')
                .next()
                .map_or(1, |s| s.chars().count() + 1);
            AuthError::Store(format!(
                "invalid auth store {} at line {line}, column {column}: {message}",
                path.display()
            ))
        } else {
            AuthError::Store(format!("invalid auth store {}: {message}", path.display()))
        }
    })
}

fn write_auth_file(path: &Path, file: &AuthFile) -> Result<(), AuthError> {
    let parent = path
        .parent()
        .ok_or_else(|| AuthError::Store("auth store path has no parent directory".to_owned()))?;
    std::fs::create_dir_all(parent)
        .map_err(|err| AuthError::Store(format!("{}: {err}", parent.display())))?;
    let body = toml::to_string(file)
        .map_err(|err| AuthError::Store(format!("failed serializing auth store: {err}")))?;
    let content = format!("{HEADER}{body}");

    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| AuthError::Store(format!("failed creating temp auth file: {err}")))?;
    set_owner_only_permissions(tmp.as_file())?;
    tmp.write_all(content.as_bytes())
        .map_err(|err| AuthError::Store(format!("failed writing temp auth file: {err}")))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| AuthError::Store(format!("failed syncing temp auth file: {err}")))?;
    tmp.persist(path)
        .map_err(|err| AuthError::Store(format!("failed replacing auth file: {}", err.error)))?;
    Ok(())
}

#[cfg(unix)]
fn set_owner_only_permissions(file: &std::fs::File) -> Result<(), AuthError> {
    use std::os::unix::fs::PermissionsExt as _;
    let perms = std::fs::Permissions::from_mode(0o600);
    file.set_permissions(perms)
        .map_err(|err| AuthError::Store(format!("failed setting 0600 permissions: {err}")))
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_file: &std::fs::File) -> Result<(), AuthError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn roundtrips_redacts_and_sets_0600_permissions() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, "default");

        assert!(store.get(&key)?.is_none());
        let mut record = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("acc-super-secret"),
                refresh_token: Some(SecretString::new("ref-super-secret")),
                expires_at_secs: Some(1_900_000_000),
                scopes: vec!["openid".into(), "chatgpt.tokens.use.direct".into()],
            },
        );
        record.client_id = Some("oaiapp_123".into());
        record.host_id = Some("host-uuid".into());
        record.label = Some("alice@example.com".into());

        let debug = format!("{record:?}");
        assert!(!debug.contains("acc-super-secret"));
        assert!(!debug.contains("ref-super-secret"));
        assert!(debug.contains("***"));

        store.upsert(&record)?;
        let loaded = store.get(&key)?.ok_or("missing stored record")?;
        assert_eq!(loaded.client_id.as_deref(), Some("oaiapp_123"));
        assert_eq!(loaded.access_token().expose(), "acc-super-secret");
        assert_eq!(
            loaded.refresh_token().map(|s| s.expose().to_owned()),
            Some("ref-super-secret".into())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(store.path())?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let summaries = store.list_summaries()?;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].label.as_deref(), Some("alice@example.com"));
        assert!(summaries[0].has_refresh_token);

        assert!(store.remove(&key)?);
        assert!(store.get(&key)?.is_none());
        assert!(!store.remove(&key)?);
        Ok(())
    }

    #[test]
    fn host_id_persists_and_normalizes_legacy_bare_uuid() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));

        let generated = store.host_id()?;
        assert!(generated.starts_with("urn:uuid:"));
        let uuid_part = generated
            .strip_prefix("urn:uuid:")
            .ok_or("missing urn:uuid prefix")?;
        uuid::Uuid::parse_str(uuid_part)?;
        assert_eq!(store.host_id()?, generated);

        let legacy_dir = tempfile::tempdir()?;
        let legacy_store = AuthStore::new(legacy_dir.path().join("auth.toml"));
        let mut record = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("acc"),
                refresh_token: None,
                expires_at_secs: None,
                scopes: Vec::new(),
            },
        );
        let bare = "4ff174d3-4d16-4703-a395-1032960eb5cb";
        record.host_id = Some(bare.to_owned());
        legacy_store.upsert(&record)?;

        let normalized = legacy_store.host_id()?;
        assert_eq!(normalized, format!("urn:uuid:{bare}"));
        assert_eq!(legacy_store.host_id()?, normalized);

        let device_id = store.device_id()?;
        uuid::Uuid::parse_str(&device_id)?;
        assert_eq!(store.device_id()?, device_id);
        assert_ne!(format!("urn:uuid:{device_id}"), generated);
        Ok(())
    }

    #[test]
    fn fingerprint_is_stable_and_hides_secret() {
        let s1 = SecretString::new("secret-token-a");
        let s2 = SecretString::new("secret-token-b");
        let f1 = token_fingerprint(&s1);
        let f2 = token_fingerprint(&s2);
        assert_eq!(f1.len(), 64);
        assert_eq!(f1, token_fingerprint(&s1));
        assert_ne!(f1, f2);
        assert!(!f1.contains("secret-token"));
    }

    #[test]
    fn conditional_replace_preserves_logout_and_new_login() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, "default");
        let expected = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("old-access"),
                refresh_token: Some(SecretString::new("old-refresh")),
                expires_at_secs: Some(1),
                scopes: Vec::new(),
            },
        );
        let mut refreshed = expected.clone();
        refreshed.apply_tokens(TokenMaterial {
            access_token: SecretString::new("refreshed-access"),
            refresh_token: Some(SecretString::new("rotated-refresh")),
            expires_at_secs: Some(1_900_000_000),
            scopes: Vec::new(),
        });
        store.upsert(&expected)?;
        store.remove(&key)?;
        assert!(!store.replace_if_unchanged(&key, &expected, &refreshed)?);
        assert!(store.get(&key)?.is_none());

        let newer = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("new-login-access"),
                refresh_token: Some(SecretString::new("new-login-refresh")),
                expires_at_secs: Some(1_900_000_000),
                scopes: Vec::new(),
            },
        );
        store.upsert(&newer)?;
        assert!(!store.replace_if_unchanged(&key, &expected, &refreshed)?);
        assert_eq!(
            store
                .get(&key)?
                .ok_or("missing replacement login")?
                .access_token()
                .expose(),
            "new-login-access"
        );
        Ok(())
    }

    #[test]
    fn parse_error_does_not_echo_source_secrets() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, "default");
        std::fs::write(
            store.path(),
            "[accounts.\"open_ai_chat_gpt:default\"]\naccess_token = \"sentinel-secret\"\nbroken = [\n",
        )?;
        let err = store
            .get(&key)
            .err()
            .ok_or("expected parse error")?
            .to_string();
        assert!(!err.contains("sentinel-secret"));
        Ok(())
    }
}
