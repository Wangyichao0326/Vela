//! `OpenAI` "Sign in with `ChatGPT`" dynamic PKCE OAuth and token refresh.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Client;
use serde::Deserialize;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::OAuthScheme;

use super::{AccountKey, AuthError, AuthRecord, TokenMaterial, now_epoch_secs};

/// Default `OpenAI` OAuth authorization endpoint.
pub const DEFAULT_AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
/// Default `OpenAI` OAuth token endpoint.
pub const DEFAULT_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
/// Default API resource audience for `ChatGPT` plan usage.
pub const DEFAULT_RESOURCE: &str = "https://api.openai.com/v1";
/// Placeholder `client_id` used only on first-time dynamic registration.
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
/// Human-readable application name sent during dynamic registration.
pub const AGENT_NAME_HINT: &str = "Vela";
/// Required scope authorizing requests against the user's `ChatGPT` plan quota.
pub const REQUIRED_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Full scope set requested for `ChatGPT` subscription usage.
pub const PLAN_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

/// Configurable `OpenAI` OAuth endpoints (injectable for integration tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiEndpoints {
    /// Browser authorization endpoint.
    pub authorize_url: String,
    /// Token exchange / refresh endpoint.
    pub token_url: String,
    /// Resource URI passed during authorization.
    pub resource: String,
}

impl Default for OpenAiEndpoints {
    fn default() -> Self {
        Self {
            authorize_url: DEFAULT_AUTHORIZE_URL.to_owned(),
            token_url: DEFAULT_TOKEN_URL.to_owned(),
            resource: DEFAULT_RESOURCE.to_owned(),
        }
    }
}

/// Inputs for building an `OpenAI` PKCE authorization URL.
#[derive(Debug, Clone)]
pub struct AuthorizeRequest<'a> {
    /// Endpoint configuration.
    pub endpoints: &'a OpenAiEndpoints,
    /// Loopback redirect URI.
    pub redirect_uri: &'a str,
    /// PKCE `S256` challenge.
    pub code_challenge: &'a str,
    /// Anti-CSRF `state` nonce.
    pub state: &'a str,
    /// Previously issued client ID, or `None` for first-time dynamic registration.
    pub client_id: Option<&'a str>,
    /// Stable local host UUID sent as `ext_agent_host_id`.
    pub host_id: &'a str,
}

/// Builds the `OpenAI` "Sign in with `ChatGPT`" authorization URL.
///
/// # Errors
///
/// Returns [`AuthError::Protocol`] if the authorize URL is invalid.
pub fn build_authorize_url(req: &AuthorizeRequest<'_>) -> Result<String, AuthError> {
    let mut url = reqwest::Url::parse(&req.endpoints.authorize_url)
        .map_err(|err| AuthError::Protocol(format!("invalid OpenAI auth URL: {err}")))?;
    let client_id = req.client_id.unwrap_or(DYNAMIC_CLIENT_ID);
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", req.redirect_uri)
            .append_pair("scope", PLAN_SCOPES)
            .append_pair("resource", &req.endpoints.resource)
            .append_pair("code_challenge", req.code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", req.state);
        if req.client_id.is_none() {
            let host_id = req.host_id.trim();
            if !host_id.starts_with("urn:") && !host_id.starts_with("did:") {
                return Err(AuthError::Protocol(
                    "OpenAI ext_agent_host_id must use a urn: or did: identifier".to_owned(),
                ));
            }
            q.append_pair("agent_name_hint", AGENT_NAME_HINT)
                .append_pair("ext_agent_host_id", host_id);
        }
    }
    Ok(url.into())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    client_id: Option<String>,
}

#[derive(Deserialize)]
struct OAuthErrorResponse {
    error: Option<OAuthErrorField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OAuthErrorField {
    Code(String),
    Nested {
        code: Option<String>,
        param: Option<String>,
        #[serde(rename = "type")]
        error_type: Option<String>,
    },
}

fn parse_oauth_error(body: &str) -> (String, String) {
    let Ok(parsed) = serde_json::from_str::<OAuthErrorResponse>(body) else {
        return ("unknown_error".to_owned(), String::new());
    };
    let mut code = "unknown_error".to_owned();
    let mut param = None;
    match parsed.error {
        Some(OAuthErrorField::Code(c)) if !c.trim().is_empty() => code = c,
        Some(OAuthErrorField::Nested {
            code: nested_code,
            param: nested_param,
            error_type,
        }) => {
            if let Some(c) = nested_code.or(error_type).filter(|s| !s.trim().is_empty()) {
                code = c;
            }
            param = nested_param;
        }
        _ => {}
    }
    let code = normalize_oauth_error_code(&code);
    let detail = param
        .filter(|p| is_safe_identifier(p))
        .map_or_else(String::new, |p| format!("param={p}"));
    (code, detail)
}

fn normalize_oauth_error_code(raw: &str) -> String {
    const KNOWN: &[&str] = &[
        "access_denied",
        "invalid_authorize_request",
        "invalid_client",
        "invalid_grant",
        "invalid_request",
        "invalid_scope",
        "invalid_token",
        "server_error",
        "temporarily_unavailable",
        "unauthorized_client",
        "unsupported_grant_type",
        "unknown_error",
    ];
    let raw = raw.trim();
    if KNOWN.contains(&raw) {
        raw.to_owned()
    } else {
        "oauth_error".to_owned()
    }
}

fn is_safe_identifier(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// Result of exchanging an authorization code with `OpenAI`.
#[derive(Debug, Clone)]
pub struct ExchangeOutcome {
    /// Complete [`AuthRecord`] ready to persist in `auth.toml`.
    pub record: AuthRecord,
}

/// Inputs for exchanging an `OpenAI` authorization code for tokens.
#[derive(Clone)]
pub struct CodeExchange<'a> {
    /// Endpoint configuration.
    pub endpoints: &'a OpenAiEndpoints,
    /// Logical account slot name.
    pub account: &'a str,
    /// Authorization code from callback.
    pub code: &'a str,
    /// PKCE `code_verifier`.
    pub code_verifier: &'a str,
    /// Redirect URI used in the authorize step.
    pub redirect_uri: &'a str,
    /// Client ID issued in callback or previously stored (falls back to `dynamic_agent_client`).
    pub client_id: Option<&'a str>,
    /// Persistent local host UUID.
    pub host_id: &'a str,
}

impl fmt::Debug for CodeExchange<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeExchange")
            .field("endpoints", &self.endpoints)
            .field("account", &self.account)
            .field("code", &"***")
            .field("code_verifier", &"***")
            .field("redirect_uri", &self.redirect_uri)
            .field("client_id", &self.client_id)
            .field("host_id", &self.host_id)
            .finish()
    }
}

/// Exchanges an `OpenAI` authorization code and verifies `chatgpt.tokens.use.direct`.
///
/// # Errors
///
/// Returns [`AuthError::MissingScope`] if plan usage scope was not granted,
/// [`AuthError::Http`] on transport/non-2xx errors, or [`AuthError::Protocol`] on malformed JSON.
pub async fn exchange_code(
    client: &Client,
    req: &CodeExchange<'_>,
) -> Result<ExchangeOutcome, AuthError> {
    let client_id = req.client_id.unwrap_or(DYNAMIC_CLIENT_ID);
    let form = [
        ("grant_type", "authorization_code"),
        ("code", req.code),
        ("redirect_uri", req.redirect_uri),
        ("client_id", client_id),
        ("code_verifier", req.code_verifier),
        ("resource", req.endpoints.resource.as_str()),
    ];
    let resp = send_token_form(client, &req.endpoints.token_url, &form, None).await?;
    let scopes = resolve_scopes(resp.scope.as_deref(), &resp.access_token);
    if !has_scope(&scopes, REQUIRED_PLAN_SCOPE) {
        return Err(AuthError::MissingScope {
            scope: REQUIRED_PLAN_SCOPE,
            detail: "account signed in for identity only; ChatGPT plan usage was not granted"
                .to_owned(),
        });
    }

    let expires_at_secs = resp
        .expires_in
        .map(|secs| now_epoch_secs().saturating_add(secs));
    let mut record = AuthRecord::new(
        OAuthScheme::OpenAiChatGpt,
        req.account,
        TokenMaterial {
            access_token: SecretString::new(&resp.access_token),
            refresh_token: resp.refresh_token.map(SecretString::new),
            expires_at_secs,
            scopes,
        },
    );
    let issued_client_id = resp
        .client_id
        .or_else(|| req.client_id.map(str::to_owned))
        .filter(|id| id != DYNAMIC_CLIENT_ID);
    record.client_id = issued_client_id;
    record.host_id = Some(req.host_id.to_owned());
    record.label = extract_email_label(resp.id_token.as_deref());
    Ok(ExchangeOutcome { record })
}

/// Refreshes an existing `OpenAI` OAuth record using its persisted `refresh_token` and `client_id`.
///
/// # Errors
///
/// Returns [`AuthError::ReauthRequired`] on missing refresh token or `invalid_grant`,
/// [`AuthError::MissingScope`] if refreshed token loses plan usage scope,
/// or [`AuthError::Http`] / [`AuthError::Protocol`] on other failures.
pub async fn refresh_tokens(
    client: &Client,
    endpoints: &OpenAiEndpoints,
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
        .ok_or_else(|| AuthError::ReauthRequired {
            key: key.to_string(),
            reason: "missing issued client_id".to_owned(),
        })?;

    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.expose()),
        ("client_id", client_id),
        ("resource", endpoints.resource.as_str()),
    ];
    let resp = send_token_form(client, &endpoints.token_url, &form, Some(&key)).await?;
    let scopes = resolve_scopes(resp.scope.as_deref(), &resp.access_token);
    if !has_scope(&scopes, REQUIRED_PLAN_SCOPE) {
        return Err(AuthError::MissingScope {
            scope: REQUIRED_PLAN_SCOPE,
            detail: "refreshed token no longer grants ChatGPT plan usage".to_owned(),
        });
    }

    let mut updated = record.clone();
    updated.apply_tokens(TokenMaterial {
        access_token: SecretString::new(&resp.access_token),
        refresh_token: resp.refresh_token.map(SecretString::new),
        expires_at_secs: resp
            .expires_in
            .map(|secs| now_epoch_secs().saturating_add(secs)),
        scopes,
    });
    if let Some(new_client_id) = resp.client_id.filter(|id| id != DYNAMIC_CLIENT_ID) {
        updated.client_id = Some(new_client_id);
    }
    if updated.label.is_none() {
        updated.label = extract_email_label(resp.id_token.as_deref());
    }
    Ok(updated)
}

async fn send_token_form(
    client: &Client,
    token_url: &str,
    form: &[(&str, &str)],
    reauth_key: Option<&AccountKey>,
) -> Result<TokenResponse, AuthError> {
    let encoded_form = {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in form {
            ser.append_pair(k, v);
        }
        ser.finish()
    };
    let resp = client
        .post(token_url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(encoded_form)
        .send()
        .await
        .map_err(|err| AuthError::Http(format!("OpenAI token request failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        let raw_body = resp.text().await.unwrap_or_default();
        let (code, detail) = parse_oauth_error(&raw_body);
        if let Some(key) = reauth_key
            && matches!(
                code.as_str(),
                "invalid_grant" | "invalid_token" | "unauthorized_client"
            )
        {
            return Err(AuthError::ReauthRequired {
                key: key.to_string(),
                reason: code,
            });
        }
        let msg = if detail.is_empty() {
            format!("OpenAI token endpoint HTTP {}: {code}", status.as_u16())
        } else {
            format!(
                "OpenAI token endpoint HTTP {}: {code} ({detail})",
                status.as_u16()
            )
        };
        return Err(AuthError::Http(msg));
    }

    let parsed: TokenResponse = resp
        .json()
        .await
        .map_err(|err| AuthError::Protocol(format!("invalid OpenAI token response: {err}")))?;
    if parsed.access_token.trim().is_empty() {
        return Err(AuthError::Protocol(
            "OpenAI token response contained an empty access_token".to_owned(),
        ));
    }
    Ok(parsed)
}

fn resolve_scopes(scope_field: Option<&str>, access_token: &str) -> Vec<String> {
    let mut scopes = Vec::new();
    if let Some(raw) = scope_field {
        for item in raw.split_whitespace() {
            push_unique(&mut scopes, item);
        }
    }
    if let Some(payload) = decode_jwt_payload(access_token) {
        if let Some(raw) = payload.get("scope").and_then(serde_json::Value::as_str) {
            for item in raw.split_whitespace() {
                push_unique(&mut scopes, item);
            }
        }
        if let Some(arr) = payload.get("scp").and_then(serde_json::Value::as_array) {
            for item in arr.iter().filter_map(serde_json::Value::as_str) {
                push_unique(&mut scopes, item);
            }
        }
    }
    scopes
}

fn has_scope(scopes: &[String], required: &str) -> bool {
    scopes.iter().any(|s| s == required)
}

fn extract_email_label(id_token: Option<&str>) -> Option<String> {
    let payload = decode_jwt_payload(id_token?)?;
    payload
        .get("email")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn push_unique(target: &mut Vec<String>, value: &str) {
    if !target.iter().any(|existing| existing == value) {
        target.push(value.to_owned());
    }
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

    fn fake_jwt(payload: &serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.")
    }

    #[test]
    fn authorize_url_uses_dynamic_registration_only_when_unregistered() -> TestResult {
        let endpoints = OpenAiEndpoints::default();
        let first = build_authorize_url(&AuthorizeRequest {
            endpoints: &endpoints,
            redirect_uri: "http://127.0.0.1:9999/callback",
            code_challenge: "chal",
            state: "st",
            client_id: None,
            host_id: "urn:uuid:4ff174d3-4d16-4703-a395-1032960eb5cb",
        })?;
        assert!(first.contains("client_id=dynamic_agent_client"));
        assert!(first.contains("agent_name_hint=Vela"));
        assert!(
            first.contains("ext_agent_host_id=urn%3Auuid%3A4ff174d3-4d16-4703-a395-1032960eb5cb")
        );
        assert!(first.contains("chatgpt.tokens.use.direct"));

        assert!(
            build_authorize_url(&AuthorizeRequest {
                endpoints: &endpoints,
                redirect_uri: "http://127.0.0.1:9999/callback",
                code_challenge: "chal",
                state: "st",
                client_id: None,
                host_id: "4ff174d3-4d16-4703-a395-1032960eb5cb",
            })
            .is_err()
        );

        let repeat = build_authorize_url(&AuthorizeRequest {
            endpoints: &endpoints,
            redirect_uri: "http://127.0.0.1:9999/callback",
            code_challenge: "chal",
            state: "st",
            client_id: Some("oaiapp_saved"),
            host_id: "urn:uuid:4ff174d3-4d16-4703-a395-1032960eb5cb",
        })?;
        assert!(repeat.contains("client_id=oaiapp_saved"));
        assert!(!repeat.contains("dynamic_agent_client"));
        assert!(!repeat.contains("agent_name_hint"));
        Ok(())
    }

    async fn spawn_token_mock(
        status: StatusCode,
        body: String,
    ) -> TestResult<(OpenAiEndpoints, tokio::task::JoinHandle<String>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return String::new();
            };
            let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let captured_ref = std::sync::Arc::clone(&captured);
            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                let body = body.clone();
                let captured = std::sync::Arc::clone(&captured_ref);
                async move {
                    let bytes = req.into_body().collect().await?.to_bytes();
                    if let Ok(mut slot) = captured.lock() {
                        *slot = String::from_utf8_lossy(&bytes).into_owned();
                    }
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(body)))
                            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
            captured.lock().map_or_default(|s| s.clone())
        });
        Ok((
            OpenAiEndpoints {
                authorize_url: format!("http://{addr}/authorize"),
                token_url: format!("http://{addr}/token"),
                resource: DEFAULT_RESOURCE.to_owned(),
            },
            task,
        ))
    }

    #[tokio::test]
    async fn exchange_rejects_identity_only_token() -> TestResult {
        let access = fake_jwt(&serde_json::json!({ "scp": ["openid", "profile"] }));
        let body = serde_json::json!({
            "access_token": access,
            "scope": "openid profile email",
        })
        .to_string();
        let (endpoints, server) = spawn_token_mock(StatusCode::OK, body).await?;
        let err = exchange_code(
            &Client::new(),
            &CodeExchange {
                endpoints: &endpoints,
                account: "default",
                code: "c",
                code_verifier: "v",
                redirect_uri: "http://127.0.0.1:9/callback",
                client_id: Some("oaiapp_1"),
                host_id: "h1",
            },
        )
        .await
        .err()
        .ok_or("expected missing scope error")?;
        assert!(matches!(
            err,
            AuthError::MissingScope {
                scope: REQUIRED_PLAN_SCOPE,
                ..
            }
        ));
        let form_body = server.await?;
        assert!(form_body.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
        Ok(())
    }

    #[tokio::test]
    async fn refresh_rotates_token_and_maps_invalid_grant() -> TestResult {
        let access = fake_jwt(&serde_json::json!({ "scope": PLAN_SCOPES }));
        let body = serde_json::json!({
            "access_token": access,
            "refresh_token": "rt-rotated",
            "expires_in": 3600,
            "scope": PLAN_SCOPES,
        })
        .to_string();
        let (endpoints, server) = spawn_token_mock(StatusCode::OK, body).await?;
        let mut initial = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("old-access"),
                refresh_token: Some(SecretString::new("rt-old")),
                expires_at_secs: Some(1),
                scopes: vec![REQUIRED_PLAN_SCOPE.into()],
            },
        );
        initial.client_id = Some("oaiapp_1".into());
        let refreshed = refresh_tokens(&Client::new(), &endpoints, &initial).await?;
        assert_eq!(
            refreshed.refresh_token().map(|s| s.expose().to_owned()),
            Some("rt-rotated".into())
        );
        let refresh_body = server.await?;
        assert!(refresh_body.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));

        let (bad_ep, bad_server) = spawn_token_mock(
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#.to_owned(),
        )
        .await?;
        let err = refresh_tokens(&Client::new(), &bad_ep, &refreshed)
            .await
            .err()
            .ok_or("expected reauth error")?;
        assert!(matches!(err, AuthError::ReauthRequired { .. }));
        let _ = bad_server.await;
        Ok(())
    }

    #[test]
    fn parses_flat_nested_and_raw_oauth_errors_without_echoing_body() {
        let (code, detail) = parse_oauth_error(
            r#"{"error":"invalid_grant","error_description":"super-secret","error_uri":"https://example.com/err"}"#,
        );
        assert_eq!(code, "invalid_grant");
        assert_eq!(detail, "");

        let (code, detail) = parse_oauth_error(
            r#"{"error":{"code":"invalid_authorize_request","message":"super-secret","param":"client_id"}}"#,
        );
        assert_eq!(code, "invalid_authorize_request");
        assert_eq!(detail, "param=client_id");

        let (code, detail) = parse_oauth_error("upstream gateway error super-secret");
        assert_eq!(code, "unknown_error");
        assert_eq!(detail, "");
        let combined = format!("{code} {detail}");
        assert!(!combined.contains("super-secret"));
    }

    #[test]
    fn code_exchange_debug_redacts_authorization_code_and_verifier() {
        let endpoints = OpenAiEndpoints::default();
        let exchange = CodeExchange {
            endpoints: &endpoints,
            account: "default",
            code: "code-super-secret",
            code_verifier: "verifier-super-secret",
            redirect_uri: "http://127.0.0.1:9/callback",
            client_id: Some("oaiapp_1"),
            host_id: "urn:uuid:4ff174d3-4d16-4703-a395-1032960eb5cb",
        };
        let debug = format!("{exchange:?}");
        assert!(!debug.contains("code-super-secret"));
        assert!(!debug.contains("verifier-super-secret"));
        assert!(debug.contains("***"));
    }
}
