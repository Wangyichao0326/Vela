//! Generic RFC 8628 OAuth 2.0 Device Authorization Grant helpers and shared token utilities.

use std::fmt;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{AccountKey, AuthError};

const DEFAULT_INTERVAL_SECS: u64 = 5;
const DEFAULT_EXPIRES_IN_SECS: u64 = 600;
const MAX_POLL_INTERVAL_SECS: u64 = 30;
const SLOW_DOWN_STEP_SECS: u64 = 5;
const MAX_CONSECUTIVE_TRANSIENT_ERRORS: usize = 5;

/// Default `User-Agent` value sent by Vela OAuth requests.
pub const VELA_USER_AGENT: &str = concat!("Vela/", env!("CARGO_PKG_VERSION"));

/// Device authorization challenge returned by the provider's device code endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    device_code: String,
    /// Short code displayed to the user for manual entry.
    pub user_code: String,
    /// Verification page URL to open in a browser.
    pub verification_uri: String,
    /// Optional verification URL with `user_code` already embedded.
    pub verification_uri_complete: Option<String>,
    /// Lifetime of the pending device authorization in seconds.
    pub expires_in_secs: u64,
    /// Minimum polling interval in seconds.
    pub interval_secs: u64,
}

impl DeviceAuthorization {
    /// Returns the raw `device_code` used when polling the token endpoint.
    #[must_use]
    pub fn device_code(&self) -> &str {
        &self.device_code
    }

    /// Preferred browser URL (`verification_uri_complete` when supplied).
    #[must_use]
    pub fn open_url(&self) -> &str {
        self.verification_uri_complete
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.verification_uri)
    }
}

impl fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceAuthorization")
            .field("device_code", &"***")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("verification_uri_complete", &self.verification_uri_complete)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("interval_secs", &self.interval_secs)
            .finish()
    }
}

/// Token response returned by OAuth device polling or refresh endpoints.
#[derive(Clone, Deserialize)]
pub struct DeviceTokenResponse {
    /// Bearer access token (or primary GitHub OAuth token in Copilot's stage 1).
    pub access_token: String,
    /// Optional refresh token for rotation.
    pub refresh_token: Option<String>,
    /// Optional ID token containing user identity claims.
    pub id_token: Option<String>,
    /// Optional token lifetime in seconds.
    pub expires_in: Option<u64>,
    /// Optional granted scope string.
    pub scope: Option<String>,
}

impl fmt::Debug for DeviceTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceTokenResponse")
            .field("access_token", &"***")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("id_token", &self.id_token.as_ref().map(|_| "***"))
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Parameters for initiating an RFC 8628 device authorization request.
#[derive(Debug, Clone)]
pub struct DeviceAuthRequest<'a> {
    /// Device code endpoint URL.
    pub url: &'a str,
    /// OAuth public `client_id`.
    pub client_id: &'a str,
    /// Optional space-delimited scope list.
    pub scope: Option<&'a str>,
    /// Additional HTTP headers required by the provider.
    pub extra_headers: &'a [(String, String)],
    /// Whether to encode the request body as JSON instead of `x-www-form-urlencoded`.
    pub json_body: bool,
}

/// Parameters for polling an RFC 8628 token endpoint.
#[derive(Clone)]
pub struct DevicePollRequest<'a> {
    /// Token endpoint URL.
    pub url: &'a str,
    /// OAuth public `client_id`.
    pub client_id: &'a str,
    /// `device_code` issued by [`request_device_code`].
    pub device_code: &'a str,
    /// Additional HTTP headers required by the provider.
    pub extra_headers: &'a [(String, String)],
    /// Whether to encode the request body as JSON instead of `x-www-form-urlencoded`.
    pub json_body: bool,
}

impl fmt::Debug for DevicePollRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DevicePollRequest")
            .field("url", &self.url)
            .field("client_id", &self.client_id)
            .field("device_code", &"***")
            .field("json_body", &self.json_body)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawDeviceCodeResponse {
    device_code: Option<String>,
    user_code: Option<String>,
    verification_uri: Option<String>,
    verification_url: Option<String>,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OAuthErrorField {
    Code(String),
    Nested {
        code: Option<String>,
        #[serde(rename = "type")]
        error_type: Option<String>,
    },
}

#[derive(Deserialize)]
struct RawOAuthErrorBody {
    error: Option<OAuthErrorField>,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct RawTokenEnvelope {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    interval: Option<u64>,
    error: Option<OAuthErrorField>,
}

/// Requests a `device_code` and `user_code` from an RFC 8628 endpoint.
///
/// # Errors
///
/// Returns [`AuthError::Http`] on transport/non-2xx failures or [`AuthError::Protocol`]
/// if required fields are missing or malformed.
pub async fn request_device_code(
    client: &Client,
    req: &DeviceAuthRequest<'_>,
) -> Result<DeviceAuthorization, AuthError> {
    let mut pairs = vec![("client_id", req.client_id)];
    if let Some(scope) = req.scope.filter(|s| !s.trim().is_empty()) {
        pairs.push(("scope", scope));
    }
    let builder = build_oauth_post(client, req.url, &pairs, req.extra_headers, req.json_body);
    let resp = builder
        .send()
        .await
        .map_err(|err| AuthError::Http(format!("device authorization request failed: {err}")))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let code = parse_error_code(&body);
        return Err(AuthError::Http(format!(
            "device authorization returned HTTP {}: {code}",
            status.as_u16()
        )));
    }
    let parsed: RawDeviceCodeResponse = resp
        .json()
        .await
        .map_err(|err| AuthError::Protocol(format!("invalid device code response: {err}")))?;
    let device_code = parsed
        .device_code
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AuthError::Protocol("missing `device_code` in response".to_owned()))?;
    let user_code = parsed
        .user_code
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AuthError::Protocol("missing `user_code` in response".to_owned()))?;
    let verification_uri = parsed
        .verification_uri
        .or(parsed.verification_url)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AuthError::Protocol("missing `verification_uri` in response".to_owned()))?;
    Ok(DeviceAuthorization {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete: parsed
            .verification_uri_complete
            .filter(|s| !s.trim().is_empty()),
        expires_in_secs: parsed.expires_in.unwrap_or(DEFAULT_EXPIRES_IN_SECS).max(30),
        interval_secs: parsed.interval.unwrap_or(DEFAULT_INTERVAL_SECS).max(1),
    })
}

/// Polls an RFC 8628 token endpoint until authorization completes, expires, or is cancelled.
///
/// Handles both HTTP 400 error responses (standard RFC 8628) and HTTP 200 JSON error bodies
/// (used by `GitHub` OAuth).
///
/// # Errors
///
/// Returns [`AuthError::Cancelled`] on cancellation, [`AuthError::Protocol`] on expiration/denial
/// or malformed payloads, and [`AuthError::Http`] on unexpected HTTP/transport failures.
pub async fn poll_for_token(
    client: &Client,
    req: &DevicePollRequest<'_>,
    initial_interval_secs: u64,
    expires_in_secs: u64,
    cancel: &CancellationToken,
) -> Result<DeviceTokenResponse, AuthError> {
    let deadline = Instant::now() + Duration::from_secs(expires_in_secs.max(1));
    let mut interval = Duration::from_secs(initial_interval_secs.max(1));
    let mut consecutive_transient = 0usize;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AuthError::Protocol(
                "device authorization expired before completion".to_owned(),
            ));
        }
        let sleep_for = interval.min(remaining);
        tokio::select! {
            () = cancel.cancelled() => return Err(AuthError::Cancelled),
            () = tokio::time::sleep(sleep_for) => {}
        }
        if Instant::now() >= deadline {
            return Err(AuthError::Protocol(
                "device authorization expired before completion".to_owned(),
            ));
        }
        match poll_once(client, req, cancel).await? {
            PollStep::Done(tok) => return Ok(tok),
            PollStep::Pending => consecutive_transient = 0,
            PollStep::SlowDown(server_interval) => {
                consecutive_transient = 0;
                interval = next_slow_down_interval(interval, server_interval);
            }
            PollStep::Transient(msg) => {
                consecutive_transient += 1;
                if consecutive_transient >= MAX_CONSECUTIVE_TRANSIENT_ERRORS {
                    return Err(AuthError::Http(msg));
                }
            }
        }
    }
}

fn next_slow_down_interval(current: Duration, server_interval: Option<u64>) -> Duration {
    let max_interval = Duration::from_secs(MAX_POLL_INTERVAL_SECS);
    if let Some(secs) = server_interval.filter(|&s| s > 0) {
        return current.max(Duration::from_secs(secs)).min(max_interval);
    }
    (current + Duration::from_secs(SLOW_DOWN_STEP_SECS)).min(max_interval)
}

enum PollStep {
    Done(DeviceTokenResponse),
    Pending,
    SlowDown(Option<u64>),
    Transient(String),
}

async fn poll_once(
    client: &Client,
    req: &DevicePollRequest<'_>,
    cancel: &CancellationToken,
) -> Result<PollStep, AuthError> {
    let pairs = [
        ("client_id", req.client_id),
        ("device_code", req.device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ];
    let builder = build_oauth_post(client, req.url, &pairs, req.extra_headers, req.json_body);
    let resp = tokio::select! {
        () = cancel.cancelled() => return Err(AuthError::Cancelled),
        res = builder.send() => match res {
            Ok(resp) => resp,
            Err(err) => {
                return Ok(PollStep::Transient(format!(
                    "device token poll failed: {err}"
                )));
            }
        },
    };
    let status = resp.status();
    let body = tokio::select! {
        () = cancel.cancelled() => return Err(AuthError::Cancelled),
        res = resp.text() => res.unwrap_or_default(),
    };
    interpret_poll_response(status, &body)
}

fn interpret_poll_response(status: StatusCode, body: &str) -> Result<PollStep, AuthError> {
    if status.is_success() {
        let env: RawTokenEnvelope = serde_json::from_str(body)
            .map_err(|err| AuthError::Protocol(format!("invalid device token response: {err}")))?;
        if let Some(err_code) = env.error.as_ref().and_then(extract_error_code) {
            return map_poll_error(&err_code, env.interval);
        }
        let access_token = env
            .access_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                AuthError::Protocol("token response missing `access_token`".to_owned())
            })?;
        return Ok(PollStep::Done(DeviceTokenResponse {
            access_token,
            refresh_token: env.refresh_token,
            id_token: env.id_token,
            expires_in: env.expires_in,
            scope: env.scope,
        }));
    }
    let (code, server_interval) = parse_error_body(body);
    if matches!(
        code.as_str(),
        "authorization_pending"
            | "slow_down"
            | "expired_token"
            | "access_denied"
            | "temporarily_unavailable"
            | "server_error"
    ) {
        return map_poll_error(&code, server_interval);
    }
    let msg = format!(
        "device token endpoint returned HTTP {}: {code}",
        status.as_u16()
    );
    if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
    {
        return Ok(PollStep::Transient(msg));
    }
    Err(AuthError::Http(msg))
}

fn map_poll_error(raw: &str, server_interval: Option<u64>) -> Result<PollStep, AuthError> {
    match normalize_device_error(raw).as_str() {
        "authorization_pending" => Ok(PollStep::Pending),
        "slow_down" => Ok(PollStep::SlowDown(server_interval)),
        "temporarily_unavailable" | "server_error" => Ok(PollStep::Transient(format!(
            "device authorization temporarily failed: {raw}"
        ))),
        "expired_token" => Err(AuthError::Protocol(
            "device authorization code expired; please try again".to_owned(),
        )),
        "access_denied" => Err(AuthError::Protocol(
            "authorization was denied in the browser".to_owned(),
        )),
        other => Err(AuthError::Protocol(format!(
            "device authorization failed: {other}"
        ))),
    }
}

/// Sends a form-encoded `refresh_token` grant and maps revocation errors to [`AuthError::ReauthRequired`].
///
/// # Errors
///
/// Returns [`AuthError::ReauthRequired`] on `invalid_grant`/`invalid_token`/`unauthorized_client`,
/// [`AuthError::Http`] on transport or other non-2xx responses, or [`AuthError::Protocol`]
/// if the token response is malformed or lacks a non-empty `access_token`.
pub async fn refresh_oauth_token(
    client: &Client,
    token_url: &str,
    form: &[(&str, &str)],
    extra_headers: &[(String, String)],
    reauth_key: &AccountKey,
) -> Result<DeviceTokenResponse, AuthError> {
    let builder = build_oauth_post(client, token_url, form, extra_headers, false);
    let resp = builder
        .send()
        .await
        .map_err(|err| AuthError::Http(format!("OAuth refresh request failed: {err}")))?;
    let status = resp.status();
    if !status.is_success() {
        let raw_body = resp.text().await.unwrap_or_default();
        let code = parse_error_code(&raw_body);
        return Err(map_refresh_error(status, &code, reauth_key));
    }
    let env: RawTokenEnvelope = resp
        .json()
        .await
        .map_err(|err| AuthError::Protocol(format!("invalid OAuth token response: {err}")))?;
    if let Some(code) = env.error.as_ref().and_then(extract_error_code) {
        return Err(map_refresh_error(status, &code, reauth_key));
    }
    let access_token = env
        .access_token
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            AuthError::Protocol("OAuth token response contained an empty access_token".to_owned())
        })?;
    Ok(DeviceTokenResponse {
        access_token,
        refresh_token: env.refresh_token,
        id_token: env.id_token,
        expires_in: env.expires_in,
        scope: env.scope,
    })
}

fn map_refresh_error(status: StatusCode, code: &str, reauth_key: &AccountKey) -> AuthError {
    if matches!(
        code,
        "invalid_grant" | "invalid_token" | "unauthorized_client"
    ) {
        return AuthError::ReauthRequired {
            key: reauth_key.to_string(),
            reason: code.to_owned(),
        };
    }
    AuthError::Http(format!(
        "OAuth token endpoint returned HTTP {}: {code}",
        status.as_u16()
    ))
}

fn build_oauth_post(
    client: &Client,
    url: &str,
    pairs: &[(&str, &str)],
    extra_headers: &[(String, String)],
    json_body: bool,
) -> RequestBuilder {
    let mut builder = client.post(url).header("Accept", "application/json");
    for (name, value) in extra_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    if json_body {
        let map: serde_json::Map<String, serde_json::Value> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), serde_json::Value::String((*v).to_owned())))
            .collect();
        builder.json(&serde_json::Value::Object(map))
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(k, v);
        }
        builder
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(ser.finish())
    }
}

fn parse_error_code(body: &str) -> String {
    parse_error_body(body).0
}

fn parse_error_body(body: &str) -> (String, Option<u64>) {
    let Ok(parsed) = serde_json::from_str::<RawOAuthErrorBody>(body) else {
        return ("unknown_error".to_owned(), None);
    };
    let code = parsed
        .error
        .as_ref()
        .and_then(extract_error_code)
        .unwrap_or_else(|| "unknown_error".to_owned());
    (code, parsed.interval)
}

fn extract_error_code(field: &OAuthErrorField) -> Option<String> {
    let raw = match field {
        OAuthErrorField::Code(code) => Some(code.as_str()),
        OAuthErrorField::Nested { code, error_type } => code.as_deref().or(error_type.as_deref()),
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(normalize_device_error(trimmed))
}

fn normalize_device_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return trimmed.to_owned();
    }
    "oauth_error".to_owned()
}

/// Parses space-delimited scope strings into a deduplicated list.
#[must_use]
pub fn split_scopes(raw: Option<&str>) -> Vec<String> {
    let mut scopes = Vec::new();
    if let Some(raw) = raw {
        for item in raw.split_whitespace() {
            if !scopes.iter().any(|existing| existing == item) {
                scopes.push(item.to_owned());
            }
        }
    }
    scopes
}

/// Collects deduplicated scopes from the token response `scope` field and optional JWT claims.
#[must_use]
pub fn resolve_scopes(scope_field: Option<&str>, access_token: &str) -> Vec<String> {
    let mut scopes = split_scopes(scope_field);
    if let Some(payload) = decode_jwt_payload(access_token) {
        if let Some(raw) = payload.get("scope").and_then(serde_json::Value::as_str) {
            for item in raw.split_whitespace() {
                if !scopes.iter().any(|existing| existing == item) {
                    scopes.push(item.to_owned());
                }
            }
        }
        if let Some(arr) = payload.get("scp").and_then(serde_json::Value::as_array) {
            for item in arr.iter().filter_map(serde_json::Value::as_str) {
                if !scopes.iter().any(|existing| existing == item) {
                    scopes.push(item.to_owned());
                }
            }
        }
    }
    scopes
}

/// Extracts an `email` claim from an unverified JWT payload for display labeling only.
#[must_use]
pub fn extract_jwt_email(token: Option<&str>) -> Option<String> {
    let payload = decode_jwt_payload(token?)?;
    payload
        .get("email")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

/// Decodes the JSON payload segment of a JWT without validating signatures.
#[must_use]
pub fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Strips non-ASCII printable characters and `#` so values remain safe for strict HTTP headers.
#[must_use]
pub fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
        .filter(|ch| *ch != '#')
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn sanitizes_header_values_and_redacts_device_code() {
        assert_eq!(sanitize_header_value("Linux #42-SMP\n中文"), "Linux 42-SMP");
        let auth = DeviceAuthorization {
            device_code: "secret-dev-code".into(),
            user_code: "ABCD-1234".into(),
            verification_uri: "https://example.com/device".into(),
            verification_uri_complete: None,
            expires_in_secs: 600,
            interval_secs: 5,
        };
        let dbg = format!("{auth:?}");
        assert!(!dbg.contains("secret-dev-code"));
        assert!(dbg.contains("ABCD-1234"));
    }

    #[tokio::test]
    async fn poll_handles_github_http200_pending_and_slow_down_then_succeeds() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&server_hits);
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let _ = req.into_body().collect().await?;
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        let body = match n {
                            0 => r#"{"error":"authorization_pending"}"#,
                            1 => r#"{"error":"slow_down"}"#,
                            _ => r#"{"access_token":"ghu_ok","scope":"read:user"}"#,
                        };
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(
                            body.as_bytes(),
                        ))))
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let tok = poll_for_token(
            &Client::new(),
            &DevicePollRequest {
                url: &format!("http://{addr}/token"),
                client_id: "cid",
                device_code: "dev",
                extra_headers: &[],
                json_body: true,
            },
            1,
            30,
            &CancellationToken::new(),
        )
        .await?;
        server.abort();
        assert_eq!(tok.access_token, "ghu_ok");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn poll_response_maps_terminal_errors_without_echoing_secrets() {
        let expired = interpret_poll_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":"expired_token","error_description":"super-secret"}"#,
        );
        assert!(expired.is_err());
        if let Err(err) = expired {
            assert!(!err.to_string().contains("super-secret"));
        }
        let denied = interpret_poll_response(
            StatusCode::OK,
            r#"{"error":"access_denied","error_description":"leak-me"}"#,
        );
        assert!(denied.is_err());
        if let Err(err) = denied {
            assert!(!err.to_string().contains("leak-me"));
        }
    }

    #[test]
    fn poll_handles_nested_errors_empty_error_and_transient() {
        assert!(matches!(
            interpret_poll_response(
                StatusCode::BAD_REQUEST,
                r#"{"error":{"code":"authorization_pending","message":"wait"}}"#,
            ),
            Ok(PollStep::Pending)
        ));
        assert!(matches!(
            interpret_poll_response(
                StatusCode::BAD_REQUEST,
                r#"{"error":"slow_down","interval":12}"#,
            ),
            Ok(PollStep::SlowDown(Some(12)))
        ));
        assert_eq!(
            next_slow_down_interval(Duration::from_secs(5), Some(12)),
            Duration::from_secs(12)
        );
        assert!(matches!(
            interpret_poll_response(
                StatusCode::OK,
                r#"{"access_token":"tok-ok","error":""}"#,
            ),
            Ok(PollStep::Done(tok)) if tok.access_token == "tok-ok"
        ));
        assert!(matches!(
            interpret_poll_response(
                StatusCode::BAD_REQUEST,
                r#"{"error":"temporarily_unavailable"}"#,
            ),
            Ok(PollStep::Transient(_))
        ));
        assert!(matches!(
            interpret_poll_response(StatusCode::SERVICE_UNAVAILABLE, ""),
            Ok(PollStep::Transient(_))
        ));
    }

    #[test]
    fn parse_error_code_handles_nested_and_provider_codes() {
        assert_eq!(
            parse_error_code(r#"{"error":"device_flow_disabled"}"#),
            "device_flow_disabled"
        );
        assert_eq!(
            parse_error_code(r#"{"error":{"code":"invalid_grant","message":"secret"}}"#),
            "invalid_grant"
        );
        assert_eq!(
            parse_error_code(r#"{"error":"bad value with spaces"}"#),
            "oauth_error"
        );
    }

    #[tokio::test]
    async fn refresh_maps_http200_and_nested_invalid_grant_to_reauth() -> TestResult {
        let key = AccountKey::new(
            vela_protocol::contracts::config::OAuthScheme::Xai,
            "default",
        );
        for (status, body) in [
            (
                StatusCode::OK,
                br#"{"error":"invalid_grant","error_description":"secret"}"#.as_slice(),
            ),
            (
                StatusCode::BAD_REQUEST,
                br#"{"error":{"code":"invalid_grant","message":"secret"}}"#.as_slice(),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server = tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    let service =
                        service_fn(move |_req: Request<hyper::body::Incoming>| async move {
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::from_static(body)))
                                    .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
                            )
                        });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                }
            });
            let err = refresh_oauth_token(
                &Client::new(),
                &format!("http://{addr}/token"),
                &[("grant_type", "refresh_token")],
                &[],
                &key,
            )
            .await
            .err()
            .ok_or("expected reauth error")?;
            let _ = server.await;
            assert!(matches!(err, AuthError::ReauthRequired { .. }));
            assert!(!err.to_string().contains("secret"));
        }
        Ok(())
    }
}
