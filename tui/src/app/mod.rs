//! Thin application shell (`app`): CLI entry, file logging, `TerminalGuard`, and main loop.

mod auth;
mod cli;
mod files;
mod headless;
mod logging;
mod runner;
#[cfg(unix)]
mod sudo_prompt;
mod terminal;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tracing::info;
use vela_core::{VelaCore, VelaError};

use crate::APP_VERSION_LABEL;
use crate::config::UiLanguage;
use crate::i18n;
use crate::input::{InputEngine, InputError};
use crate::state::{
    ConfigSyncManager, ResumeTarget, StateEngine, StateError, TuiConfigLoadOutcome,
};
use crate::ui::{UiEngine, UiError};

pub use cli::{CliOptions, cli_help_text, parse_cli_args};
pub use logging::{LogGuard, init_file_logging, init_file_logging_with_level, resolve_log_dir};
pub use runner::{AppRunner, TimerDeadlines};
pub use terminal::{
    SoftCursorBackend, TerminalGuard, install_panic_hook, restore_terminal_best_effort,
};

use runner::wait_shutdown_signal;

/// Runs the private sudo askpass entry point when invoked through its helper name.
#[doc(hidden)]
#[must_use]
pub fn run_sudo_askpass_helper() -> Option<std::process::ExitCode> {
    #[cfg(unix)]
    return sudo_prompt::helper_main();
    #[cfg(not(unix))]
    None
}

const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const TUI_WORKER_THREADS: usize = 2;

fn tui_worker_threads() -> usize {
    std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&count| count > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(1, |count| count.get().min(TUI_WORKER_THREADS))
        })
}

pub(super) fn build_tui_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(tui_worker_threads())
        .thread_name("vela-tui-worker")
        .enable_all()
        .build()
}

/// Top-level error raised by the `app` shell during startup, event loop, or terminal IO.
#[derive(Debug, Error)]
pub enum AppError {
    /// Invalid CLI flag or argument.
    #[error("{0}")]
    Cli(String),
    /// Error booting or interacting with `vela-core`.
    #[error("vela-core error: {0}")]
    Core(#[from] VelaError),
    /// Error from the `state` subsystem.
    #[error("state error: {0}")]
    State(#[from] StateError),
    /// Error from the `input` subsystem.
    #[error("input error: {0}")]
    Input(#[from] InputError),
    /// Error from the `ui` rendering subsystem.
    #[error("ui error: {0}")]
    Ui(#[from] UiError),
    /// Underlying terminal or runtime IO failure.
    #[error("terminal io failed: {0}")]
    Io(#[from] std::io::Error),
    /// Localized summary with the original runtime error available as its source.
    #[error("{message}")]
    Localized {
        /// User-facing message.
        message: String,
        /// Original error.
        #[source]
        source: Box<Self>,
    },
}

impl AppError {
    fn localized(self, language: UiLanguage) -> Self {
        let (id, detail) = match &self {
            Self::Cli(_) | Self::Localized { .. } => return self,
            Self::Core(VelaError::Config(error)) => (
                "cli-core-config-error",
                format!("{}: {}", error.location, error.message),
            ),
            Self::Core(error) => ("cli-core-error", error.to_string()),
            Self::State(error) => ("cli-state-error", error.to_string()),
            Self::Input(error) => ("cli-input-error", error.to_string()),
            Self::Ui(error) => ("cli-ui-error", error.to_string()),
            Self::Io(error) => ("cli-io-error", error.to_string()),
        };
        Self::Localized {
            message: i18n::format(language, id, &[("error", &detail)]).into_owned(),
            source: Box::new(self),
        }
    }
}

/// Runs the complete `vela-tui` application lifecycle from CLI parsing through two-phase shutdown.
///
/// # Errors
/// Returns [`AppError`] if CLI parsing, `VelaCore::boot`, terminal setup, or main loop fails.
pub fn run_cli() -> Result<(), AppError> {
    let (opts, error) = cli::parse_options(std::env::args_os());
    if let Some(error) = error {
        return Err(AppError::Cli(
            error.display(cli_language(&opts)).into_owned(),
        ));
    }
    if let Some(auth_cmd) = &opts.auth_command {
        return auth::run_auth_command(&opts, auth_cmd);
    }
    if opts.show_help {
        println!("{}", i18n::text(cli_language(&opts), "cli-help"));
        return Ok(());
    }
    if opts.show_version {
        println!("{APP_VERSION_LABEL}");
        return Ok(());
    }
    if opts.show_paths {
        let language = cli_language(&opts);
        return files::run_show_paths(&opts, language).map_err(|error| error.localized(language));
    }
    if opts.check_config {
        let language = cli_language(&opts);
        return files::run_check_config(&opts, language).map_err(|error| error.localized(language));
    }
    if opts.prompt.is_some() {
        let language = cli_language(&opts);
        return headless::run_prompt(opts, language).map_err(|error| error.localized(language));
    }

    run_with_options(opts)
}

fn cli_language(opts: &CliOptions) -> UiLanguage {
    opts.language.unwrap_or_else(|| {
        if opts.ignore_config {
            return UiLanguage::default();
        }
        let working_directory = opts
            .working_directory
            .clone()
            .or_else(|| std::env::current_dir().ok());
        let (_, startup) =
            load_tui_startup(opts.tui_config.clone(), working_directory.as_deref(), false);
        startup.config.ui.language
    })
}

/// Executes the TUI runtime with parsed [`CliOptions`].
///
/// # Errors
/// Returns [`AppError`] if kernel boot, terminal initialization, or runtime loop fails.
pub fn run_with_options(opts: CliOptions) -> Result<(), AppError> {
    let working_directory = match opts.working_directory.clone() {
        Some(path) => path,
        None => std::env::current_dir()
            .map_err(|error| AppError::Io(error).localized(opts.language.unwrap_or_default()))?,
    };
    let rebuilt_tui = if opts.rebuild_config {
        ConfigSyncManager::new(opts.tui_config.clone())
            .rebuild_if_invalid()
            .map_err(|error| AppError::Io(error).localized(opts.language.unwrap_or_default()))?
    } else {
        None
    };
    let startup = load_tui_startup(
        opts.tui_config.clone(),
        Some(&working_directory),
        opts.ignore_config,
    );
    let language = opts.language.unwrap_or(startup.1.config.ui.language);
    run_with_startup(opts, working_directory, startup, rebuilt_tui)
        .map_err(|error| error.localized(language))
}

fn load_tui_startup(
    explicit: Option<PathBuf>,
    working_directory: Option<&Path>,
    ignore_config: bool,
) -> (ConfigSyncManager, TuiConfigLoadOutcome) {
    let manager = ConfigSyncManager::new(explicit).with_ignore_config(ignore_config);
    let startup = manager.load_startup(working_directory);
    (manager, startup)
}

fn run_with_startup(
    opts: CliOptions,
    working_directory: PathBuf,
    startup: (ConfigSyncManager, TuiConfigLoadOutcome),
    rebuilt_tui: Option<(PathBuf, PathBuf)>,
) -> Result<(), AppError> {
    let _log_guard =
        init_file_logging_with_level(opts.log_dir.as_deref(), opts.log_level.as_deref());
    install_panic_hook();
    if let Some((path, backup)) = rebuilt_tui {
        info!(
            path = %path.display(),
            backup = %backup.display(),
            "rebuilt invalid tui.toml"
        );
    }

    let core_opts = files::build_core_options(&opts, &working_directory);

    info!(working_directory = %working_directory.display(), "booting VelaCore");
    let core = Arc::new(VelaCore::boot(core_opts)?);

    let rt = build_tui_runtime()?;

    let loop_result = rt.block_on(run_async_loop(
        Arc::clone(&core),
        working_directory,
        startup,
        (opts.core_config, opts.language, opts.resume),
    ));

    // Ensure spawned background tasks release cloned Arc<VelaCore> before synchronous shutdown.
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    info!("executing two-phase VelaCore::shutdown");
    match Arc::try_unwrap(core) {
        Ok(owned_core) => {
            let report = owned_core.shutdown();
            info!(?report, "VelaCore shutdown completed");
        }
        Err(shared_core) => {
            drop(shared_core);
        }
    }

    loop_result
}

async fn run_async_loop(
    core: Arc<VelaCore>,
    working_directory: PathBuf,
    startup: (ConfigSyncManager, TuiConfigLoadOutcome),
    (core_config, language, resume): (Option<PathBuf>, Option<UiLanguage>, Option<ResumeTarget>),
) -> Result<(), AppError> {
    let mut term = TerminalGuard::enter()?;
    let (mut state, startup_cmds) =
        StateEngine::boot_preloaded(core, working_directory, startup, language, resume)?;
    state.set_core_config_path(core_config);
    let input_cfg = state.store().config.tui_config.input.clone();
    let fps = state.store().config.tui_config.ui.fps;

    let (input, diagnostics) = InputEngine::start(input_cfg)?;
    for diag in diagnostics {
        tracing::warn!(?diag, "startup keymap diagnostic");
    }
    let ui = UiEngine::start(fps);

    let res = Box::pin(AppRunner::new(input, state, ui, startup_cmds).run(&mut term)).await;
    drop(term);
    res
}
