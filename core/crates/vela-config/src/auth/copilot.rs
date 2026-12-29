//! `GitHub` Copilot OAuth 2.0 Device Flow and two-stage Copilot session token exchange.

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::{OAuthScheme, oauth_base_url_allowed};

use super::device_flow::{
    DeviceAuthRequest, DeviceAuthorization, DevicePollRequest, poll_for_token, request_device_code,
    split_scopes,
};
use super::providers::resolve_client_id;
use super::{AccountKey, AuthError, AuthRecord, TokenMaterial, now_epoch_secs};

/// Default `GitHub` OAuth device authorization endpoint.
pub const DEFAULT_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
/// Default `GitHub` OAuth access token polling endpoint.
pub const DEFAULT_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// Default `GitHub` Copilot session token exchange endpoint.
pub const DEFAULT_COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
/// Public `VS Code` / `GitHub` Copilot OAuth client ID (overridable via [`CLIENT_ID_ENV`]).
pub const DEFAULT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
/// Environment variable overriding [`DEFAULT_CLIENT_ID`].
pub const CLIENT_ID_ENV: &str = "VELA_GITHUB_COPILOT_CLIENT_ID";
/// Minimal scope required for Copilot device authorization.
pub const DEFAULT_SCOPES: &str = "read:user";

const EDITOR_VERSION: &str = "vscode/1.99.0";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.26.7";
const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.26.7";
const COPILOT_INTEGRATION_ID: &str = "vscode-chat";
const OPENAI_INTENT: &str = "conversation-panel";
const GITHUB_API_VERSION: &str = "2025-04-01";

/// Configurable `GitHub` Copilot OAuth endpoints (injectable for integration tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotEndpoints {
    /// Device code endpoint URL.
    pub device_code_url: String,
    /// `GitHub` OAuth polling endpoint URL.
    pub access_token_url: String,
    /// Copilot short-lived session token exchange endpoint URL.
    pub copilot_token_url: String,
    /// Effective OAuth `client_id`.
    pub client_id: String,
}

impl Default for CopilotEndpoints {
    fn default() -> Self {
        Self {
            device_code_url: DEFAULT_DEVICE_CODE_URL.to_owned(),
            access_token_url: DEFAULT_ACCESS_TOKEN_URL.to_owned(),
            copilot_token_url: DEFAULT_COPILOT_TOKEN_URL.to_owned(),
            client_id: resolve_client_id(DEFAULT_CLIENT_ID, Some(CLIENT_ID_ENV)),
        }
    }
}

/// Headers attached to Copilot inference requests alongside `Authorization: Bearer`.
#[must_use]
pub fn inference_headers() -> Vec<(String, String)> {
    vec![
        ("User-Agent".to_owned(), COPILOT_USER_AGENT.to_owned()),
        ("Editor-Version".to_owned(), EDITOR_VERSION.to_owned()),
        (
            "Editor-Plugin-Version".to_owned(),
            EDITOR_PLUGIN_VERSION.to_owned(),
        ),
        (
            "Copilot-Integration-Id".to_owned(),
            COPILOT_INTEGRATION_ID.to_owned(),
        ),
        ("Openai-Intent".to_owned(), OPENAI_INTENT.to_owned()),
    ]
}

fn exchange_headers() -> Vec<(String, String)> {
    let mut headers = inference_headers();
    headers.push(("Accept".to_owned(), "application/json".to_owned()));
    headers.push((
        "X-GitHub-Api-Version".to_owned(),
        GITHUB_API_VERSION.to_owned(),
    ));
    headers
}

#[derive(Deserialize)]
struct CopilotTokenResponse {
    token: String,
    expires_at: Option<u64>,
    refresh_in: Option<u64>,
    endpoints: Option<CopilotApiEndpoints>,
}

#[derive(Deserialize)]
struct CopilotApiEndpoints {
    api: Option<String>,
}

/// Starts the `GitHub` OAuth device authorization flow for Copilot.
///
/// # Errors
///
/// Returns [`AuthError::Http`] or [`AuthError::Protocol`] if initiating the device code fails.
pub async fn start_device_auth(
    client: &Client,
    endpoints: &CopilotEndpoints,
) -> Result<DeviceAuthorization, AuthError> {
    let extra = vec![("User-Agent".to_owned(), COPILOT_USER_AGENT.to_owned())];
    request_device_code(
        client,
        &DeviceAuthRequest {
            url: &endpoints.device_code_url,
            client_id: &endpoints.client_id,
            scope: Some(DEFAULT_SCOPES),
            extra_headers: &extra,
            json_body: true,
        },
    )
    .await
}

/// Polls `GitHub` for the primary OAuth token (`ghu_*`), exchanges it for a short-lived Copilot
/// session token, and builds an [`AuthRecord`].
///
/// The primary `GitHub` token is stored in `refresh_token` so subsequent refreshes can exchange it
/// for a new Copilot session token without prompting the user again.
///
/// # Errors
///
/// Returns [`AuthError::Cancelled`], [`AuthError::ReauthRequired`], [`AuthError::Http`],
/// or [`AuthError::Protocol`].
pub async fn poll_and_exchange(
    client: &Client,
    endpoints: &CopilotEndpoints,
    account: &str,
    auth: &DeviceAuthorization,
    cancel: &CancellationToken,
) -> Result<AuthRecord, AuthError> {
    let extra = vec![("User-Agent".to_owned(), COPILOT_USER_AGENT.to_owned())];
    let gh_tok = poll_for_token(
        client,
        &DevicePollRequest {
            url: &endpoints.access_token_url,
            client_id: &endpoints.client_id,
            device_code: auth.device_code(),
            extra_headers: &extra,
            json_body: true,
        },
        auth.interval_secs,
        auth.expires_in_secs,
        cancel,
    )
    .await?;

    let key = AccountKey::new(OAuthScheme::GitHubCopilot, account);
    let session = exchange_copilot_token(
        client,
        &endpoints.copilot_token_url,
        &gh_tok.access_token,
        &key,
    )
    .await?;
    let expires_at_secs = session_expiry(&session);
    let api_base_url = approved_api_base_url(session.endpoints.as_ref());
    let mut record = AuthRecord::new(
        OAuthScheme::GitHubCopilot,
        account,
        TokenMaterial {
            access_token: SecretString::new(session.token),
            refresh_token: Some(SecretString::new(gh_tok.access_token)),
            expires_at_secs,
            scopes: split_scopes(gh_tok.scope.as_deref()),
        },
    );
    record.client_id = Some(endpoints.client_id.clone());
    record.api_base_url = api_base_url;
    Ok(record)
}

/// Exchanges the stored primary `GitHub` OAuth token for a fresh short-lived Copilot session token.
///
/// # Errors
///
/// Returns [`AuthError::ReauthRequired`] if the primary token is missing or rejected with HTTP 401,
/// [`AuthError::Protocol`] if the account lacks Copilot entitlement (HTTP 403/404) or returns
/// malformed data, or [`AuthError::Http`] on other failures.
pub async fn refresh_tokens(
    client: &Client,
    endpoints: &CopilotEndpoints,
    record: &AuthRecord,
) -> Result<AuthRecord, AuthError> {
    let key = AccountKey::new(record.scheme, record.account.clone());
    let github_token = record
        .refresh_token()
        .ok_or_else(|| AuthError::ReauthRequired {
            key: key.to_string(),
            reason: "no GitHub OAuth token stored".to_owned(),
        })?;
    let session = exchange_copilot_token(
        client,
        &endpoints.copilot_token_url,
        github_token.expose(),
        &key,
    )
    .await?;
    let expires_at_secs = session_expiry(&session);
    let api_base_url = approved_api_base_url(session.endpoints.as_ref());
    let mut updated = record.clone();
    updated.apply_tokens(TokenMaterial {
        access_token: SecretString::new(session.token),
        refresh_token: None,
        expires_at_secs,
        scopes: Vec::new(),
    });
    if let Some(api_url) = api_base_url {
        updated.api_base_url = Some(api_url);
    }
    Ok(updated)
}

async fn exchange_copilot_token(
    client: &Client,
    exchange_url: &str,
    github_token: &str,
    key: &AccountKey,
) -> Result<CopilotTokenResponse, AuthError> {
    let mut req = client
        .get(exchange_url)
        .header("Authorization", format!("token {github_token}"));
    for (name, val) in exchange_headers() {
        req = req.header(name, val);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| AuthError::Http(format!("GitHub Copilot token exchange failed: {err}")))?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err(AuthError::ReauthRequired {
            key: key.to_string(),
            reason: "HTTP 401".to_owned(),
        });
    }
    if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
        return Err(AuthError::Protocol(format!(
            "GitHub account lacks Copilot access or entitlement (HTTP {}); verify your Copilot subscription or organization policy",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(AuthError::Http(format!(
            "GitHub Copilot token exchange returned HTTP {}",
            status.as_u16()
        )));
    }
    let parsed: CopilotTokenResponse = resp
        .json()
        .await
        .map_err(|err| AuthError::Protocol(format!("invalid Copilot token response: {err}")))?;
    if parsed.token.trim().is_empty() {
        return Err(AuthError::Protocol(
            "GitHub Copilot token response contained an empty token".to_owned(),
        ));
    }
    Ok(parsed)
}

fn session_expiry(resp: &CopilotTokenResponse) -> Option<u64> {
    resp.expires_at.or_else(|| {
        resp.refresh_in
            .map(|secs| now_epoch_secs().saturating_add(secs))
    })
}

fn approved_api_base_url(endpoints: Option<&CopilotApiEndpoints>) -> Option<String> {
    let raw = endpoints?.api.as_deref()?.trim().trim_end_matches('/');
    if raw.is_empty() {
        return None;
    }
    if oauth_base_url_allowed(OAuthScheme::GitHubCopilot, raw) {
        return Some(raw.to_owned());
    }
    let host = reqwest::Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "<invalid>".to_owned());
    tracing::warn!(
        host = %host,
        "ignoring unapproved GitHub Copilot API endpoint returned by token exchange"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn approved_api_base_url_rejects_untrusted_hosts() {
        assert_eq!(
            approved_api_base_url(Some(&CopilotApiEndpoints {
                api: Some("https://api.business.githubcopilot.com/".to_owned()),
            })),
            Some("https://api.business.githubcopilot.com".to_owned())
        );
        assert!(
            approved_api_base_url(Some(&CopilotApiEndpoints {
                api: Some("https://evil.example.com".to_owned()),
            }))
            .is_none()
        );
    }

    async fn spawn_status_server(
        status: StatusCode,
        body: &'static [u8],
    ) -> TestResult<(String, tokio::task::JoinHandle<Option<String>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return None;
            };
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
            let cap_ref = std::sync::Arc::clone(&captured);
            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                let cap = std::sync::Arc::clone(&cap_ref);
                async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if let Ok(mut guard) = cap.lock() {
                        *guard = auth;
                    }
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(status)
                            .body(Full::new(Bytes::from_static(body)))
                            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
            captured.lock().ok().and_then(|g| g.clone())
        });
        Ok((format!("http://{addr}/copilot"), task))
    }

    #[tokio::test]
    async fn refresh_exchanges_github_token_updates_endpoint_and_maps_401_vs_403() -> TestResult {
        let (ok_url, server) = spawn_status_server(
            StatusCode::OK,
            br#"{"token":"tid=fresh","expires_at":1999999999,"endpoints":{"api":"https://api.business.githubcopilot.com"}}"#,
        )
        .await?;
        let endpoints = CopilotEndpoints {
            device_code_url: ok_url.clone(),
            access_token_url: ok_url.clone(),
            copilot_token_url: ok_url,
            client_id: "cid".to_owned(),
        };
        let record = AuthRecord::new(
            OAuthScheme::GitHubCopilot,
            "default",
            TokenMaterial {
                access_token: SecretString::new("tid=old"),
                refresh_token: Some(SecretString::new("ghu_primary")),
                expires_at_secs: Some(1),
                scopes: vec!["read:user".to_owned()],
            },
        );
        let refreshed = refresh_tokens(&Client::new(), &endpoints, &record).await?;
        assert_eq!(server.await?.as_deref(), Some("token ghu_primary"));
        assert_eq!(refreshed.access_token().expose(), "tid=fresh");
        assert_eq!(
            refreshed.refresh_token().map(|s| s.expose().to_owned()),
            Some("ghu_primary".to_owned())
        );
        assert_eq!(
            refreshed.api_base_url.as_deref(),
            Some("https://api.business.githubcopilot.com")
        );

        let (unauth_url, unauth_server) =
            spawn_status_server(StatusCode::UNAUTHORIZED, b"").await?;
        let unauth_ep = CopilotEndpoints {
            copilot_token_url: unauth_url,
            ..endpoints.clone()
        };
        let err = refresh_tokens(&Client::new(), &unauth_ep, &refreshed)
            .await
            .err()
            .ok_or("expected reauth error on 401")?;
        let _ = unauth_server.await;
        assert!(matches!(err, AuthError::ReauthRequired { .. }));

        let (deny_url, deny_server) = spawn_status_server(StatusCode::FORBIDDEN, b"").await?;
        let deny_ep = CopilotEndpoints {
            copilot_token_url: deny_url,
            ..endpoints
        };
        let err = refresh_tokens(&Client::new(), &deny_ep, &refreshed)
            .await
            .err()
            .ok_or("expected entitlement error on 403")?;
        let _ = deny_server.await;
        assert!(matches!(err, AuthError::Protocol(_)));
        assert!(err.to_string().contains("entitlement"));
        Ok(())
    }
}
