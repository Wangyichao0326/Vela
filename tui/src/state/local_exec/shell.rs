//! Shared shell selection and arguments for PTY and redirected execution.

use std::ffi::OsStr;
#[cfg(windows)]
use std::path::PathBuf;

pub(super) enum Shell {
    #[cfg(windows)]
    PowerShell(PathBuf),
    #[cfg(windows)]
    Cmd,
    #[cfg(not(windows))]
    Sh,
}

impl Shell {
    pub(super) fn detect() -> Self {
        #[cfg(windows)]
        {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let on_path = std::env::split_paths(&path)
                .filter_map(|dir| std::path::absolute(dir).ok())
                .map(|dir| dir.join("pwsh.exe"));
            let installed = ["ProgramW6432", "ProgramFiles"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|dir| PathBuf::from(dir).join(r"PowerShell\7\pwsh.exe"));
            Self::from_candidates(on_path.chain(installed))
        }
        #[cfg(not(windows))]
        {
            Self::Sh
        }
    }

    #[cfg(windows)]
    fn from_candidates(candidates: impl IntoIterator<Item = PathBuf>) -> Self {
        candidates
            .into_iter()
            .find(|exe| exe.is_file())
            .map_or(Self::Cmd, Self::PowerShell)
    }

    pub(super) fn program(&self) -> &OsStr {
        match self {
            #[cfg(windows)]
            Self::PowerShell(path) => path.as_os_str(),
            #[cfg(windows)]
            Self::Cmd => OsStr::new("cmd.exe"),
            #[cfg(not(windows))]
            Self::Sh => OsStr::new("sh"),
        }
    }

    // `Cmd` is the only shell without an escape character, so the `None` arm is
    // reachable on Windows; non-Windows targets compile only the `Sh` arm, and
    // clippy then reads the return type as needless wrapping.
    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn word_escape(&self) -> Option<char> {
        match self {
            #[cfg(windows)]
            Self::PowerShell(_) => Some('`'),
            #[cfg(windows)]
            Self::Cmd => None,
            #[cfg(not(windows))]
            Self::Sh => Some('\\'),
        }
    }

    pub(super) fn flags(&self, capture_directory: bool) -> &'static [&'static str] {
        match (self, capture_directory) {
            #[cfg(windows)]
            (Self::PowerShell(_), _) => &["-NoProfile", "-Command"],
            #[cfg(windows)]
            (Self::Cmd, true) => &["/D", "/U", "/S", "/C"],
            #[cfg(windows)]
            (Self::Cmd, false) => &["/C"],
            #[cfg(not(windows))]
            (Self::Sh, _) => &["-c"],
        }
    }
}

#[cfg(all(test, windows))]
mod tests;
