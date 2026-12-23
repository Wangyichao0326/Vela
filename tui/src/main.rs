//! Binary entrypoint for the Vela TUI.

use std::process::ExitCode;

use vela_tui::app::{restore_terminal_best_effort, run_cli, run_sudo_askpass_helper};

fn main() -> ExitCode {
    if let Some(code) = run_sudo_askpass_helper() {
        return code;
    }
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            restore_terminal_best_effort();
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
