//! Singleflight per-account OAuth token resolver and refresher.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;
use tokio::sync::Mutex as AsyncMutex;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::{
    AuthResolveToken, OAuthScheme, ResolvedBearerToken, oauth_base_url_allowed,
};

use super::copilot::{self, CopilotEndpoints};
use super::kimi::{self, KimiEndpoints};
use super::openai::{self, OpenAiEndpoints};
use super::xai::{self, XaiEndpoints};
use super::{AccountKey, AuthError, AuthRecord, AuthStore, now_epoch_secs, token_fingerprint};

/// Refresh tokens proactively when within this window of expiration.
pub(crate) const EXPIRY_SKEW_SECS: u64 = 60;

/// Injectable endpoint bundle for all OAuth refresh implementations.
pub(crate) struct AuthEndpoints {
    pub(crate) openai: OpenAiEndpoints,
    pub(crate) xai: XaiEndpoints,
    pub(crate) kimi_cn: KimiEndpoints,
    pub(crate) kimi_global: KimiEndpoints,
    pub(crate) copilot: CopilotEndpoints,
}

impl Default for AuthEndpoints {
    fn default() -> Self {
        Self {
            openai: OpenAiEndpoints::default(),
            xai: XaiEndpoints::default(),
            kimi_cn: KimiEndpoints::default_cn(),
            kimi_global: KimiEndpoints::default_global(),
            copilot: CopilotEndpoints::default(),
        }
    }
}

/// Coordinates concurrent token refreshes per `(scheme, account)` inside a process.
pub(crate) struct AuthRefresher {
    store: AuthStore,
    client: Client,
    endpoints: AuthEndpoints,
    locks: Mutex<HashMap<AccountKey, Arc<AsyncMutex<()>>>>,
}

impl AuthRefresher {
    pub(crate) fn new(store: AuthStore) -> Self {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self {
            store,
            client,
            endpoints: AuthEndpoints::default(),
            locks: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_openai_endpoints(mut self, endpoints: OpenAiEndpoints) -> Self {
        self.endpoints.openai = endpoints;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_copilot_endpoints(mut self, endpoints: CopilotEndpoints) -> Self {
        self.endpoints.copilot = endpoints;
        self
    }

    pub(crate) async fn resolve(
        &self,
        req: &AuthResolveToken,
    ) -> Result<ResolvedBearerToken, AuthError> {
        let key = AccountKey::new(req.scheme, req.account.clone());
        let account_lock = self.account_lock(&key);
        let _guard = account_lock.lock().await;
        let _file_lock = acquire_refresh_file_lock(&self.store, &key).await?;

        let record = self
            .store
            .get(&key)?
            .ok_or_else(|| AuthError::NotLoggedIn {
                key: key.to_string(),
            })?;

        let now = now_epoch_secs();
        let current_fp = token_fingerprint(&record.access_token());
        let rejected_matches = req
            .rejected_fingerprint
            .as_deref()
            .is_some_and(|fp| fp == current_fp);

        let needs_refresh = is_expiring(&record, now) || (req.force_refresh && rejected_matches);
        if !needs_refresh {
            return Ok(build_resolved_token(&record));
        }

        let refreshed = self.refresh_record(&record).await?;

        // Persist rotated refresh token only when the account record is unchanged.
        // A concurrent logout or new login wins instead of being overwritten.
        if self.store.replace_if_unchanged(&key, &record, &refreshed)? {
            return Ok(build_resolved_token(&refreshed));
        }
        let current = self
            .store
            .get(&key)?
            .ok_or_else(|| AuthError::NotLoggedIn {
                key: key.to_string(),
            })?;
        if is_expiring(&current, now_epoch_secs()) {
            return Err(AuthError::Protocol(
                "OAuth credentials changed during token refresh; retry the request".to_owned(),
            ));
        }
        Ok(build_resolved_token(&current))
    }

    async fn refresh_record(&self, record: &AuthRecord) -> Result<AuthRecord, AuthError> {
        match record.scheme {
            OAuthScheme::OpenAiChatGpt => {
                openai::refresh_tokens(&self.client, &self.endpoints.openai, record).await
            }
            OAuthScheme::Xai => {
                xai::refresh_tokens(&self.client, &self.endpoints.xai, record).await
            }
            OAuthScheme::KimiCodeCn => {
                kimi::refresh_tokens(&self.client, &self.endpoints.kimi_cn, record).await
            }
            OAuthScheme::KimiCodeGlobal => {
                kimi::refresh_tokens(&self.client, &self.endpoints.kimi_global, record).await
            }
            OAuthScheme::GitHubCopilot => {
                copilot::refresh_tokens(&self.client, &self.endpoints.copilot, record).await
            }
        }
    }

    fn account_lock(&self, key: &AccountKey) -> Arc<AsyncMutex<()>> {
        let Ok(mut map) = self.locks.lock() else {
            return Arc::new(AsyncMutex::new(()));
        };
        Arc::clone(
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }
}

fn build_resolved_token(record: &AuthRecord) -> ResolvedBearerToken {
    let base_url = record.api_base_url.as_deref().and_then(|url| {
        if oauth_base_url_allowed(record.scheme, url) {
            return Some(url.to_owned());
        }
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_owned))
            .unwrap_or_else(|| "<invalid>".to_owned());
        tracing::warn!(
            scheme = %record.scheme.as_str(),
            host = %host,
            "ignoring unapproved persisted OAuth api_base_url"
        );
        None
    });
    let extra_headers = match record.scheme {
        OAuthScheme::OpenAiChatGpt | OAuthScheme::Xai => Vec::new(),
        OAuthScheme::KimiCodeCn | OAuthScheme::KimiCodeGlobal => kimi::inference_headers(record),
        OAuthScheme::GitHubCopilot => copilot::inference_headers(),
    };
    ResolvedBearerToken {
        token: record.access_token(),
        expires_at_secs: record.expires_at_secs,
        base_url,
        extra_headers,
    }
}

fn is_expiring(record: &AuthRecord, now_secs: u64) -> bool {
    record
        .expires_at_secs
        .is_some_and(|exp| exp <= now_secs.saturating_add(EXPIRY_SKEW_SECS))
}

struct RefreshFileLock {
    _file: std::fs::File,
}

async fn acquire_refresh_file_lock(
    store: &AuthStore,
    key: &AccountKey,
) -> Result<RefreshFileLock, AuthError> {
    use std::fs::{OpenOptions, TryLockError};

    let digest = token_fingerprint(&SecretString::new(key.table_key()));
    let path = store
        .path()
        .with_file_name(format!(".auth-refresh-{}.lock", &digest[..16]));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| AuthError::Store(format!("{}: {err}", parent.display())))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|err| AuthError::Store(format!("{}: {err}", path.display())))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(RefreshFileLock { _file: file }),
            Err(TryLockError::WouldBlock) if started.elapsed() < Duration::from_secs(35) => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => {
                return Err(AuthError::Store(format!(
                    "timed out or failed locking OAuth refresh for `{key}`: {err}"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::TokenMaterial;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use vela_protocol::SecretString;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn singleflight_refreshes_once_across_concurrent_callers_and_401_fingerprint()
    -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let mut record = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("stale-token"),
                refresh_token: Some(SecretString::new("rt-1")),
                expires_at_secs: Some(now_epoch_secs().saturating_add(3600)),
                scopes: vec![openai::REQUIRED_PLAN_SCOPE.into()],
            },
        );
        record.client_id = Some("oaiapp_1".into());
        store.upsert(&record)?;
        let stale_fp = token_fingerprint(&record.access_token());

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_hits = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&server_hits);
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let _ = req.into_body().collect().await?;
                        let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
                        let payload = URL_SAFE_NO_PAD.encode(
                            serde_json::json!({ "scope": openai::PLAN_SCOPES })
                                .to_string()
                                .as_bytes(),
                        );
                        let body = serde_json::json!({
                            "access_token": format!("{header}.{payload}.sig-{n}"),
                            "refresh_token": format!("rt-{}", n + 1),
                            "expires_in": 3600,
                            "scope": openai::PLAN_SCOPES,
                        })
                        .to_string();
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let refresher = Arc::new(AuthRefresher::new(store).with_openai_endpoints(
            OpenAiEndpoints {
                authorize_url: format!("http://{addr}/auth"),
                token_url: format!("http://{addr}/token"),
                resource: openai::DEFAULT_RESOURCE.to_owned(),
            },
        ));

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let r = Arc::clone(&refresher);
            let fp = stale_fp.clone();
            tasks.push(tokio::spawn(async move {
                r.resolve(&AuthResolveToken {
                    scheme: OAuthScheme::OpenAiChatGpt,
                    account: "default".into(),
                    force_refresh: true,
                    rejected_fingerprint: Some(fp),
                })
                .await
            }));
        }

        let mut tokens = Vec::new();
        for task in tasks {
            tokens.push(task.await??.token.expose().to_owned());
        }
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            tokens
                .iter()
                .all(|t| t == &tokens[0] && t.ends_with(".sig-1"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn refresh_does_not_resurrect_account_logged_out_mid_request() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let mut record = AuthRecord::new(
            OAuthScheme::OpenAiChatGpt,
            "default",
            TokenMaterial {
                access_token: SecretString::new("stale-token"),
                refresh_token: Some(SecretString::new("rt-1")),
                expires_at_secs: Some(now_epoch_secs().saturating_add(3600)),
                scopes: vec![openai::REQUIRED_PLAN_SCOPE.into()],
            },
        );
        record.client_id = Some("oaiapp_1".into());
        store.upsert(&record)?;
        let rejected = token_fingerprint(&record.access_token());

        let started = Arc::new(tokio::sync::Notify::new());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_started = Arc::clone(&started);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let started = Arc::clone(&server_started);
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let started = Arc::clone(&started);
                    async move {
                        let _ = req.into_body().collect().await?;
                        started.notify_one();
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let body = serde_json::json!({
                            "access_token": "fresh-token",
                            "refresh_token": "rt-2",
                            "expires_in": 3600,
                            "scope": openai::PLAN_SCOPES,
                        })
                        .to_string();
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let refresher = Arc::new(AuthRefresher::new(store.clone()).with_openai_endpoints(
            OpenAiEndpoints {
                authorize_url: format!("http://{addr}/auth"),
                token_url: format!("http://{addr}/token"),
                resource: openai::DEFAULT_RESOURCE.to_owned(),
            },
        ));
        let task = {
            let refresher = Arc::clone(&refresher);
            tokio::spawn(async move {
                refresher
                    .resolve(&AuthResolveToken {
                        scheme: OAuthScheme::OpenAiChatGpt,
                        account: "default".into(),
                        force_refresh: true,
                        rejected_fingerprint: Some(rejected),
                    })
                    .await
            })
        };
        started.notified().await;
        store.remove(&record.key())?;
        let result = task.await?;
        server.abort();

        assert!(matches!(result, Err(AuthError::NotLoggedIn { .. })));
        assert!(store.get(&record.key())?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn copilot_refresh_returns_dynamic_endpoint_and_headers() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = AuthStore::new(dir.path().join("auth.toml"));
        let record = AuthRecord::new(
            OAuthScheme::GitHubCopilot,
            "default",
            TokenMaterial {
                access_token: SecretString::new("tid=expired"),
                refresh_token: Some(SecretString::new("ghu_ok")),
                expires_at_secs: Some(1),
                scopes: vec!["read:user".into()],
            },
        );
        store.upsert(&record)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let service = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(
                    br#"{"token":"tid=fresh","expires_at":1999999999,"endpoints":{"api":"https://api.enterprise.githubcopilot.com"}}"#,
                ))))
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });

        let refresher = AuthRefresher::new(store).with_copilot_endpoints(CopilotEndpoints {
            device_code_url: format!("http://{addr}/device"),
            access_token_url: format!("http://{addr}/access"),
            copilot_token_url: format!("http://{addr}/copilot"),
            client_id: "cid".into(),
        });
        let resolved = refresher
            .resolve(&AuthResolveToken {
                scheme: OAuthScheme::GitHubCopilot,
                account: "default".into(),
                force_refresh: false,
                rejected_fingerprint: None,
            })
            .await?;
        let _ = server.await;
        assert_eq!(resolved.token.expose(), "tid=fresh");
        assert_eq!(
            resolved.base_url.as_deref(),
            Some("https://api.enterprise.githubcopilot.com")
        );
        assert!(
            resolved
                .extra_headers
                .iter()
                .any(|(k, v)| k == "Copilot-Integration-Id" && v == "vscode-chat")
        );
        Ok(())
    }
}
