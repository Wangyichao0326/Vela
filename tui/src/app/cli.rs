//! Command-line argument parsing and option model for `vela-tui`.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;

use vela_core::SessionBackend;
use vela_protocol::{PolicyMode, ProfileId};

use crate::config::UiLanguage;
use crate::i18n::{self, UiText};
use crate::state::ResumeTarget;

use super::AppError;
use super::auth::{self, AuthCliCommand};

/// Parsed CLI options for the `vela-tui` binary.
#[allow(
    clippy::struct_excessive_bools,
    reason = "CLI option flags represent independent boolean switches"
)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliOptions {
    /// Explicit working directory (`--working-directory` / `-w` or positional `[DIR]`).
    pub working_directory: Option<PathBuf>,
    /// Explicit `tui.toml` path override (`--tui-config`).
    pub tui_config: Option<PathBuf>,
    /// Explicit `core.toml` path override (`--core-config`).
    pub core_config: Option<PathBuf>,
    /// Explicit default profile override (`--profile`).
    pub profile: Option<ProfileId>,
    /// Explicit default model override (`--model <provider/model>`).
    pub model: Option<String>,
    /// Explicit policy mode override (`--policy`).
    pub policy: Option<PolicyMode>,
    /// Explicit log level override (`--log-level`).
    pub log_level: Option<String>,
    /// Explicit session backend override (`--session-backend` / `--ephemeral`).
    pub session_backend: Option<SessionBackend>,
    /// Explicit `SQLite` database file or directory path override (`--session-db`).
    pub session_db: Option<PathBuf>,
    /// Explicit directory for rotating log files (`--log-dir`).
    pub log_dir: Option<PathBuf>,
    /// Process-local UI language override (`--lang`).
    pub language: Option<UiLanguage>,
    /// Optional session to resume on startup (`-c` / `--continue` or `-r` / `--resume`).
    pub resume: Option<ResumeTarget>,
    /// Optional non-interactive single-turn prompt (`-p` / `--prompt`).
    pub prompt: Option<String>,
    /// Ignore existing config files and force start with built-in defaults (`--ignore-config`).
    pub ignore_config: bool,
    /// Back up global settings and selections, restore defaults and start (`--rebuild-config`).
    pub rebuild_config: bool,
    /// Whether `--help` / `-h` was requested.
    pub show_help: bool,
    /// Whether `--version` / `-V` was requested.
    pub show_version: bool,
    /// Print resolved config, session DB, and log paths then exit (`--show-paths`).
    pub show_paths: bool,
    /// Validate configuration files, print a redacted summary, and exit (`--check-config`).
    pub check_config: bool,
    /// Optional `auth` subcommand (`vela auth login|status|logout`).
    pub auth_command: Option<AuthCliCommand>,
}

/// Parses CLI arguments from an arbitrary iterator (for deterministic testing).
///
/// # Errors
/// Returns [`AppError::Cli`] on unknown flags or missing option values.
pub fn parse_cli_args<I, S>(args: I) -> Result<CliOptions, AppError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let (opts, error) = parse_options(args);
    if let Some(error) = error {
        return Err(AppError::Cli(
            error
                .display(opts.language.unwrap_or_default())
                .into_owned(),
        ));
    }
    Ok(opts)
}

/// Returns the default English CLI usage text.
#[must_use]
pub fn cli_help_text() -> Cow<'static, str> {
    i18n::text(UiLanguage::English, "cli-help")
}

pub(super) fn parse_options(
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> (CliOptions, Option<UiText>) {
    let mut opts = CliOptions::default();
    let mut first_error = None;
    let mut iter = args.into_iter().map(Into::into).peekable();
    let _bin = iter.next();
    if iter
        .peek()
        .is_some_and(|arg| arg.to_string_lossy() == "auth")
    {
        let _ = iter.next();
        parse_auth_tail(iter, &mut opts, &mut first_error);
        return (opts, first_error);
    }
    let mut positional_only = false;

    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        if !positional_only && s == "auth" {
            parse_auth_tail(iter, &mut opts, &mut first_error);
            return (opts, first_error);
        }
        if !positional_only && s == "--" {
            positional_only = true;
            continue;
        }
        let res = if positional_only || s == "-" || !s.starts_with('-') {
            assign_positional_directory(&mut opts, arg)
        } else {
            parse_cli_option(&mut opts, &s, &mut iter)
        };
        if let Err(error) = res {
            first_error.get_or_insert(error);
        }
    }

    (opts, first_error)
}

fn parse_auth_tail(
    iter: impl Iterator<Item = OsString>,
    opts: &mut CliOptions,
    first_error: &mut Option<UiText>,
) {
    let mut iter = iter.peekable();
    let mut rest = Vec::new();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        if let Some((flag, value)) = s.strip_prefix("--").and_then(|body| body.split_once('=')) {
            let flag = format!("--{flag}");
            if matches!(flag.as_str(), "--core-config" | "--lang") {
                if let Err(error) = apply_inline_option(opts, &s, &flag, OsString::from(value)) {
                    first_error.get_or_insert(error);
                }
                continue;
            }
        }
        if matches!(s.as_str(), "--core-config" | "--lang") {
            match next_flag_value(&s, &mut iter) {
                Ok(value) => {
                    if let Err(error) = apply_value_option(opts, &s, value) {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
            continue;
        }
        rest.push(s);
    }
    if first_error.is_some() {
        return;
    }
    match auth::parse_auth_args(&rest) {
        Ok(cmd) => opts.auth_command = Some(cmd),
        Err(msg) => {
            *first_error = Some(UiText::Literal(msg));
        }
    }
}

fn assign_positional_directory(options: &mut CliOptions, arg: OsString) -> Result<(), UiText> {
    if options.working_directory.is_some() || arg.is_empty() {
        let text = arg.to_string_lossy().into_owned();
        return Err(UiText::with_args(
            "cli-unknown-argument",
            [("argument", text)],
        ));
    }
    options.working_directory = Some(PathBuf::from(arg));
    Ok(())
}

fn parse_cli_option(
    options: &mut CliOptions,
    raw_arg: &str,
    iter: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
) -> Result<(), UiText> {
    let (flag, inline_val) = match raw_arg.strip_prefix("--").and_then(|s| s.split_once('=')) {
        Some((name, val)) => (&raw_arg[..2 + name.len()], Some(OsString::from(val))),
        None => (raw_arg, None),
    };
    if let Some(val) = inline_val {
        return apply_inline_option(options, raw_arg, flag, val);
    }

    match flag {
        "-h" | "--help" => options.show_help = true,
        "-V" | "--version" => options.show_version = true,
        "-c" | "--continue" => options.resume = Some(ResumeTarget::Latest),
        "-r" | "--resume" => {
            let query = iter.next_if(|next| {
                let s = next.to_string_lossy();
                !s.is_empty() && !s.starts_with('-') && s != "." && s != ".."
            });
            options.resume = Some(match query {
                Some(q) => ResumeTarget::Query(q.to_string_lossy().into_owned()),
                None => ResumeTarget::Latest,
            });
        }
        "--ephemeral" => options.session_backend = Some(SessionBackend::InMemory),
        "--ignore-config" => options.ignore_config = true,
        "--rebuild-config" => options.rebuild_config = true,
        "--show-paths" => options.show_paths = true,
        "--check-config" => options.check_config = true,
        _ => {
            let val = next_flag_value(flag, iter)?;
            apply_value_option(options, flag, val)?;
        }
    }
    Ok(())
}

fn apply_inline_option(
    options: &mut CliOptions,
    raw_arg: &str,
    flag: &str,
    val: OsString,
) -> Result<(), UiText> {
    if val.is_empty() {
        return Err(UiText::with_args("cli-missing-value", [("flag", flag)]));
    }
    match flag {
        "--resume" => {
            options.resume = Some(ResumeTarget::Query(val.to_string_lossy().into_owned()));
            Ok(())
        }
        "--working-directory"
        | "--tui-config"
        | "--core-config"
        | "--profile"
        | "--model"
        | "--policy"
        | "--log-level"
        | "--session-backend"
        | "--session-db"
        | "--log-dir"
        | "--lang"
        | "--prompt" => apply_value_option(options, flag, val),
        _ => Err(UiText::with_args(
            "cli-unknown-argument",
            [("argument", raw_arg)],
        )),
    }
}

fn next_flag_value(
    flag: &str,
    iter: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
) -> Result<OsString, UiText> {
    if !is_value_flag(flag) {
        return Err(UiText::with_args(
            "cli-unknown-argument",
            [("argument", flag)],
        ));
    }
    iter.next_if(|value| !value.is_empty() && !value.to_string_lossy().starts_with("--"))
        .ok_or_else(|| UiText::with_args("cli-missing-value", [("flag", flag)]))
}

fn is_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "-w" | "--working-directory"
            | "--tui-config"
            | "--core-config"
            | "--profile"
            | "--model"
            | "--policy"
            | "--log-level"
            | "--session-backend"
            | "--session-db"
            | "--log-dir"
            | "--lang"
            | "-p"
            | "--prompt"
    )
}

fn apply_value_option(options: &mut CliOptions, flag: &str, arg: OsString) -> Result<(), UiText> {
    let raw = arg.to_string_lossy();
    match flag {
        "-w" | "--working-directory" => options.working_directory = Some(PathBuf::from(arg)),
        "--tui-config" => options.tui_config = Some(PathBuf::from(arg)),
        "--core-config" => options.core_config = Some(PathBuf::from(arg)),
        "--session-db" => options.session_db = Some(PathBuf::from(arg)),
        "--log-dir" => options.log_dir = Some(PathBuf::from(arg)),
        "-p" | "--prompt" => {
            if raw.trim().is_empty() {
                return Err(UiText::with_args("cli-missing-value", [("flag", flag)]));
            }
            options.prompt = Some(raw.into_owned());
        }
        "--profile" => {
            options.profile = Some(ProfileId::new(raw.as_ref()).map_err(|_| {
                UiText::with_args("cli-invalid-profile", [("profile", raw.as_ref())])
            })?);
        }
        "--model" => {
            options.model = Some(parse_model_flag(&raw).ok_or_else(|| {
                UiText::with_args("cli-invalid-model", [("model", raw.as_ref())])
            })?);
        }
        "--policy" => {
            options.policy = Some(parse_policy_mode_flag(&raw).ok_or_else(|| {
                UiText::with_args("cli-invalid-policy", [("policy", raw.as_ref())])
            })?);
        }
        "--log-level" => {
            options.log_level = Some(parse_log_level_flag(&raw).ok_or_else(|| {
                UiText::with_args("cli-invalid-log-level", [("level", raw.as_ref())])
            })?);
        }
        "--session-backend" => {
            options.session_backend = Some(parse_session_backend_flag(&raw).ok_or_else(|| {
                UiText::with_args("cli-invalid-session-backend", [("backend", raw.as_ref())])
            })?);
        }
        "--lang" => {
            options.language = Some(UiLanguage::parse(&raw).ok_or_else(|| {
                UiText::with_args("cli-invalid-language", [("language", raw.as_ref())])
            })?);
        }
        other => {
            return Err(UiText::with_args(
                "cli-unknown-argument",
                [("argument", other)],
            ));
        }
    }
    Ok(())
}

fn parse_model_flag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (provider, model) = trimmed.split_once('/')?;
    (!provider.trim().is_empty() && !model.trim().is_empty()).then(|| trimmed.to_owned())
}

fn parse_policy_mode_flag(raw: &str) -> Option<PolicyMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "interactive" => Some(PolicyMode::Interactive),
        "workspace" | "workspace_auto" | "workspace-auto" | "workspaceauto" => {
            Some(PolicyMode::WorkspaceAuto)
        }
        "full" | "full_auto" | "full-auto" | "fullauto" => Some(PolicyMode::FullAuto),
        _ => None,
    }
}

fn parse_log_level_flag(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trace" => Some("trace".to_owned()),
        "debug" => Some("debug".to_owned()),
        "info" => Some("info".to_owned()),
        "warn" => Some("warn".to_owned()),
        "error" => Some("error".to_owned()),
        _ => None,
    }
}

fn parse_session_backend_flag(raw: &str) -> Option<SessionBackend> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sqlite" => Some(SessionBackend::Sqlite),
        "in_memory" | "in-memory" | "inmemory" => Some(SessionBackend::InMemory),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_options_and_positional_directory() {
        let opts = parse_cli_args([
            "vela-tui",
            "--lang=zh",
            "--policy=interactive",
            "--profile=coder",
            "--model=openai/gpt-4o",
            "--log-level=debug",
            "--session-backend=sqlite",
            "--resume=my-session",
            "--prompt=summarize",
            ".",
        ]);
        assert!(opts.is_ok(), "{opts:?}");
        if let Ok(opts) = opts {
            assert_eq!(opts.language, Some(UiLanguage::Chinese));
            assert_eq!(opts.policy, Some(PolicyMode::Interactive));
            assert_eq!(opts.profile.as_ref().map(ProfileId::as_str), Some("coder"));
            assert_eq!(opts.model.as_deref(), Some("openai/gpt-4o"));
            assert_eq!(opts.log_level.as_deref(), Some("debug"));
            assert_eq!(opts.session_backend, Some(SessionBackend::Sqlite));
            assert_eq!(opts.resume, Some(ResumeTarget::Query("my-session".into())));
            assert_eq!(opts.prompt.as_deref(), Some("summarize"));
            assert_eq!(opts.working_directory, Some(PathBuf::from(".")));
        }
    }

    #[test]
    fn auth_subcommand_accepts_global_core_config_before_or_after() {
        let before = parse_cli_args([
            "vela-tui",
            "--core-config",
            "/tmp/custom-core.toml",
            "auth",
            "status",
        ]);
        assert!(before.is_ok(), "{before:?}");
        if let Ok(opts) = before {
            assert_eq!(
                opts.core_config,
                Some(PathBuf::from("/tmp/custom-core.toml"))
            );
            assert_eq!(opts.auth_command, Some(AuthCliCommand::Status));
        }

        let after = parse_cli_args([
            "vela-tui",
            "auth",
            "status",
            "--core-config=/tmp/other-core.toml",
        ]);
        assert!(after.is_ok(), "{after:?}");
        if let Ok(opts) = after {
            assert_eq!(
                opts.core_config,
                Some(PathBuf::from("/tmp/other-core.toml"))
            );
            assert_eq!(opts.auth_command, Some(AuthCliCommand::Status));
        }
    }

    #[test]
    fn parses_resume_with_double_dash_or_positional_directory() {
        let dashed = parse_cli_args(["vela-tui", "-c", "--", "-weird-dir"]);
        assert!(dashed.is_ok(), "{dashed:?}");
        if let Ok(opts) = dashed {
            assert_eq!(opts.resume, Some(ResumeTarget::Latest));
            assert_eq!(opts.working_directory, Some(PathBuf::from("-weird-dir")));
        }

        let resume_latest = parse_cli_args(["vela-tui", "-r", "."]);
        assert!(resume_latest.is_ok(), "{resume_latest:?}");
        if let Ok(opts) = resume_latest {
            assert_eq!(opts.resume, Some(ResumeTarget::Latest));
            assert_eq!(opts.working_directory, Some(PathBuf::from(".")));
        }
    }

    #[test]
    fn rejects_invalid_flags_duplicate_working_directory_and_empty_inline_values() {
        assert!(parse_cli_args(["vela-tui", "--help=1"]).is_err());
        assert!(parse_cli_args(["vela-tui", "--lang="]).is_err());
        assert!(parse_cli_args(["vela-tui", "-p", "   "]).is_err());
        assert!(parse_cli_args(["vela-tui", "dir1", "dir2"]).is_err());
        assert!(parse_cli_args(["vela-tui", "-w", "dir1", "dir2"]).is_err());
        assert!(parse_cli_args(["vela-tui", "--model", "no-slash"]).is_err());
        assert!(parse_cli_args(["vela-tui", "--policy", "bad"]).is_err());
        assert!(parse_cli_args(["vela-tui", "--log-level", "verbose"]).is_err());
        assert!(parse_cli_args(["vela-tui", "--session-backend", "mem"]).is_err());
    }
}
