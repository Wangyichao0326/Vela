//! Non-interactive CLI subcommands: `vela auth login|status|logout`.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use vela_core::auth::device_flow::DeviceAuthorization;
use vela_core::auth::login::{self, LoginInteraction, LoginOutcome};
use vela_core::auth::pkce::{CallbackParams, CallbackServer, parse_callback_url};
use vela_core::auth::providers::{self, OAuthProviderSpec};
use vela_core::auth::{
    AccountKey, AuthError, AuthStore, now_epoch_secs, save_openrouter_api_key, try_open_browser,
};
use vela_core::{CompanionPaths, ProcessEnv, resolve_user_config_path};

use super::{AppError, CliOptions};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Parsed `vela auth` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthCliCommand {
    /// Authenticate a provider via browser OAuth / PKCE or device flow.
    Login {
        /// Target provider descriptor from `OAUTH_PROVIDERS`.
        provider: &'static OAuthProviderSpec,
        /// Logical account slot inside `auth.toml`.
        account: String,
        /// Print URL and read pasted callback (or skip auto-open) instead of opening a browser.
        no_browser: bool,
    },
    /// Show non-sensitive summaries of stored OAuth accounts.
    Status,
    /// Remove persisted OAuth credentials for an account slot.
    Logout {
        /// Target provider descriptor from `OAUTH_PROVIDERS`.
        provider: &'static OAuthProviderSpec,
        /// Logical account slot inside `auth.toml`.
        account: String,
    },
}

fn supported_cli_names() -> String {
    providers::OAUTH_PROVIDERS
        .iter()
        .map(|p| p.cli_name)
        .collect::<Vec<_>>()
        .join("|")
}

pub(super) fn parse_auth_args(args: &[String]) -> Result<AuthCliCommand, String> {
    let names = supported_cli_names();
    let Some(action) = args.first().map(String::as_str) else {
        return Err(format!(
            "usage: vela auth <login <{names}> [--account <name>] [--no-browser] | status | logout <{names}> [--account <name>]>"
        ));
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
    let names = supported_cli_names();
    let Some(raw_provider) = args.first() else {
        return Err(format!(
            "usage: vela auth login <{names}> [--account <name>] [--no-browser]"
        ));
    };
    let provider = providers::by_cli_name(raw_provider).ok_or_else(|| {
        format!("unsupported auth provider `{raw_provider}`; expected one of: {names}")
    })?;
    let (account, no_browser) = parse_account_flags(&args[1..], true, "login")?;
    Ok(AuthCliCommand::Login {
        provider,
        account,
        no_browser,
    })
}

fn parse_logout_args(args: &[String]) -> Result<AuthCliCommand, String> {
    let names = supported_cli_names();
    let Some(raw_provider) = args.first() else {
        return Err(format!(
            "usage: vela auth logout <{names}> [--account <name>]"
        ));
    };
    let provider = providers::by_cli_name(raw_provider)
        .ok_or_else(|| format!("unsupported auth provider `{raw_provider}`"))?;
    let (account, _) = parse_account_flags(&args[1..], false, "logout")?;
    Ok(AuthCliCommand::Logout { provider, account })
}

fn parse_account_flags(
    args: &[String],
    allow_no_browser: bool,
    subcommand: &str,
) -> Result<(String, bool), String> {
    let mut account = "default".to_owned();
    let mut no_browser = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-browser" if allow_no_browser => no_browser = true,
            "--account" => {
                let next = args
                    .get(i + 1)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "--account requires a non-empty value".to_owned())?;
                next.clone_into(&mut account);
                i += 1;
            }
            flag => {
                if let Some(val) = flag.strip_prefix("--account=") {
                    let trimmed = val.trim();
                    if trimmed.is_empty() {
                        return Err("--account requires a non-empty value".to_owned());
                    }
                    trimmed.clone_into(&mut account);
                } else {
                    return Err(format!(
                        "unknown flag `{flag}` for `vela auth {subcommand}`"
                    ));
                }
            }
        }
        i += 1;
    }
    Ok((account, no_browser))
}

pub(super) fn run_auth_command(opts: &CliOptions, cmd: &AuthCliCommand) -> Result<(), AppError> {
    let core_path = resolve_core_path(opts)?;
    let companions = CompanionPaths::for_config(&core_path);
    let store = AuthStore::new(companions.auth);

    match cmd {
        AuthCliCommand::Status => print_status(&store),
        AuthCliCommand::Logout { provider, account } => run_logout(&store, provider, account),
        AuthCliCommand::Login {
            provider,
            account,
            no_browser,
        } => {
            print_provider_notices(provider);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let cancel = CancellationToken::new();
            let interaction = CliInteraction {
                no_browser: *no_browser,
            };
            let outcome = rt
                .block_on(login::run_login(
                    provider,
                    &store,
                    account,
                    &cancel,
                    &interaction,
                ))
                .map_err(|e| AppError::Cli(e.to_string()))?;
            handle_login_outcome(outcome, provider, &store, &core_path, &companions.providers)
        }
    }
}

fn run_logout(
    store: &AuthStore,
    provider: &OAuthProviderSpec,
    account: &str,
) -> Result<(), AppError> {
    let Some(scheme) = provider.scheme.filter(|_| provider.supports_logout) else {
        return Err(AppError::Cli(format!(
            "{} OAuth stores an API key directly in providers.toml; remove it there to log out.",
            provider.cli_name
        )));
    };
    let key = AccountKey::new(scheme, account.to_owned());
    let removed = store
        .remove(&key)
        .map_err(|e| AppError::Cli(e.to_string()))?;
    if removed {
        println!("Removed credentials for {key}.");
    } else {
        println!("No credentials stored for {key}.");
    }
    Ok(())
}

fn print_provider_notices(provider: &OAuthProviderSpec) {
    if provider.unofficial {
        println!(
            "Note: {} sign-in uses a community/unofficial integration with a public CLI/extension client_id.",
            provider.cli_name
        );
    }
    if let Some(env_var) = provider.client_id_env {
        println!("Override client_id via environment variable: {env_var}");
    }
}

fn handle_login_outcome(
    outcome: LoginOutcome,
    provider: &OAuthProviderSpec,
    store: &AuthStore,
    core_config_path: &std::path::Path,
    providers_path: &std::path::Path,
) -> Result<(), AppError> {
    match outcome {
        LoginOutcome::Stored {
            scheme,
            account,
            label,
        } => {
            let key = AccountKey::new(scheme, &account);
            println!(
                "Signed in to {} ({key}) and saved credentials to {}.",
                provider.cli_name,
                store.path().display()
            );
            if let Some(label) = label {
                println!("Account: {label}");
            }
            println!(
                "\nAdd this provider to {} if not already configured:\n\n[providers.{}]\npreset = \"{}\"\noauth = {{ scheme = \"{}\", account = \"{account}\" }}",
                providers_path.display(),
                provider.default_provider_name,
                provider.preset_id,
                scheme.as_str(),
            );
            Ok(())
        }
        LoginOutcome::ApiKey(api_key) => {
            save_openrouter_api_key(core_config_path, &api_key)
                .map_err(|e| AppError::Cli(e.to_string()))?;
            println!(
                "OpenRouter OAuth succeeded. Saved provisioned API key under [providers.openrouter] in {}.",
                providers_path.display()
            );
            Ok(())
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

struct CliInteraction {
    no_browser: bool,
}

impl LoginInteraction for CliInteraction {
    async fn await_pkce_callback(
        &self,
        server: CallbackServer,
        auth_url: String,
        expected_state: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<CallbackParams, AuthError> {
        println!("Authorize Vela at:\n\n  {auth_url}\n");
        if !self.no_browser && try_open_browser(&auth_url) {
            println!("Opened browser. Waiting for callback...");
            if !io::stdin().is_terminal() {
                return server
                    .wait_for_callback(expected_state, LOGIN_TIMEOUT, cancel)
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
            let callback_cancel = cancel.child_token();
            let callback_fut =
                server.wait_for_callback(expected_state.clone(), LOGIN_TIMEOUT, &callback_cancel);
            tokio::pin!(callback_fut);
            return tokio::select! {
                res = &mut callback_fut => res,
                line = line_rx => {
                    callback_cancel.cancel();
                    let line = line.map_err(|_| AuthError::Cancelled)?;
                    parse_callback_url(&line, expected_state.as_deref())
                }
            };
        }

        if !self.no_browser {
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

    fn on_device_code(&self, auth: &DeviceAuthorization) {
        let url = auth.open_url();
        println!(
            "Open this URL in your browser and enter the code below:\n\n  URL:  {url}\n  Code: {}\n",
            auth.user_code
        );
        if !self.no_browser && try_open_browser(url) {
            println!("Opened browser. Waiting for authorization...");
        } else {
            println!("Waiting for authorization...");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_subcommands_for_all_providers() {
        assert_eq!(
            parse_auth_args(&["status".to_owned()]),
            Ok(AuthCliCommand::Status)
        );
        for (raw, expected_preset) in [
            ("openai", "openai"),
            ("chatgpt", "openai"),
            ("openrouter", "openrouter"),
            ("xai", "xai"),
            ("grok", "xai"),
            ("kimi-cn", "kimi-code-plan-cn"),
            ("kimi", "kimi-code-plan-cn"),
            ("kimi-global", "kimi-code-plan-global"),
            ("copilot", "github-copilot"),
            ("github-copilot", "github-copilot"),
        ] {
            let parsed = parse_auth_args(&["login".to_owned(), raw.to_owned()]);
            assert!(
                matches!(
                    parsed,
                    Ok(AuthCliCommand::Login { provider, .. }) if provider.preset_id == expected_preset
                ),
                "unexpected result for `{raw}`: {parsed:?}"
            );
        }
        assert_eq!(
            parse_auth_args(&[
                "login".to_owned(),
                "copilot".to_owned(),
                "--account".to_owned(),
                " work ".to_owned(),
                "--no-browser".to_owned(),
            ]),
            Ok(AuthCliCommand::Login {
                provider: providers::by_preset_id("github-copilot")
                    .unwrap_or(&providers::OAUTH_PROVIDERS[0]),
                account: "work".to_owned(),
                no_browser: true,
            })
        );
        assert_eq!(
            parse_auth_args(&[
                "login".to_owned(),
                "xai".to_owned(),
                "--account= personal ".to_owned(),
            ]),
            Ok(AuthCliCommand::Login {
                provider: providers::by_preset_id("xai").unwrap_or(&providers::OAUTH_PROVIDERS[0]),
                account: "personal".to_owned(),
                no_browser: false,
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
