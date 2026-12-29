//! `Kimi` Code CLI OAuth 2.0 Device Authorization Grant (`CN` and `Global`) and refresh.

use reqwest::Client;
use tokio_util::sync::CancellationToken;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::OAuthScheme;

use super::device_flow::{
    DeviceAuthRequest, DeviceAuthorization, DevicePollRequest, poll_for_token, refresh_oauth_token,
    request_device_code, resolve_scopes, sanitize_header_value,
};
use super::providers::resolve_client_id_with;
use super::{AccountKey, AuthError, AuthRecord, TokenMaterial, now_epoch_secs};
use crate::loader::EnvSource;

/// Default `Kimi` Code (China) OAuth host.
pub const DEFAULT_CN_OAUTH_HOST: &str = "https://auth.kimi.com";
/// Default `Kimi` Code (Global) OAuth host.
pub const DEFAULT_GLOBAL_OAUTH_HOST: &str = "https://auth.kimi.ai";
/// Public `Kimi` Code CLI OAuth client ID (overridable via [`CLIENT_ID_ENV`]).
pub const DEFAULT_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
/// Environment variable overriding [`DEFAULT_CLIENT_ID`].
pub const CLIENT_ID_ENV: &str = "VELA_KIMI_CODE_CLIENT_ID";
/// Required scope authorizing requests against a `Kimi` Code subscription.
pub const REQUIRED_SCOPE: &str = "kimi-code";
/// Environment variable overriding only the `Kimi` Code (China) OAuth host.
pub const CN_OAUTH_HOST_ENV: &str = "KIMI_CODE_CN_OAUTH_HOST";
/// Environment variable overriding only the `Kimi` Code (Global) OAuth host.
pub const GLOBAL_OAUTH_HOST_ENV: &str = "KIMI_CODE_GLOBAL_OAUTH_HOST";
/// Primary environment variable overriding the `Kimi` Code OAuth host.
pub const OAUTH_HOST_ENV: &str = "KIMI_CODE_OAUTH_HOST";
/// Secondary fallback environment variable overriding the `Kimi` Code OAuth host.
pub const OAUTH_HOST_FALLBACK_ENV: &str = "KIMI_OAUTH_HOST";
const KIMI_CLI_VERSION: &str = "1.39.0";
const KIMI_CLI_USER_AGENT: &str = "KimiCLI/1.39.0";
const META_DEVICE_ID: &str = "device_id";
const DEVICE_CODE_PATH: &str = "/api/oauth/device_authorization";
const TOKEN_PATH: &str = "/api/oauth/token";

/// Regional `Kimi` Code deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KimiRegion {
    /// Mainland China (`auth.kimi.com` / `api.kimi.com/coding/v1`).
    Cn,
    /// International (`auth.kimi.ai` / `api.kimi.ai/coding/v1`).
    Global,
}

impl KimiRegion {
    /// Resolves the region corresponding to `scheme`.
    #[must_use]
    pub const fn from_scheme(scheme: OAuthScheme) -> Option<Self> {
        match scheme {
            OAuthScheme::KimiCodeCn => Some(Self::Cn),
            OAuthScheme::KimiCodeGlobal => Some(Self::Global),
            _ => None,
        }
    }

    /// Returns the persisted [`OAuthScheme`] for this region.
    #[must_use]
    pub const fn scheme(self) -> OAuthScheme {
        match self {
            Self::Cn => OAuthScheme::KimiCodeCn,
            Self::Global => OAuthScheme::KimiCodeGlobal,
        }
    }

    /// Default HTTPS OAuth host for this region.
    #[must_use]
    pub const fn default_oauth_host(self) -> &'static str {
        match self {
            Self::Cn => DEFAULT_CN_OAUTH_HOST,
            Self::Global => DEFAULT_GLOBAL_OAUTH_HOST,
        }
    }
}

/// Configurable `Kimi` Code OAuth endpoints (injectable for integration tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KimiEndpoints {
    /// Deployment region controlling the stored [`OAuthScheme`].
    pub region: KimiRegion,
    /// Device authorization endpoint URL.
    pub device_code_url: String,
    /// Token polling and refresh endpoint URL.
    pub token_url: String,
    /// Effective OAuth `client_id`.
    pub client_id: String,
}

impl KimiEndpoints {
    /// Builds default endpoints for `region`, applying environment overrides when valid.
    #[must_use]
    pub fn for_region(region: KimiRegion) -> Self {
        Self::for_region_with_env(region, &crate::ProcessEnv)
    }

    /// Builds endpoints for `region` using an injectable [`EnvSource`].
    #[must_use]
    pub fn for_region_with_env(region: KimiRegion, env: &dyn EnvSource) -> Self {
        let host = resolve_oauth_host(region, env);
        let base = host.trim_end_matches('/');
        Self {
            region,
            device_code_url: format!("{base}{DEVICE_CODE_PATH}"),
            token_url: format!("{base}{TOKEN_PATH}"),
            client_id: resolve_client_id_with(DEFAULT_CLIENT_ID, Some(CLIENT_ID_ENV), env),
        }
    }

    /// Returns default endpoints resolved from the process environment (CN when called directly).
    #[must_use]
    pub fn default_cn() -> Self {
        Self::for_region(KimiRegion::Cn)
    }

    /// Returns default Global endpoints resolved from the process environment.
    #[must_use]
    pub fn default_global() -> Self {
        Self::for_region(KimiRegion::Global)
    }
}

fn resolve_oauth_host(region: KimiRegion, env: &dyn EnvSource) -> String {
    let region_var = match region {
        KimiRegion::Cn => CN_OAUTH_HOST_ENV,
        KimiRegion::Global => GLOBAL_OAUTH_HOST_ENV,
    };
    if let Some(raw) = env.get_var(region_var)
        && is_safe_oauth_host(&raw)
    {
        return raw.trim().to_owned();
    }
    for var in [OAUTH_HOST_ENV, OAUTH_HOST_FALLBACK_ENV] {
        if let Some(raw) = env.get_var(var)
            && is_safe_oauth_host(&raw)
        {
            if is_opposite_region_host(region, &raw) {
                tracing::warn!(
                    env_var = var,
                    region_env_var = region_var,
                    ?region,
                    "ignoring cross-region Kimi OAuth host override"
                );
                continue;
            }
            return raw.trim().to_owned();
        }
    }
    region.default_oauth_host().to_owned()
}

fn is_opposite_region_host(region: KimiRegion, raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    match region {
        KimiRegion::Cn => host == "kimi.ai" || host.ends_with(".kimi.ai"),
        KimiRegion::Global => host == "kimi.com" || host.ends_with(".kimi.com"),
    }
}

fn is_safe_oauth_host(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Builds the ASCII-sanitized `X-Msh-*` metadata headers required by `Kimi` Code.
#[must_use]
pub fn msh_headers(device_id: &str) -> Vec<(String, String)> {
    let device_name = resolve_device_name();
    let model = sanitize_header_value(&format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let os_ver = sanitize_header_value(std::env::consts::OS);
    let safe_device_id = sanitize_header_value(device_id);
    vec![
        ("User-Agent".to_owned(), KIMI_CLI_USER_AGENT.to_owned()),
        ("X-Msh-Platform".to_owned(), "kimi_cli".to_owned()),
        ("X-Msh-Version".to_owned(), KIMI_CLI_VERSION.to_owned()),
        ("X-Msh-Device-Name".to_owned(), device_name),
        ("X-Msh-Device-Model".to_owned(), model),
        ("X-Msh-Os-Version".to_owned(), os_ver),
        ("X-Msh-Device-Id".to_owned(), safe_device_id),
    ]
}

fn resolve_device_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| {
            #[cfg(unix)]
            {
                std::fs::read_to_string("/etc/hostname").ok()
            }
            #[cfg(not(unix))]
            {
                None
            }
        })
        .unwrap_or_default();
    let sanitized = sanitize_header_value(&raw);
    if sanitized.is_empty() {
        "vela".to_owned()
    } else {
        sanitized
    }
}

/// Returns inference headers populated with the account's persisted `device_id`.
#[must_use]
pub fn inference_headers(record: &AuthRecord) -> Vec<(String, String)> {
    let device_id = record
        .metadata
        .get(META_DEVICE_ID)
        .map_or("vela", String::as_str);
    msh_headers(device_id)
}

/// Starts the `Kimi` Code OAuth device authorization flow.
///
/// # Errors
///
/// Returns [`AuthError::Http`] or [`AuthError::Protocol`] if initiating the device code fails.
pub async fn start_device_auth(
    client: &Client,
    endpoints: &KimiEndpoints,
    device_id: &str,
) -> Result<DeviceAuthorization, AuthError> {
    let extra = msh_headers(device_id);
    request_device_code(
        client,
        &DeviceAuthRequest {
            url: &endpoints.device_code_url,
            client_id: &endpoints.client_id,
            scope: Some("kimi-code"),
            extra_headers: &extra,
            json_body: false,
        },
    )
    .await
}

/// Polls `Kimi` Code until the user authorizes the device code and builds an [`AuthRecord`].
///
/// # Errors
///
/// Returns [`AuthError::Cancelled`], [`AuthError::Http`], or [`AuthError::Protocol`].
pub async fn poll_device_auth(
    client: &Client,
    endpoints: &KimiEndpoints,
    (account, device_id): (&str, &str),
    auth: &DeviceAuthorization,
    cancel: &CancellationToken,
) -> Result<AuthRecord, AuthError> {
    let extra = msh_headers(device_id);
    let tok = poll_for_token(
        client,
        &DevicePollRequest {
            url: &endpoints.token_url,
            client_id: &endpoints.client_id,
            device_code: auth.device_code(),
            extra_headers: &extra,
            json_body: false,
        },
        auth.interval_secs,
        auth.expires_in_secs,
        cancel,
    )
    .await?;

    let scopes = resolve_scopes(tok.scope.as_deref(), &tok.access_token);
    if !scopes.is_empty() && !scopes.iter().any(|s| s == REQUIRED_SCOPE) {
        return Err(AuthError::MissingScope {
            scope: REQUIRED_SCOPE,
            detail: "account signed in without Kimi Code plan access".to_owned(),
        });
    }
    let mut record = AuthRecord::new(
        endpoints.region.scheme(),
        account,
        TokenMaterial {
            access_token: SecretString::new(tok.access_token),
            refresh_token: tok.refresh_token.map(SecretString::new),
            expires_at_secs: tok
                .expires_in
                .map(|secs| now_epoch_secs().saturating_add(secs)),
            scopes,
        },
    );
    record.client_id = Some(endpoints.client_id.clone());
    record
        .metadata
        .insert(META_DEVICE_ID.to_owned(), device_id.to_owned());
    Ok(record)
}

/// Refreshes an existing `Kimi` Code OAuth record using its persisted `refresh_token`.
///
/// # Errors
///
/// Returns [`AuthError::ReauthRequired`] if no refresh token is stored or the grant is revoked,
/// or [`AuthError::Http`] / [`AuthError::Protocol`] on other failures.
pub async fn refresh_tokens(
    client: &Client,
    endpoints: &KimiEndpoints,
    record: &AuthRecord,
) -> Result<AuthRecord, AuthError> {
    let key = AccountKey::new(record.scheme, record.account.clone());
    let refresh = record
        .refresh_token()
        .ok_or_else(|| AuthError::ReauthRequired {
            key: key.to_string(),
            reason: "no refresh token stored".to_owned(),
        })?;
    let client_id = record
        .client_id
        .as_deref()
        .unwrap_or(endpoints.client_id.as_str());
    let extra = inference_headers(record);
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.expose()),
        ("client_id", client_id),
    ];
    let resp = refresh_oauth_token(client, &endpoints.token_url, &form, &extra, &key).await?;
    let scopes = resolve_scopes(resp.scope.as_deref(), &resp.access_token);
    if !scopes.is_empty() && !scopes.iter().any(|s| s == REQUIRED_SCOPE) {
        return Err(AuthError::MissingScope {
            scope: REQUIRED_SCOPE,
            detail: "refreshed token no longer grants Kimi Code plan access".to_owned(),
        });
    }
    let mut updated = record.clone();
    updated.apply_tokens(TokenMaterial {
        access_token: SecretString::new(resp.access_token),
        refresh_token: resp.refresh_token.map(SecretString::new),
        expires_at_secs: resp
            .expires_in
            .map(|secs| now_epoch_secs().saturating_add(secs)),
        scopes,
    });
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MapEnv;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn env_overrides_validate_https_host_and_client_id() {
        let env = MapEnv::new()
            .with_var(OAUTH_HOST_ENV, "http://insecure.example")
            .with_var(OAUTH_HOST_FALLBACK_ENV, "https://custom.kimi.example/")
            .with_var(CLIENT_ID_ENV, "custom-kimi-cid");
        let ep = KimiEndpoints::for_region_with_env(KimiRegion::Cn, &env);
        assert_eq!(
            ep.device_code_url,
            "https://custom.kimi.example/api/oauth/device_authorization"
        );
        assert_eq!(ep.client_id, "custom-kimi-cid");

        let default_global = KimiEndpoints::for_region_with_env(KimiRegion::Global, &MapEnv::new());
        assert_eq!(
            default_global.token_url,
            "https://auth.kimi.ai/api/oauth/token"
        );
        assert_eq!(default_global.client_id, DEFAULT_CLIENT_ID);

        // A global host override pointing at the opposite region must not cross-contaminate logins.
        let global_env = MapEnv::new().with_var(OAUTH_HOST_ENV, "https://auth.kimi.ai");
        let cn = KimiEndpoints::for_region_with_env(KimiRegion::Cn, &global_env);
        assert_eq!(cn.token_url, "https://auth.kimi.com/api/oauth/token");

        let cn_env = MapEnv::new().with_var(OAUTH_HOST_ENV, "https://auth.kimi.com");
        let global = KimiEndpoints::for_region_with_env(KimiRegion::Global, &cn_env);
        assert_eq!(global.token_url, "https://auth.kimi.ai/api/oauth/token");

        let scoped_env = MapEnv::new()
            .with_var(OAUTH_HOST_ENV, "https://auth.kimi.ai")
            .with_var(CN_OAUTH_HOST_ENV, "https://cn-proxy.example/");
        let cn_scoped = KimiEndpoints::for_region_with_env(KimiRegion::Cn, &scoped_env);
        assert_eq!(
            cn_scoped.token_url,
            "https://cn-proxy.example/api/oauth/token"
        );
    }

    #[test]
    fn msh_headers_are_ascii_safe_and_include_device_id() {
        let headers = msh_headers("dev-#123\n");
        for (name, val) in &headers {
            assert!(val.is_ascii(), "{name} not ascii");
            assert!(!val.contains('#'), "{name} contains #");
        }
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "X-Msh-Device-Id" && v == "dev-123")
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "X-Msh-Platform" && v == "kimi_cli")
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "User-Agent" && v == KIMI_CLI_USER_AGENT)
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "X-Msh-Version" && v == KIMI_CLI_VERSION)
        );
    }

    #[tokio::test]
    async fn kimi_refresh_sends_msh_headers_and_preserves_device_id() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return None;
            };
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
            let cap_ref = std::sync::Arc::clone(&captured);
            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                let cap = std::sync::Arc::clone(&cap_ref);
                async move {
                    let dev = req
                        .headers()
                        .get("x-msh-device-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if let Ok(mut guard) = cap.lock() {
                        *guard = dev;
                    }
                    let _ = req.into_body().collect().await?;
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(
                        br#"{"access_token":"kimi-new","refresh_token":"kimi-rt-2","expires_in":900,"scope":"kimi-code"}"#,
                    ))))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
            captured.lock().ok().and_then(|g| g.clone())
        });

        let endpoints = KimiEndpoints {
            region: KimiRegion::Global,
            device_code_url: format!("http://{addr}/device"),
            token_url: format!("http://{addr}/token"),
            client_id: "kimi-cid".to_owned(),
        };
        let mut record = AuthRecord::new(
            OAuthScheme::KimiCodeGlobal,
            "work",
            TokenMaterial {
                access_token: SecretString::new("kimi-old"),
                refresh_token: Some(SecretString::new("kimi-rt-1")),
                expires_at_secs: Some(1),
                scopes: vec!["kimi-code".to_owned()],
            },
        );
        record
            .metadata
            .insert(META_DEVICE_ID.to_owned(), "uuid-42".to_owned());
        let refreshed = refresh_tokens(&Client::new(), &endpoints, &record).await?;
        let seen_device = server.await?;
        assert_eq!(seen_device.as_deref(), Some("uuid-42"));
        assert_eq!(refreshed.access_token().expose(), "kimi-new");
        assert_eq!(
            refreshed.metadata.get(META_DEVICE_ID).map(String::as_str),
            Some("uuid-42")
        );
        Ok(())
    }
}
