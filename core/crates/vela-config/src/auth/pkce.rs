//! OAuth 2.0 PKCE (`S256`) helpers and loopback (`127.0.0.1`) callback server.

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::rand::{SecureRandom as _, SystemRandom};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::AuthError;

const CALLBACK_PATH: &str = "/callback";

const SUCCESS_HTML: &str = "<!doctype html><html><body style=\"font-family:sans-serif;text-align:center;padding:3rem\"><h2>Authorization received</h2><p>Return to Vela to finish signing in. You can close this tab.</p></body></html>";
const ERROR_HTML: &str = "<!doctype html><html><body style=\"font-family:sans-serif;text-align:center;padding:3rem\"><h2>Authorization failed</h2><p>Return to Vela for details.</p></body></html>";

/// Generated PKCE verifier/challenge pair and anti-CSRF `state` nonce.
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    verifier: String,
    /// Base64URL-encoded SHA-256 `code_challenge`.
    pub challenge: String,
    /// Random anti-CSRF `state` parameter.
    pub state: String,
}

impl fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &"***")
            .field("challenge", &self.challenge)
            .field("state", &"***")
            .finish()
    }
}

impl PkcePair {
    /// Generates a cryptographically random PKCE pair using `S256`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Protocol`] if the OS CSPRNG fails.
    pub fn generate() -> Result<Self, AuthError> {
        let mut entropy = [0_u8; 32];
        SystemRandom::new()
            .fill(&mut entropy)
            .map_err(|_| AuthError::Protocol("OS random generator failed".to_owned()))?;
        let verifier = URL_SAFE_NO_PAD.encode(entropy);
        let challenge = compute_s256_challenge(&verifier);
        let state = Uuid::new_v4().to_string();
        Ok(Self {
            verifier,
            challenge,
            state,
        })
    }

    /// Returns the raw PKCE `code_verifier` for the token exchange request.
    #[must_use]
    pub fn verifier(&self) -> &str {
        &self.verifier
    }
}

/// Computes the RFC 7636 `S256` code challenge from a verifier string.
#[must_use]
pub fn compute_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Parameters extracted from an OAuth redirect callback.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackParams {
    /// Authorization code (redacted in `Debug`).
    pub code: String,
    /// Optional dynamically issued `client_id` returned by `OpenAI` dynamic registration.
    pub client_id: Option<String>,
}

impl fmt::Debug for CallbackParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackParams")
            .field("code", &"***")
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// Parses and validates a pasted callback URL (for SSH / `--no-browser` workflows).
///
/// # Errors
///
/// Returns [`AuthError::Protocol`] if the URL is invalid, reports an OAuth error,
/// lacks `code`, or fails `state` validation when `expected_state` is `Some`.
pub fn parse_callback_url(
    raw_url: &str,
    expected_state: Option<&str>,
) -> Result<CallbackParams, AuthError> {
    let url = reqwest::Url::parse(raw_url.trim())
        .map_err(|_| AuthError::Protocol("callback input is not a valid URL".to_owned()))?;
    extract_callback_params(&url, expected_state)
}

fn extract_callback_params(
    url: &reqwest::Url,
    expected_state: Option<&str>,
) -> Result<CallbackParams, AuthError> {
    let mut code = None;
    let mut state = None;
    let mut client_id = None;
    let mut oauth_error = None;
    let mut oauth_error_desc = None;

    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "code" if !v.is_empty() => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "client_id" if !v.is_empty() => client_id = Some(v.into_owned()),
            "error" if !v.is_empty() => oauth_error = Some(v.into_owned()),
            "error_description" if !v.is_empty() => oauth_error_desc = Some(v.into_owned()),
            _ => {}
        }
    }

    if let Some(expected) = expected_state
        && state.as_deref() != Some(expected)
    {
        return Err(AuthError::Protocol(
            "OAuth state mismatch; possible CSRF or stale callback".to_owned(),
        ));
    }

    if let Some(err) = oauth_error {
        let detail = oauth_error_desc.map_or(err.clone(), |desc| format!("{err}: {desc}"));
        return Err(AuthError::Protocol(format!(
            "authorization denied ({detail})"
        )));
    }

    let code = code.ok_or_else(|| {
        AuthError::Protocol("callback URL is missing `code` parameter".to_owned())
    })?;
    Ok(CallbackParams { code, client_id })
}

/// Ephemeral loopback HTTP server bound to `127.0.0.1:0` to capture one OAuth redirect.
pub struct CallbackServer {
    local_addr: SocketAddr,
    listener: TcpListener,
}

impl CallbackServer {
    /// Binds a loopback listener on an ephemeral port (`127.0.0.1:0`).
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Protocol`] if binding the loopback socket fails.
    pub async fn bind_loopback() -> Result<Self, AuthError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| AuthError::Protocol(format!("failed binding loopback port: {err}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| AuthError::Protocol(format!("failed reading loopback addr: {err}")))?;
        Ok(Self {
            local_addr,
            listener,
        })
    }

    /// Loopback redirect URI (`http://127.0.0.1:<port>/callback`).
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://{}{CALLBACK_PATH}", self.local_addr)
    }

    /// Waits for a single valid OAuth callback, enforcing `timeout` and `cancel`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Cancelled`] on timeout/cancellation, or [`AuthError::Protocol`]
    /// if the callback contains an OAuth error or invalid `state`/`code`.
    pub async fn wait_for_callback(
        self,
        expected_state: Option<String>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<CallbackParams, AuthError> {
        let (tx, rx) = oneshot::channel::<Result<CallbackParams, AuthError>>();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let listener = self.listener;
        let stop = cancel.child_token();
        let serve_stop = stop.clone();

        let accept_task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = serve_stop.cancelled() => break,
                    res = listener.accept() => match res {
                        Ok(pair) => pair,
                        Err(_) => break,
                    }
                };
                let (stream, _) = accepted;
                let tx_slot = Arc::clone(&sender);
                let expected = expected_state.clone();
                let service = service_fn(move |req: Request<Incoming>| {
                    let tx_slot = Arc::clone(&tx_slot);
                    let expected = expected.clone();
                    async move {
                        Ok::<_, hyper::Error>(handle_callback_request(
                            &req,
                            expected.as_deref(),
                            &tx_slot,
                        ))
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let result = tokio::select! {
            () = cancel.cancelled() => Err(AuthError::Cancelled),
            res = tokio::time::timeout(timeout, rx) => match res {
                Err(_) | Ok(Err(_)) => Err(AuthError::Cancelled),
                Ok(Ok(inner)) => inner,
            }
        };

        stop.cancel();
        let _ = accept_task.await;
        result
    }
}

type CallbackTxSlot = Arc<Mutex<Option<oneshot::Sender<Result<CallbackParams, AuthError>>>>>;

fn handle_callback_request(
    req: &Request<Incoming>,
    expected_state: Option<&str>,
    tx_slot: &CallbackTxSlot,
) -> Response<Full<Bytes>> {
    if req.uri().path() != CALLBACK_PATH {
        return html_response(StatusCode::NOT_FOUND, ERROR_HTML);
    }
    let query = req.uri().query().unwrap_or_default();
    let synthetic = format!("http://127.0.0.1{CALLBACK_PATH}?{query}");
    let Ok(url) = reqwest::Url::parse(&synthetic) else {
        return html_response(StatusCode::BAD_REQUEST, ERROR_HTML);
    };
    if let Some(expected) = expected_state {
        let actual = url
            .query_pairs()
            .find_map(|(key, value)| (key == "state").then(|| value.into_owned()));
        if actual.as_deref() != Some(expected) {
            // Stray or stale callback: leave the pending login untouched.
            return html_response(StatusCode::BAD_REQUEST, ERROR_HTML);
        }
    } else if !url
        .query_pairs()
        .any(|(key, value)| matches!(key.as_ref(), "code" | "error") && !value.is_empty())
    {
        // Stray request without an authorization result: leave the pending login untouched.
        return html_response(StatusCode::BAD_REQUEST, ERROR_HTML);
    }
    let parsed = extract_callback_params(&url, expected_state);
    let ok = parsed.is_ok();

    if let Ok(mut guard) = tx_slot.lock()
        && let Some(tx) = guard.take()
    {
        let _ = tx.send(parsed);
    }

    if ok {
        html_response(StatusCode::OK, SUCCESS_HTML)
    } else {
        html_response(StatusCode::BAD_REQUEST, ERROR_HTML)
    }
}

fn html_response(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(compute_s256_challenge(verifier), expected);
    }

    #[test]
    fn parses_valid_callback_and_rejects_bad_state_or_errors() -> TestResult {
        let ok = parse_callback_url(
            "http://127.0.0.1:12345/callback?code=abc&state=s1&client_id=oaiapp_x",
            Some("s1"),
        )?;
        assert_eq!(ok.code, "abc");
        assert_eq!(ok.client_id.as_deref(), Some("oaiapp_x"));
        assert!(!format!("{ok:?}").contains("abc"));

        assert!(
            parse_callback_url(
                "http://127.0.0.1:12345/callback?code=abc&state=wrong",
                Some("s1"),
            )
            .is_err()
        );
        assert!(
            parse_callback_url(
                "http://127.0.0.1:12345/callback?error=access_denied&error_description=cancelled",
                None,
            )
            .is_err()
        );
        assert!(
            parse_callback_url("http://127.0.0.1:12345/callback?state=s1", Some("s1")).is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn loopback_server_captures_callback_and_ignores_favicon() -> TestResult {
        let server = CallbackServer::bind_loopback().await?;
        let base = server
            .redirect_uri()
            .trim_end_matches(CALLBACK_PATH)
            .to_owned();
        let cancel = CancellationToken::new();
        let wait_task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                server
                    .wait_for_callback(Some("st-42".into()), Duration::from_secs(5), &cancel)
                    .await
            }
        });

        let client = reqwest::Client::new();
        let fav = client.get(format!("{base}/favicon.ico")).send().await?;
        assert_eq!(fav.status(), StatusCode::NOT_FOUND);

        let cb = client
            .get(format!("{base}/callback?code=secret-code&state=st-42"))
            .send()
            .await?;
        assert_eq!(cb.status(), StatusCode::OK);

        let params = wait_task.await??;
        assert_eq!(params.code, "secret-code");
        Ok(())
    }

    #[tokio::test]
    async fn loopback_server_without_state_ignores_stray_empty_callback() -> TestResult {
        let server = CallbackServer::bind_loopback().await?;
        let base = server
            .redirect_uri()
            .trim_end_matches(CALLBACK_PATH)
            .to_owned();
        let cancel = CancellationToken::new();
        let wait_task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                server
                    .wait_for_callback(None, Duration::from_secs(5), &cancel)
                    .await
            }
        });

        let client = reqwest::Client::new();
        let stray = client.get(format!("{base}/callback")).send().await?;
        assert_eq!(stray.status(), StatusCode::BAD_REQUEST);

        let cb = client
            .get(format!("{base}/callback?code=or-code"))
            .send()
            .await?;
        assert_eq!(cb.status(), StatusCode::OK);

        let params = wait_task.await??;
        assert_eq!(params.code, "or-code");
        Ok(())
    }
}
