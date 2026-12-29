//! Async TUI executor for interactive browser PKCE and RFC 8628 device-flow OAuth logins.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use vela_core::auth::device_flow::DeviceAuthorization;
use vela_core::auth::login::{self, LoginInteraction, LoginOutcome};
use vela_core::auth::pkce::{CallbackParams, CallbackServer, parse_callback_url};
use vela_core::auth::providers::{self, OAuthProviderSpec};
use vela_core::auth::{AuthError, AuthStore, try_open_browser};
use vela_core::protocol::SecretString;
use vela_core::protocol::contracts::config::OAuthScheme;
use vela_core::{CompanionPaths, ProcessEnv, resolve_user_config_path};

use super::events::{ManagementEvent, StateEvent};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Target OAuth login flow started from the provider modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthTarget {
    /// Matching preset ID inside `OAUTH_PROVIDERS`.
    pub preset_id: &'static str,
    /// Logical account slot inside `auth.toml`.
    pub account: String,
}

impl OAuthTarget {
    /// Resolves the declarative provider metadata for this login target.
    #[must_use]
    pub fn spec(&self) -> Option<&'static OAuthProviderSpec> {
        providers::by_preset_id(self.preset_id)
    }
}

/// Sanitized result delivered back to the TUI reducer upon completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthResult {
    /// OAuth credentials persisted in `auth.toml`.
    Stored {
        /// Persisted scheme.
        scheme: OAuthScheme,
        /// Account slot that was saved.
        account: String,
        /// Optional non-sensitive account label (e.g., email).
        label: Option<String>,
    },
    /// Provisioned API key for inline saving (redacted in `Debug`).
    ApiKey {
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

    pub(crate) fn refresh_accounts(&self, tx: mpsc::UnboundedSender<StateEvent>) {
        let store_path = self.auth_store_path();
        tokio::task::spawn_blocking(move || {
            let accounts = store_path
                .ok()
                .and_then(|path| AuthStore::new(path).list_summaries().ok())
                .map_or_else(BTreeSet::new, |list| {
                    list.into_iter().map(|s| (s.scheme, s.account)).collect()
                });
            let _ = tx.send(StateEvent::Management(
                ManagementEvent::OAuthAccountsLoaded { accounts },
            ));
        });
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
            let outcome = match (target.spec(), store_path) {
                (Some(spec), Ok(path)) => {
                    let store = AuthStore::new(path);
                    let interaction = TuiInteraction {
                        id,
                        tx: tx.clone(),
                        paste_rx: Mutex::new(Some(paste_rx)),
                    };
                    login::run_login(spec, &store, &target.account, &cancel, &interaction)
                        .await
                        .map(to_oauth_result)
                        .map_err(|err| err.to_string())
                }
                (None, _) => Err(format!("unsupported OAuth provider `{}`", target.preset_id)),
                (_, Err(msg)) => Err(msg),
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

fn to_oauth_result(outcome: LoginOutcome) -> OAuthResult {
    match outcome {
        LoginOutcome::Stored {
            scheme,
            account,
            label,
        } => OAuthResult::Stored {
            scheme,
            account,
            label,
        },
        LoginOutcome::ApiKey(api_key) => OAuthResult::ApiKey { api_key },
    }
}

struct TuiInteraction {
    id: u64,
    tx: mpsc::UnboundedSender<StateEvent>,
    paste_rx: Mutex<Option<oneshot::Receiver<String>>>,
}

impl LoginInteraction for TuiInteraction {
    async fn await_pkce_callback(
        &self,
        server: CallbackServer,
        auth_url: String,
        expected_state: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<CallbackParams, AuthError> {
        let browser_opened = try_open_browser(&auth_url);
        let _ = self
            .tx
            .send(StateEvent::Management(ManagementEvent::OAuthStarted {
                id: self.id,
                auth_url,
                browser_opened,
            }));
        let paste_rx = self.paste_rx.lock().ok().and_then(|mut slot| slot.take());
        let cb_cancel = cancel.child_token();
        let cb_state = expected_state.clone();
        let cb_fut = server.wait_for_callback(cb_state, LOGIN_TIMEOUT, &cb_cancel);
        let Some(paste_rx) = paste_rx else {
            return cb_fut.await;
        };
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

    fn on_device_code(&self, auth: &DeviceAuthorization) {
        let verification_uri = auth.open_url().to_owned();
        let browser_opened = try_open_browser(&verification_uri);
        let _ = self
            .tx
            .send(StateEvent::Management(ManagementEvent::OAuthDeviceCode {
                id: self.id,
                verification_uri,
                user_code: auth.user_code.clone(),
                browser_opened,
                expires_in_secs: auth.expires_in_secs,
            }));
    }
}
