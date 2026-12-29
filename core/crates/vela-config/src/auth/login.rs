//! Shared interactive login runner reused by both the CLI (`vela auth`) and TUI modal.

use std::future::Future;

use tokio_util::sync::CancellationToken;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::OAuthScheme;

use super::copilot::{self, CopilotEndpoints};
use super::device_flow::DeviceAuthorization;
use super::kimi::{self, KimiEndpoints, KimiRegion};
use super::openai::{self, AuthorizeRequest, CodeExchange, OpenAiEndpoints};
use super::openrouter;
use super::pkce::{CallbackParams, CallbackServer, PkcePair};
use super::providers::{AuthFlowKind, OAuthProviderSpec};
use super::xai::{self, XaiEndpoints};
use super::{AccountKey, AuthError, AuthStore, http_client};

/// Completed interactive login outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// OAuth tokens persisted into `auth.toml`.
    Stored {
        /// Persisted scheme.
        scheme: OAuthScheme,
        /// Account slot name.
        account: String,
        /// Optional non-sensitive account label.
        label: Option<String>,
    },
    /// Provisioned API key ready to save into `providers.toml`.
    ApiKey(SecretString),
}

/// Callback boundary implemented by CLI and TUI frontends.
pub trait LoginInteraction {
    /// Receives a browser URL prompt and waits for either the loopback server or manual paste.
    fn await_pkce_callback(
        &self,
        server: CallbackServer,
        auth_url: String,
        expected_state: Option<String>,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<CallbackParams, AuthError>> + Send;

    /// Called once a device code has been issued and before polling begins.
    fn on_device_code(&self, auth: &DeviceAuthorization);
}

/// Executes an interactive login for `spec` and persists tokens into `store` when applicable.
///
/// # Errors
///
/// Returns [`AuthError`] if initiating, awaiting, exchanging, or storing credentials fails.
pub async fn run_login(
    spec: &'static OAuthProviderSpec,
    store: &AuthStore,
    account: &str,
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    match spec.flow {
        AuthFlowKind::PkceCallback => run_openai_pkce(store, account, cancel, interaction).await,
        AuthFlowKind::PkceApiKey => run_openrouter_pkce(cancel, interaction).await,
        AuthFlowKind::DeviceCode => match spec.scheme {
            Some(OAuthScheme::Xai) => run_xai_device(store, account, cancel, interaction).await,
            Some(OAuthScheme::KimiCodeCn) => {
                run_kimi_device(store, account, KimiRegion::Cn, cancel, interaction).await
            }
            Some(OAuthScheme::KimiCodeGlobal) => {
                run_kimi_device(store, account, KimiRegion::Global, cancel, interaction).await
            }
            Some(OAuthScheme::GitHubCopilot) => {
                run_copilot_device(store, account, cancel, interaction).await
            }
            other => Err(AuthError::Protocol(format!(
                "unsupported device flow scheme: {other:?}"
            ))),
        },
    }
}

async fn cancellable<T>(
    cancel: &CancellationToken,
    future: impl Future<Output = Result<T, AuthError>>,
) -> Result<T, AuthError> {
    tokio::pin!(future);
    tokio::select! {
        () = cancel.cancelled() => Err(AuthError::Cancelled),
        res = &mut future => res,
    }
}

async fn run_openai_pkce(
    store: &AuthStore,
    account: &str,
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, account);
    let existing = store.get(&key)?;
    let existing_client_id = existing.as_ref().and_then(|r| r.client_id.clone());
    let host_id = store.host_id()?;
    let pkce = PkcePair::generate()?;
    let server = CallbackServer::bind_loopback().await?;
    let redirect_uri = server.redirect_uri();
    let endpoints = OpenAiEndpoints::default();
    let auth_url = openai::build_authorize_url(&AuthorizeRequest {
        endpoints: &endpoints,
        redirect_uri: &redirect_uri,
        code_challenge: &pkce.challenge,
        state: &pkce.state,
        client_id: existing_client_id.as_deref(),
        host_id: &host_id,
    })?;
    let callback = interaction
        .await_pkce_callback(server, auth_url, Some(pkce.state.clone()), cancel)
        .await?;
    let client_id = callback.client_id.or(existing_client_id);
    let client = http_client();
    let outcome = cancellable(
        cancel,
        openai::exchange_code(
            &client,
            &CodeExchange {
                endpoints: &endpoints,
                account,
                code: &callback.code,
                code_verifier: pkce.verifier(),
                redirect_uri: &redirect_uri,
                client_id: client_id.as_deref(),
                host_id: &host_id,
            },
        ),
    )
    .await?;
    if cancel.is_cancelled() {
        return Err(AuthError::Cancelled);
    }
    store.upsert(&outcome.record)?;
    Ok(LoginOutcome::Stored {
        scheme: OAuthScheme::OpenAiChatGpt,
        account: account.to_owned(),
        label: outcome.record.label,
    })
}

async fn run_openrouter_pkce(
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    let pkce = PkcePair::generate()?;
    let server = CallbackServer::bind_loopback().await?;
    let redirect_uri = server.redirect_uri();
    let auth_url = openrouter::build_authorize_url(
        openrouter::DEFAULT_AUTHORIZE_URL,
        &redirect_uri,
        &pkce.challenge,
        &pkce.state,
    )?;
    let callback = interaction
        .await_pkce_callback(server, auth_url, Some(pkce.state.clone()), cancel)
        .await?;
    let client = http_client();
    let api_key = cancellable(
        cancel,
        openrouter::exchange_code_for_key(
            &client,
            openrouter::DEFAULT_EXCHANGE_URL,
            &callback.code,
            pkce.verifier(),
        ),
    )
    .await?;
    if cancel.is_cancelled() {
        return Err(AuthError::Cancelled);
    }
    Ok(LoginOutcome::ApiKey(api_key))
}

async fn run_xai_device(
    store: &AuthStore,
    account: &str,
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    let client = http_client();
    let endpoints = XaiEndpoints::default();
    let auth = cancellable(cancel, xai::start_device_auth(&client, &endpoints)).await?;
    interaction.on_device_code(&auth);
    let record = xai::poll_device_auth(&client, &endpoints, account, &auth, cancel).await?;
    if cancel.is_cancelled() {
        return Err(AuthError::Cancelled);
    }
    let label = record.label.clone();
    store.upsert(&record)?;
    Ok(LoginOutcome::Stored {
        scheme: OAuthScheme::Xai,
        account: account.to_owned(),
        label,
    })
}

async fn run_kimi_device(
    store: &AuthStore,
    account: &str,
    region: KimiRegion,
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    let device_id = store.device_id()?;
    let client = http_client();
    let endpoints = KimiEndpoints::for_region(region);
    let auth = cancellable(
        cancel,
        kimi::start_device_auth(&client, &endpoints, &device_id),
    )
    .await?;
    interaction.on_device_code(&auth);
    let record =
        kimi::poll_device_auth(&client, &endpoints, (account, &device_id), &auth, cancel).await?;
    if cancel.is_cancelled() {
        return Err(AuthError::Cancelled);
    }
    store.upsert(&record)?;
    Ok(LoginOutcome::Stored {
        scheme: region.scheme(),
        account: account.to_owned(),
        label: record.label,
    })
}

async fn run_copilot_device(
    store: &AuthStore,
    account: &str,
    cancel: &CancellationToken,
    interaction: &(impl LoginInteraction + Sync),
) -> Result<LoginOutcome, AuthError> {
    let client = http_client();
    let endpoints = CopilotEndpoints::default();
    let auth = cancellable(cancel, copilot::start_device_auth(&client, &endpoints)).await?;
    interaction.on_device_code(&auth);
    let record = copilot::poll_and_exchange(&client, &endpoints, account, &auth, cancel).await?;
    if cancel.is_cancelled() {
        return Err(AuthError::Cancelled);
    }
    store.upsert(&record)?;
    Ok(LoginOutcome::Stored {
        scheme: OAuthScheme::GitHubCopilot,
        account: account.to_owned(),
        label: record.label,
    })
}
