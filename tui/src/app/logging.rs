//! Non-blocking file logging initialization (`tracing-appender` + `tracing-subscriber`).
//!
//! Logs are written strictly to rotating files under the OS log directory and never to
//! `stdout`, keeping the full-screen terminal buffer clean.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// RAII guard retaining the background non-blocking log writer thread for process lifetime.
#[derive(Debug)]
pub struct LogGuard {
    _worker: Option<WorkerGuard>,
    log_dir: Option<PathBuf>,
}

impl LogGuard {
    /// Returns the resolved log directory path if file logging initialized successfully.
    #[must_use]
    pub fn log_dir(&self) -> Option<&Path> {
        self.log_dir.as_deref()
    }
}

/// Initializes non-blocking daily-rolling file logging without touching `stdout`.
///
/// If creating the log directory or registering the global `tracing` subscriber fails
/// (for instance, in read-only environments or when already initialized by tests), this
/// returns a disabled [`LogGuard`] without panicking.
#[must_use]
pub fn init_file_logging(explicit_dir: Option<&Path>) -> LogGuard {
    init_file_logging_with_level(explicit_dir, None)
}

/// Initializes non-blocking daily-rolling file logging with an optional explicit level filter.
#[must_use]
pub fn init_file_logging_with_level(
    explicit_dir: Option<&Path>,
    log_level: Option<&str>,
) -> LogGuard {
    let Some(dir) = explicit_dir.map(Path::to_path_buf).or_else(resolve_log_dir) else {
        return LogGuard {
            _worker: None,
            log_dir: None,
        };
    };

    if fs::create_dir_all(&dir).is_err() {
        return LogGuard {
            _worker: None,
            log_dir: None,
        };
    }

    let prefix = format!("vela-tui.{}.log", std::process::id());
    let file_appender = tracing_appender::rolling::daily(&dir, prefix);
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = match log_level {
        Some(level) => EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info")),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };

    let init_res = tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();

    if init_res.is_err() {
        return LogGuard {
            _worker: None,
            log_dir: Some(dir),
        };
    }

    LogGuard {
        _worker: Some(guard),
        log_dir: Some(dir),
    }
}

/// Resolves the cross-platform log directory for `vela-tui`.
#[must_use]
pub fn resolve_log_dir() -> Option<PathBuf> {
    resolve_log_dir_with_lookup(|key| env::var_os(key).map(|v| v.to_string_lossy().into_owned()))
}

fn resolve_log_dir_with_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Option<PathBuf> {
    let mut non_empty = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = non_empty("LOCALAPPDATA") {
            return Some(PathBuf::from(local).join("vela").join("logs"));
        }
        if let Some(appdata) = non_empty("APPDATA") {
            return Some(PathBuf::from(appdata).join("vela").join("logs"));
        }
        if let Some(profile) = non_empty("USERPROFILE").or_else(|| non_empty("HOME")) {
            return Some(PathBuf::from(profile).join(".vela").join("logs"));
        }
        None
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = non_empty("HOME") {
            return Some(
                PathBuf::from(home)
                    .join("Library")
                    .join("Logs")
                    .join("vela"),
            );
        }
        non_empty("XDG_STATE_HOME").map(|dir| PathBuf::from(dir).join("vela").join("logs"))
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = non_empty("XDG_STATE_HOME") {
            return Some(PathBuf::from(xdg).join("vela").join("logs"));
        }
        non_empty("HOME").map(|home| {
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("vela")
                .join("logs")
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn resolves_platform_log_dir_from_env() {
        let mut env_map = HashMap::new();
        env_map.insert("LOCALAPPDATA", "C:\\Users\\Alice\\AppData\\Local");
        env_map.insert("HOME", "/home/alice");
        env_map.insert("XDG_STATE_HOME", "/var/state");

        let resolved = resolve_log_dir_with_lookup(|k| env_map.get(k).map(|v| (*v).to_owned()));
        assert!(resolved.is_some());
        if let Some(path) = resolved {
            assert!(
                path.ends_with("vela\\logs")
                    || path.ends_with("vela/logs")
                    || path.ends_with("vela")
            );
        }
    }
}
