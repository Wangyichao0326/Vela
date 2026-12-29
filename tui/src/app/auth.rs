//! Non-interactive CLI subcommands: `vela auth login|status|logout`.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use vela_core::auth::openai::{self, AuthorizeRequest, CodeExchange, OpenAiEndpoints};
use vela_core::auth::openrouter;
use vela_core::auth::pkce::{CallbackServer, PkcePair, parse_callback_url};
use vela_core::auth::{
    AccountKey, AuthError, AuthStore, http_client, now_epoch_secs, save_openrouter_api_key,
    try_open_browser,
};
use vela_core::protocol::contracts::config::OAuthScheme;
use vela_core::{CompanionPaths, ProcessEnv, resolve_user_config_path};

use super::{AppError, CliOptions};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Supported providers accepted by `vela auth login` / `vela auth logout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProviderArg {
    /// `OpenAI` "Sign in with `ChatGPT`" dynamic PKCE OAuth.
    OpenAi,
    /// `OpenRouter` PKCE API-key provisioning.
    OpenRouter,
}

impl AuthProviderArg {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "chatgpt" => Some(Self::OpenAi),
            "openrouter" => Some(Self::OpenRouter),
            _ => None,
        }
    }
}

/// Parsed `vela auth` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthCliCommand {
    /// Authenticate a provider via browser OAuth / PKCE.
    Login {
        /// Target provider.
        provider: AuthProviderArg,
        /// Logical account slot inside `auth.toml`.
        account: String,
        /// Print URL and read pasted callback instead of opening a browser.
        no_browser: bool,
    },
    /// Show non-sensitive summaries of stored OAuth accounts.
    Status,
    /// Remove persisted OAuth credentials for an account slot.
    Logout {
        /// Target provider.
        provider: AuthProviderArg,
        /// Logical account slot inside `auth.toml`.
        account: String,
    },
}

pub(super) fn parse_auth_args(args: &[String]) -> Result<AuthCliCommand, String> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err(
            "usage: vela auth <login <openai|openrouter> [--account <name>] [--no-browser] | status | logout <openai> [--account <name>]>"
                .to_owned(),
        );
    };
    match action {
        "status" if args.len() == 1 => Ok(AuthCliCommand::Status),
        "login" => parse_login_args(&args[1..]),
        "logout" => parse_logout_args(&args[1..]),
        other => Err(format!(
            "unknown auth subcommand `{other}`; expected `login`, `status`, or `logout`"
        )),
    }
}

fn parse_login_args(args: &[String]) -> Result<AuthCliCommand, String> {
    let Some(raw_provider) = args.first() else {
        return Err(
            "usage: vela auth login <openai|openrouter> [--account <name>] [--no-browser]"
                .to_owned(),
        );
    };
    let provider = AuthProviderArg::parse(raw_provider).ok_or_else(|| {
        format!("unsupported auth provider `{raw_provider}`; expected `openai` or `openrouter`")
    })?;
    let mut account = "default".to_owned();
    let mut no_browser = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--no-browser" => no_browser = true,
            "--account" => {
                let next = args
                    .get(i + 1)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "--account requires a non-empty value".to_owned())?;
                account.clone_from(next);
                i += 1;
            }
            flag => {
                if let Some(val) = flag.strip_prefix("--account=") {
                    if val.trim().is_empty() {
                        return Err("--account requires a non-empty value".to_owned());
                    }
                    val.clone_into(&mut account);
                } else {
                    return Err(format!("unknown flag `{flag}` for `vela auth login`"));
                }
            }
        }
        i += 1;
    }
    Ok(AuthCliCommand::Login {
        provider,
        account,
        no_browser,
    })
}

fn parse_logout_args(args: &[String]) -> Result<AuthCliCommand, String> {
    let Some(raw_provider) = args.first() else {
        return Err("usage: vela auth logout <openai> [--account <name>]".to_owned());
    };
    let provider = AuthProviderArg::parse(raw_provider)
        .ok_or_else(|| format!("unsupported auth provider `{raw_provider}`"))?;
    let mut account = "default".to_owned();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--account" => {
                let next = args
                    .get(i + 1)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "--account requires a non-empty value".to_owned())?;
                account.clone_from(next);
                i += 1;
            }
            flag => {
                if let Some(val) = flag.strip_prefix("--account=") {
                    if val.trim().is_empty() {
                        return Err("--account requires a non-empty value".to_owned());
                    }
                    val.clone_into(&mut account);
                } else {
                    return Err(format!("unknown flag `{flag}` for `vela auth logout`"));
                }
            }
        }
        i += 1;
    }
    Ok(AuthCliCommand::Logout { provider, account })
}

pub(super) fn run_auth_command(opts: &CliOptions, cmd: &AuthCliCommand) -> Result<(), AppError> {
    let core_path = resolve_core_path(opts)?;
    let companions = CompanionPaths::for_config(&core_path);
    let store = AuthStore::new(companions.auth);

    match cmd {
        AuthCliCommand::Status => print_status(&store),
        AuthCliCommand::Logout { provider, account } => match provider {
            AuthProviderArg::OpenAi => {
                let key = AccountKey::new(OAuthScheme::OpenAiChatGpt, account.clone());
                let removed = store.remove(&key).map_err(|e| AppError::Cli(e.to_string()))?;
                if removed {
                    println!("Removed credentials for {key}.");
                } else {
                    println!("No credentials stored for {key}.");
                }
                Ok(())
            }
            AuthProviderArg::OpenRouter => Err(AppError::Cli(
                "OpenRouter OAuth stores an API key directly in providers.toml; remove it there to log out."
                    .to_owned(),
            )),
        },
        AuthCliCommand::Login {
            provider,
            account,
            no_browser,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                match provider {
                    AuthProviderArg::OpenAi => {
                        login_openai(&store, account, *no_browser, &companions.providers).await
                    }
                    AuthProviderArg::OpenRouter => {
                        login_openrouter(*no_browser, &core_path, &companions.providers).await
                    }
                }
            })
            .map_err(|e| AppError::Cli(e.to_string()))
        }
    }
}

fn resolve_core_path(opts: &CliOptions) -> Result<PathBuf, AppError> {
    if let Some(path) = &opts.core_config {
        return Ok(path.clone());
    }
    resolve_user_config_path(&ProcessEnv)
        .ok_or_else(|| AppError::Cli("unable to determine user config directory".to_owned()))
}

fn print_status(store: &AuthStore) -> Result<(), AppError> {
    let summaries = store
        .list_summaries()
        .map_err(|e| AppError::Cli(e.to_string()))?;
    if summaries.is_empty() {
        println!("No OAuth accounts stored in {}.", store.path().display());
        return Ok(());
    }
    let now = now_epoch_secs();
    println!("Auth store: {}", store.path().display());
    for entry in summaries {
        let label = entry.label.as_deref().unwrap_or("-");
        let expiry = match entry.expires_at_secs {
            Some(exp) if exp <= now => "expired".to_owned(),
            Some(exp) => format!("expires in {}s", exp - now),
            None => "no expiry".to_owned(),
        };
        let refresh = if entry.has_refresh_token {
            "refreshable"
        } else {
            "no-refresh"
        };
        println!(
            "  {}:{}  label={label}  {expiry}  {refresh}  scopes={}",
            entry.scheme.as_str(),
            entry.account,
            entry.scopes.join(",")
        );
    }
    Ok(())
}

async fn login_openai(
    store: &AuthStore,
    account: &str,
    no_browser: bool,
    providers_path: &std::path::Path,
) -> Result<(), AuthError> {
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

    let callback = await_callback(server, &auth_url, Some(pkce.state.clone()), no_browser).await?;
    let client_id = callback.client_id.or(existing_client_id);
    let outcome = openai::exchange_code(
        &http_client(),
        &CodeExchange {
            endpoints: &endpoints,
            account,
            code: &callback.code,
            code_verifier: pkce.verifier(),
            redirect_uri: &redirect_uri,
            client_id: client_id.as_deref(),
            host_id: &host_id,
        },
    )
    .await?;

    store.upsert(&outcome.record)?;
    println!(
        "Signed in to OpenAI ({key}) and saved credentials to {}.",
        store.path().display()
    );
    if let Some(label) = &outcome.record.label {
        println!("Account: {label}");
    }
    println!(
        "\nAdd this provider to {} if not already configured:\n\n[providers.openai-sub]\npreset = \"openai\"\noauth = {{ scheme = \"open_ai_chat_gpt\", account = \"{account}\" }}",
        providers_path.display()
    );
    Ok(())
}

async fn login_openrouter(
    no_browser: bool,
    core_config_path: &std::path::Path,
    providers_path: &std::path::Path,
) -> Result<(), AuthError> {
    let pkce = PkcePair::generate()?;
    let server = CallbackServer::bind_loopback().await?;
    let redirect_uri = server.redirect_uri();
    let auth_url = openrouter::build_authorize_url(
        openrouter::DEFAULT_AUTHORIZE_URL,
        &redirect_uri,
        &pkce.challenge,
    )?;

    let callback = await_callback(server, &auth_url, None, no_browser).await?;
    let api_key = openrouter::exchange_code_for_key(
        &http_client(),
        openrouter::DEFAULT_EXCHANGE_URL,
        &callback.code,
        pkce.verifier(),
    )
    .await?;

    save_openrouter_api_key(core_config_path, &api_key)?;
    println!(
        "OpenRouter OAuth succeeded. Saved provisioned API key under [providers.openrouter] in {}.",
        providers_path.display()
    );
    Ok(())
}

async fn await_callback(
    server: CallbackServer,
    auth_url: &str,
    expected_state: Option<String>,
    no_browser: bool,
) -> Result<vela_core::auth::pkce::CallbackParams, AuthError> {
    println!("Authorize Vela at:\n\n  {auth_url}\n");
    if !no_browser && try_open_browser(auth_url) {
        println!("Opened browser. Waiting for callback...");
        if !io::stdin().is_terminal() {
            let cancel = CancellationToken::new();
            return server
                .wait_for_callback(expected_state, LOGIN_TIMEOUT, &cancel)
                .await;
        }
        println!("If the browser did not open, paste the full callback URL here:");
        let _ = io::stdout().flush();
        let (line_tx, line_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let mut buf = String::new();
            let _ = io::stdin().lock().read_line(&mut buf);
            let _ = line_tx.send(buf);
        });
        let cancel = CancellationToken::new();
        let callback_cancel = cancel.child_token();
        let callback_fut =
            server.wait_for_callback(expected_state.clone(), LOGIN_TIMEOUT, &callback_cancel);
        tokio::pin!(callback_fut);
        let result = tokio::select! {
            res = &mut callback_fut => res,
            line = line_rx => {
                callback_cancel.cancel();
                let line = line.map_err(|_| AuthError::Cancelled)?;
                parse_callback_url(&line, expected_state.as_deref())
            }
        };
        cancel.cancel();
        return result;
    }

    if !no_browser {
        println!("Could not open browser automatically.");
    }
    print!("Paste the full callback URL after signing in: ");
    let _ = io::stdout().flush();
    let line = tokio::task::spawn_blocking(|| {
        let mut buf = String::new();
        let _ = io::stdin().lock().read_line(&mut buf);
        buf
    })
    .await
    .map_err(|_| AuthError::Cancelled)?;
    drop(server);
    parse_callback_url(&line, expected_state.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_subcommands() {
        assert_eq!(
            parse_auth_args(&["status".to_owned()]),
            Ok(AuthCliCommand::Status)
        );
        assert_eq!(
            parse_auth_args(&[
                "login".to_owned(),
                "openai".to_owned(),
                "--account".to_owned(),
                "work".to_owned(),
                "--no-browser".to_owned(),
            ]),
            Ok(AuthCliCommand::Login {
                provider: AuthProviderArg::OpenAi,
                account: "work".to_owned(),
                no_browser: true,
            })
        );
        assert_eq!(
            parse_auth_args(&[
                "login".to_owned(),
                "openrouter".to_owned(),
                "--account=personal".to_owned(),
            ]),
            Ok(AuthCliCommand::Login {
                provider: AuthProviderArg::OpenRouter,
                account: "personal".to_owned(),
                no_browser: false,
            })
        );
        assert_eq!(
            parse_auth_args(&["logout".to_owned(), "chatgpt".to_owned()]),
            Ok(AuthCliCommand::Logout {
                provider: AuthProviderArg::OpenAi,
                account: "default".to_owned(),
            })
        );
        assert!(parse_auth_args(&[]).is_err());
        assert!(parse_auth_args(&["login".to_owned(), "claude".to_owned()]).is_err());
        assert!(
            parse_auth_args(&[
                "login".to_owned(),
                "openai".to_owned(),
                "--account=".to_owned()
            ])
            .is_err()
        );
        assert!(parse_auth_args(&["status".to_owned(), "extra".to_owned()]).is_err());
    }
}
