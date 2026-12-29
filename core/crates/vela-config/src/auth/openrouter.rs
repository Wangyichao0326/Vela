//! `OpenRouter` OAuth 2.0 PKCE key provisioning (`sk-or-v1-*`).

use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use vela_protocol::SecretString;

use super::AuthError;

/// Default `OpenRouter` browser authorization endpoint.
pub const DEFAULT_AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
/// Default `OpenRouter` PKCE code-to-API-key exchange endpoint.
pub const DEFAULT_EXCHANGE_URL: &str = "https://openrouter.ai/api/v1/auth/keys";

#[derive(Deserialize)]
struct KeyExchangeResponse {
    key: String,
}

/// Builds the `OpenRouter` PKCE authorization URL.
///
/// # Errors
///
/// Returns [`AuthError::Protocol`] if the base endpoint cannot be parsed.
pub fn build_authorize_url(
    authorize_url: &str,
    redirect_uri: &str,
    code_challenge: &str,
) -> Result<String, AuthError> {
    let mut url = reqwest::Url::parse(authorize_url)
        .map_err(|err| AuthError::Protocol(format!("invalid OpenRouter auth URL: {err}")))?;
    url.query_pairs_mut()
        .append_pair("callback_url", redirect_uri)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url.into())
}

/// Exchanges an `OpenRouter` OAuth authorization code for a user-owned API key.
///
/// # Errors
///
/// Returns [`AuthError::Http`] on transport/non-2xx failures or [`AuthError::Protocol`]
/// if the response lacks a non-empty `key`.
pub async fn exchange_code_for_key(
    client: &Client,
    exchange_url: &str,
    code: &str,
    code_verifier: &str,
) -> Result<SecretString, AuthError> {
    let resp = client
        .post(exchange_url)
        .json(&json!({
            "code": code,
            "code_verifier": code_verifier,
            "code_challenge_method": "S256",
        }))
        .send()
        .await
        .map_err(|err| AuthError::Http(format!("OpenRouter key exchange failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(AuthError::Http(format!(
            "OpenRouter key exchange returned HTTP {}",
            status.as_u16()
        )));
    }
    let body: KeyExchangeResponse = resp
        .json()
        .await
        .map_err(|err| AuthError::Protocol(format!("invalid OpenRouter key response: {err}")))?;
    if body.key.trim().is_empty() {
        return Err(AuthError::Protocol(
            "OpenRouter returned an empty API key".to_owned(),
        ));
    }
    Ok(SecretString::new(body.key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn builds_pkce_authorize_url() -> TestResult {
        let url = build_authorize_url(
            DEFAULT_AUTHORIZE_URL,
            "http://127.0.0.1:8080/callback",
            "chal123",
        )?;
        assert!(url.starts_with("https://openrouter.ai/auth?"));
        assert!(url.contains("callback_url=http%3A%2F%2F127.0.0.1%3A8080%2Fcallback"));
        assert!(url.contains("code_challenge=chal123"));
        assert!(url.contains("code_challenge_method=S256"));
        Ok(())
    }

    #[tokio::test]
    async fn exchanges_code_for_api_key() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let service = service_fn(|req: Request<hyper::body::Incoming>| async move {
                let bytes = req.into_body().collect().await?.to_bytes();
                let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                assert_eq!(parsed["code"], "code-1");
                assert_eq!(parsed["code_verifier"], "ver-1");
                assert_eq!(parsed["code_challenge_method"], "S256");
                Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(
                    br#"{"key":"sk-or-v1-test-key"}"#,
                ))))
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });

        let key = exchange_code_for_key(
            &Client::new(),
            &format!("http://{addr}/api/v1/auth/keys"),
            "code-1",
            "ver-1",
        )
        .await?;
        assert_eq!(key.expose(), "sk-or-v1-test-key");
        let _ = server.await;
        Ok(())
    }
}
