//! Platform command wrapper construction for supervised shell invocations.

use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Stdio;

use process_wrap::tokio::{CommandWrap, KillOnDrop};

/// Prefix that pins PowerShell's stdout encoding to UTF-8, so captured output decodes losslessly
/// instead of inheriting the console's ANSI code page (e.g. GBK).
#[cfg(windows)]
const POWERSHELL_UTF8_PREAMBLE: &str = "[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); ";

/// Builds the wrapper a `shell` invocation spawns: pinned CWD, no stdin, no controlling
/// terminal (a fresh Unix session, so reading `/dev/tty` fails instead of blocking), piped
/// output, and session / job-object isolation with kill-on-drop.
///
/// Fallible only on Windows, where the `pwsh` executable must be located; on Unix the standard
/// `sh` is always there, so the `Result` is a platform artifact rather than a real error path.
/// Exempting the lint here beats splitting into two signatures and two diverging call sites.
#[cfg_attr(not(windows), allow(clippy::unnecessary_wraps))]
pub(super) fn build_wrapped_command(command: &str, cwd: &Path) -> io::Result<CommandWrap> {
    #[cfg(windows)]
    let mut wrap = CommandWrap::with_new(find_pwsh()?, |c| {
        c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("{POWERSHELL_UTF8_PREAMBLE}{command}"));
    });
    #[cfg(not(windows))]
    let mut wrap = CommandWrap::with_new("sh", |c| {
        c.arg("-c").arg(command);
    });

    wrap.command_mut()
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    wrap.wrap(process_wrap::tokio::JobObject);
    #[cfg(unix)]
    wrap.wrap(process_wrap::tokio::ProcessSession);
    wrap.wrap(KillOnDrop);
    Ok(wrap)
}

#[cfg(windows)]
fn find_pwsh() -> io::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .filter_map(|dir| std::path::absolute(dir).ok())
        .map(|dir| dir.join("pwsh.exe"));
    let installed = ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join(r"PowerShell\7\pwsh.exe"));
    on_path
        .chain(installed)
        .find(|exe| exe.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "PowerShell 7 (pwsh.exe) was not found. Install PowerShell 7 or add it to PATH.",
            )
        })
}
