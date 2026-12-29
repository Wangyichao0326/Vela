//! Async TUI executor for interactive browser PKCE (`OpenAI` / `OpenRouter`) logins.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use vela_core::auth::openai::{self, AuthorizeRequest, CodeExchange, OpenAiEndpoints};
use vela_core::auth::openrouter;
use vela_core::auth::pkce::{CallbackParams, CallbackServer, PkcePair, parse_callback_url};
use vela_core::auth::{AccountKey, AuthError, AuthStore, http_client, try_open_browser};
use vela_core::protocol::SecretString;
use vela_core::protocol::contracts::config::OAuthScheme;
use vela_core::{CompanionPaths, ProcessEnv, resolve_user_config_path};

use super::events::{ManagementEvent, StateEvent};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Target OAuth login flow started from the provider modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthTarget {
    /// `OpenAI` "Sign in with `ChatGPT`" dynamic PKCE flow.
    OpenAi {
        /// Logical account slot inside `auth.toml`.
        account: String,
    },
    /// `OpenRouter` PKCE API-key provisioning flow.
    OpenRouter,
}

/// Sanitized result delivered back to the TUI reducer upon completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthResult {
    /// `OpenAI` credentials persisted in `auth.toml`.
    OpenAi {
        /// Account slot that was saved.
        account: String,
        /// Optional non-sensitive account label (e.g., email).
        label: Option<String>,
    },
    /// `OpenRouter` API key provisioned for inline saving (redacted in `Debug`).
    OpenRouter {
        /// Provisioned API key.
        api_key: SecretString,
    },
}

#[derive(Debug)]
struct ActiveLogin {
    cancel: CancellationToken,
    paste_tx: Option<oneshot::Sender<String>>,
    auth_url: Option<String>,
}

/// Tracks in-flight interactive OAuth login flows owned by `StateEngine`.
#[derive(Debug, Default)]
pub(crate) struct OAuthManager {
    core_config_path: Option<PathBuf>,
    active: HashMap<u64, ActiveLogin>,
}

impl OAuthManager {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_core_config_path(&mut self, path: Option<PathBuf>) {
        self.core_config_path = path;
    }

    pub(crate) fn start(
        &mut self,
        id: u64,
        target: OAuthTarget,
        tx: mpsc::UnboundedSender<StateEvent>,
    ) {
        self.cancel(id);
        let cancel = CancellationToken::new();
        let (paste_tx, paste_rx) = oneshot::channel::<String>();
        let store_path = self.auth_store_path();
        self.active.insert(
            id,
            ActiveLogin {
                cancel: cancel.clone(),
                paste_tx: Some(paste_tx),
                auth_url: None,
            },
        );
        tokio::spawn(async move {
            let outcome = match store_path {
                Ok(path) => run_login(id, target, path, (paste_rx, cancel), &tx)
                    .await
                    .map_err(|err| err.to_string()),
                Err(msg) => Err(msg),
            };
            let _ = tx.send(StateEvent::Management(ManagementEvent::OAuthFinished {
                id,
                outcome,
            }));
        });
    }

    pub(crate) fn record_started(&mut self, id: u64, auth_url: String) {
        if let Some(entry) = self.active.get_mut(&id) {
            entry.auth_url = Some(auth_url);
        }
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.active.remove(&id);
    }

    pub(crate) fn submit_callback(&mut self, id: u64, callback_url: String) {
        if let Some(entry) = self.active.get_mut(&id)
            && let Some(paste_tx) = entry.paste_tx.take()
        {
            let _ = paste_tx.send(callback_url);
        }
    }

    pub(crate) fn open_url(&self, id: u64) {
        if let Some(url) = self.active.get(&id).and_then(|e| e.auth_url.as_deref()) {
            let _ = try_open_browser(url);
        }
    }

    pub(crate) fn cancel(&mut self, id: u64) {
        if let Some(entry) = self.active.remove(&id) {
            entry.cancel.cancel();
        }
    }

    fn auth_store_path(&self) -> Result<PathBuf, String> {
        let core_path = match &self.core_config_path {
            Some(path) => path.clone(),
            None => resolve_user_config_path(&ProcessEnv)
                .ok_or_else(|| "unable to determine user config directory".to_owned())?,
        };
        Ok(CompanionPaths::for_config(&core_path).auth)
    }
}

async fn cancellable<T>(
    cancel: &CancellationToken,
    future: impl Future<Output = Result<T, AuthError>>,
) -> Result<T, AuthError> {
    tokio::pin!(future);
    tokio::select! {
        () = cancel.cancelled() => Err(AuthError::Cancelled),
        result = &mut future => result,
    }
}

async fn run_login(
    id: u64,
    target: OAuthTarget,
    auth_path: PathBuf,
    (paste_rx, cancel): (oneshot::Receiver<String>, CancellationToken),
    tx: &mpsc::UnboundedSender<StateEvent>,
) -> Result<OAuthResult, AuthError> {
    let pkce = PkcePair::generate()?;
    let server = CallbackServer::bind_loopback().await?;
    let redirect_uri = server.redirect_uri();

    match target {
        OAuthTarget::OpenAi { account } => {
            let store = AuthStore::new(auth_path);
            let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, account.clone());
            let existing = store.get(&key)?;
            let existing_client_id = existing.as_ref().and_then(|r| r.client_id.clone());
            let host_id = store.host_id()?;
            let endpoints = OpenAiEndpoints::default();
            let auth_url = openai::build_authorize_url(&AuthorizeRequest {
                endpoints: &endpoints,
                redirect_uri: &redirect_uri,
                code_challenge: &pkce.challenge,
                state: &pkce.state,
                client_id: existing_client_id.as_deref(),
                host_id: &host_id,
            })?;
            let callback = await_login_callback(
                id,
                auth_url,
                Some(pkce.state.clone()),
                (server, paste_rx, &cancel),
                tx,
            )
            .await?;
            let client_id = callback.client_id.or(existing_client_id);
            let outcome = {
                let client = http_client();
                let request = CodeExchange {
                    endpoints: &endpoints,
                    account: &account,
                    code: &callback.code,
                    code_verifier: pkce.verifier(),
                    redirect_uri: &redirect_uri,
                    client_id: client_id.as_deref(),
                    host_id: &host_id,
                };
                cancellable(&cancel, openai::exchange_code(&client, &request)).await?
            };
            if cancel.is_cancelled() {
                return Err(AuthError::Cancelled);
            }
            store.upsert(&outcome.record)?;
            Ok(OAuthResult::OpenAi {
                account,
                label: outcome.record.label,
            })
        }
        OAuthTarget::OpenRouter => {
            let auth_url = openrouter::build_authorize_url(
                openrouter::DEFAULT_AUTHORIZE_URL,
                &redirect_uri,
                &pkce.challenge,
            )?;
            let callback =
                await_login_callback(id, auth_url, None, (server, paste_rx, &cancel), tx).await?;
            let api_key = {
                let client = http_client();
                cancellable(
                    &cancel,
                    openrouter::exchange_code_for_key(
                        &client,
                        openrouter::DEFAULT_EXCHANGE_URL,
                        &callback.code,
                        pkce.verifier(),
                    ),
                )
                .await?
            };
            if cancel.is_cancelled() {
                return Err(AuthError::Cancelled);
            }
            Ok(OAuthResult::OpenRouter { api_key })
        }
    }
}

async fn await_login_callback(
    id: u64,
    auth_url: String,
    expected_state: Option<String>,
    (server, paste_rx, cancel): (
        CallbackServer,
        oneshot::Receiver<String>,
        &CancellationToken,
    ),
    tx: &mpsc::UnboundedSender<StateEvent>,
) -> Result<CallbackParams, AuthError> {
    let browser_opened = try_open_browser(&auth_url);
    let _ = tx.send(StateEvent::Management(ManagementEvent::OAuthStarted {
        id,
        auth_url,
        browser_opened,
    }));

    let cb_cancel = cancel.child_token();
    let cb_state = expected_state.clone();
    let cb_fut = server.wait_for_callback(cb_state, LOGIN_TIMEOUT, &cb_cancel);
    tokio::pin!(cb_fut);
    tokio::select! {
        res = &mut cb_fut => res,
        pasted = paste_rx => {
            cb_cancel.cancel();
            let raw = pasted.map_err(|_| AuthError::Cancelled)?;
            parse_callback_url(&raw, expected_state.as_deref())
        }
    }
}
