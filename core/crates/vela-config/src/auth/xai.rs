//! `xAI` Grok OAuth 2.0 Device Authorization Grant (`SuperGrok` / `X Premium+`) and refresh.

use reqwest::Client;
use tokio_util::sync::CancellationToken;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::OAuthScheme;

use super::device_flow::{
    DeviceAuthRequest, DeviceAuthorization, DevicePollRequest, VELA_USER_AGENT, extract_jwt_email,
    poll_for_token, refresh_oauth_token, request_device_code, resolve_scopes,
};
use super::providers::resolve_client_id;
use super::{AccountKey, AuthError, AuthRecord, TokenMaterial, now_epoch_secs};

/// Default `xAI` device authorization endpoint.
pub const DEFAULT_DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
/// Default `xAI` token polling and refresh endpoint.
pub const DEFAULT_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
/// Public `Grok` CLI OAuth client ID (overridable via [`CLIENT_ID_ENV`]).
pub const DEFAULT_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
/// Environment variable overriding [`DEFAULT_CLIENT_ID`].
pub const CLIENT_ID_ENV: &str = "VELA_XAI_CLIENT_ID";
/// Default scopes requested for `xAI` Grok subscription access.
pub const DEFAULT_SCOPES: &str = "openid profile email offline_access grok-cli:access api:access";

/// Configurable `xAI` OAuth endpoints (injectable for integration tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XaiEndpoints {
    /// Device code endpoint URL.
    pub device_code_url: String,
    /// Token polling and refresh endpoint URL.
    pub token_url: String,
    /// Effective OAuth `client_id`.
    pub client_id: String,
}

impl Default for XaiEndpoints {
    fn default() -> Self {
        Self {
            device_code_url: DEFAULT_DEVICE_CODE_URL.to_owned(),
            token_url: DEFAULT_TOKEN_URL.to_owned(),
            client_id: resolve_client_id(DEFAULT_CLIENT_ID, Some(CLIENT_ID_ENV)),
        }
    }
}

fn headers() -> Vec<(String, String)> {
    vec![("User-Agent".to_owned(), VELA_USER_AGENT.to_owned())]
}

/// Starts the `xAI` OAuth device authorization flow.
///
/// # Errors
///
/// Returns [`AuthError::Http`] or [`AuthError::Protocol`] if initiating the device code fails.
pub async fn start_device_auth(
    client: &Client,
    endpoints: &XaiEndpoints,
) -> Result<DeviceAuthorization, AuthError> {
    let extra = headers();
    request_device_code(
        client,
        &DeviceAuthRequest {
            url: &endpoints.device_code_url,
            client_id: &endpoints.client_id,
            scope: Some(DEFAULT_SCOPES),
            extra_headers: &extra,
            json_body: false,
        },
    )
    .await
}

/// Polls `xAI` until the user authorizes the device code and builds an [`AuthRecord`].
///
/// # Errors
///
/// Returns [`AuthError::Cancelled`], [`AuthError::Http`], or [`AuthError::Protocol`].
pub async fn poll_device_auth(
    client: &Client,
    endpoints: &XaiEndpoints,
    account: &str,
    auth: &DeviceAuthorization,
    cancel: &CancellationToken,
) -> Result<AuthRecord, AuthError> {
    let extra = headers();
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
    ensure_access_scope(&scopes, "account signed in without Grok API access")?;
    let mut record = AuthRecord::new(
        OAuthScheme::Xai,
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
    record.label = extract_jwt_email(tok.id_token.as_deref());
    Ok(record)
}

/// Refreshes an existing `xAI` OAuth record using its persisted `refresh_token`.
///
/// # Errors
///
/// Returns [`AuthError::ReauthRequired`] if no refresh token is stored or the grant is revoked,
/// or [`AuthError::Http`] / [`AuthError::Protocol`] on other failures.
pub async fn refresh_tokens(
    client: &Client,
    endpoints: &XaiEndpoints,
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
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.expose()),
        ("client_id", client_id),
    ];
    let resp = refresh_oauth_token(client, &endpoints.token_url, &form, &headers(), &key).await?;
    let scopes = resolve_scopes(resp.scope.as_deref(), &resp.access_token);
    ensure_access_scope(&scopes, "refreshed token no longer grants Grok API access")?;
    let mut updated = record.clone();
    updated.apply_tokens(TokenMaterial {
        access_token: SecretString::new(resp.access_token),
        refresh_token: resp.refresh_token.map(SecretString::new),
        expires_at_secs: resp
            .expires_in
            .map(|secs| now_epoch_secs().saturating_add(secs)),
        scopes,
    });
    if updated.label.is_none() {
        updated.label = extract_jwt_email(resp.id_token.as_deref());
    }
    Ok(updated)
}

fn ensure_access_scope(scopes: &[String], detail: &str) -> Result<(), AuthError> {
    if scopes.is_empty()
        || scopes
            .iter()
            .any(|s| s == "grok-cli:access" || s == "api:access")
    {
        return Ok(());
    }
    Err(AuthError::MissingScope {
        scope: "api:access",
        detail: detail.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    async fn spawn_token_server(
        status: StatusCode,
        body: &'static [u8],
    ) -> TestResult<(String, tokio::task::JoinHandle<String>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return String::new();
            };
            let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let cap_ref = std::sync::Arc::clone(&captured);
            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                let cap = std::sync::Arc::clone(&cap_ref);
                async move {
                    let req_body = req.into_body().collect().await?.to_bytes();
                    if let Ok(mut guard) = cap.lock() {
                        *guard = String::from_utf8_lossy(&req_body).into_owned();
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
            captured.lock().map_or_default(|g| g.clone())
        });
        Ok((format!("http://{addr}/token"), task))
    }

    #[tokio::test]
    async fn xai_refresh_rotates_tokens_and_maps_invalid_grant() -> TestResult {
        let (ok_url, server) = spawn_token_server(
            StatusCode::OK,
            br#"{"access_token":"xai-new","refresh_token":"xai-rt-2","expires_in":3600,"scope":"api:access"}"#,
        )
        .await?;
        let endpoints = XaiEndpoints {
            device_code_url: ok_url.clone(),
            token_url: ok_url,
            client_id: "xai-cid".to_owned(),
        };
        let mut record = AuthRecord::new(
            OAuthScheme::Xai,
            "default",
            TokenMaterial {
                access_token: SecretString::new("xai-old"),
                refresh_token: Some(SecretString::new("xai-rt-1")),
                expires_at_secs: Some(1),
                scopes: vec![],
            },
        );
        record.client_id = Some("xai-cid".to_owned());
        let refreshed = refresh_tokens(&Client::new(), &endpoints, &record).await?;
        assert_eq!(refreshed.access_token().expose(), "xai-new");
        assert_eq!(
            refreshed.refresh_token().map(|s| s.expose().to_owned()),
            Some("xai-rt-2".to_owned())
        );
        let form = server.await?;
        assert!(form.contains("client_id=xai-cid"));
        assert!(form.contains("grant_type=refresh_token"));

        let (bad_url, bad_server) =
            spawn_token_server(StatusCode::BAD_REQUEST, br#"{"error":"invalid_grant"}"#).await?;
        let bad_ep = XaiEndpoints {
            token_url: bad_url,
            ..endpoints
        };
        let err = refresh_tokens(&Client::new(), &bad_ep, &refreshed)
            .await
            .err()
            .ok_or("expected reauth error")?;
        let _ = bad_server.await;
        assert!(matches!(err, AuthError::ReauthRequired { .. }));
        Ok(())
    }

    #[test]
    fn scope_guard_allows_omitted_or_access_scopes_and_rejects_identity_only() {
        assert!(ensure_access_scope(&[], "missing").is_ok());
        assert!(ensure_access_scope(&["grok-cli:access".to_owned()], "missing").is_ok());
        assert!(ensure_access_scope(&["api:access".to_owned()], "missing").is_ok());
        assert!(matches!(
            ensure_access_scope(&["openid".to_owned(), "email".to_owned()], "missing"),
            Err(AuthError::MissingScope {
                scope: "api:access",
                ..
            })
        ));
    }
}
