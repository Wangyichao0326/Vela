//! Cross-platform workspace and `SQLite` persistence path resolution.

use std::path::{Path, PathBuf};

use vela_config::EnvSource;
use vela_session::DEFAULT_SQLITE_FILENAME;

use crate::error::VelaError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum TargetOs {
    Unix,
    MacOs,
    Windows,
}

impl TargetOs {
    pub(crate) const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Unix
        }
    }
}

pub(crate) fn resolve_working_directory(explicit: Option<&Path>) -> Result<PathBuf, VelaError> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    std::env::current_dir().map_err(|err| {
        VelaError::startup(
            "working_directory",
            format!("failed to resolve current directory: {err}"),
        )
    })
}

pub(crate) fn resolve_sqlite_db_path(
    explicit_override: Option<&Path>,
    config_data_dir: Option<&Path>,
    env: &dyn EnvSource,
) -> Result<PathBuf, VelaError> {
    if let Some(path) = explicit_override {
        return Ok(path.to_path_buf());
    }
    if let Some(dir) = config_data_dir {
        return Ok(dir.to_path_buf());
    }
    default_os_sqlite_path(TargetOs::current(), env).ok_or_else(|| {
        VelaError::startup(
            "session.data_dir",
            "cannot determine default sqlite data directory from environment; \
             set VELA_SESSION_DIR, session.data_dir, or session.backend = \"in_memory\"",
        )
    })
}

fn non_empty_var(env: &dyn EnvSource, key: &str) -> Option<String> {
    env.get_var(key).filter(|v| !v.trim().is_empty())
}

fn default_os_sqlite_path(os: TargetOs, env: &dyn EnvSource) -> Option<PathBuf> {
    let xdg_data = non_empty_var(env, "XDG_DATA_HOME").map(|dir| {
        PathBuf::from(dir)
            .join("vela")
            .join(DEFAULT_SQLITE_FILENAME)
    });

    match os {
        TargetOs::Unix => xdg_data.or_else(|| {
            non_empty_var(env, "HOME").map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("vela")
                    .join(DEFAULT_SQLITE_FILENAME)
            })
        }),
        TargetOs::MacOs => xdg_data.or_else(|| {
            non_empty_var(env, "HOME").map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("vela")
                    .join(DEFAULT_SQLITE_FILENAME)
            })
        }),
        TargetOs::Windows => non_empty_var(env, "LOCALAPPDATA")
            .map(|dir| {
                PathBuf::from(dir)
                    .join("vela")
                    .join(DEFAULT_SQLITE_FILENAME)
            })
            .or_else(|| {
                non_empty_var(env, "APPDATA").map(|dir| {
                    PathBuf::from(dir)
                        .join("vela")
                        .join(DEFAULT_SQLITE_FILENAME)
                })
            })
            .or_else(|| {
                non_empty_var(env, "USERPROFILE")
                    .or_else(|| non_empty_var(env, "HOME"))
                    .map(|home| {
                        PathBuf::from(home)
                            .join(".vela")
                            .join(DEFAULT_SQLITE_FILENAME)
                    })
            }),
    }
}

#[cfg(test)]
mod tests {
    use vela_config::MapEnv;

    use super::*;

    #[test]
    fn unix_default_sqlite_path_prefers_xdg_data_home() {
        let env = MapEnv::new()
            .with_var("HOME", "/home/alice")
            .with_var("XDG_DATA_HOME", "/var/lib/xdg");
        assert_eq!(
            default_os_sqlite_path(TargetOs::Unix, &env),
            Some(PathBuf::from("/var/lib/xdg/vela/sessions.db"))
        );

        let home_only = MapEnv::new().with_var("HOME", "/home/alice");
        assert_eq!(
            default_os_sqlite_path(TargetOs::Unix, &home_only),
            Some(PathBuf::from("/home/alice/.local/share/vela/sessions.db"))
        );
    }

    #[test]
    fn macos_default_sqlite_path_uses_application_support() {
        let env = MapEnv::new().with_var("HOME", "/Users/alice");
        assert_eq!(
            default_os_sqlite_path(TargetOs::MacOs, &env),
            Some(PathBuf::from(
                "/Users/alice/Library/Application Support/vela/sessions.db"
            ))
        );

        let xdg = env.with_var("XDG_DATA_HOME", "/tmp/xdg");
        assert_eq!(
            default_os_sqlite_path(TargetOs::MacOs, &xdg),
            Some(PathBuf::from("/tmp/xdg/vela/sessions.db"))
        );
    }

    #[test]
    fn windows_default_sqlite_path_prefers_local_appdata() {
        let local = "C:\\Users\\Alice\\AppData\\Local";
        let roaming = "C:\\Users\\Alice\\AppData\\Roaming";
        let env = MapEnv::new()
            .with_var("LOCALAPPDATA", local)
            .with_var("APPDATA", roaming)
            .with_var("USERPROFILE", "C:\\Users\\Alice");
        assert_eq!(
            default_os_sqlite_path(TargetOs::Windows, &env),
            Some(PathBuf::from(local).join("vela").join("sessions.db"))
        );

        let no_local = MapEnv::new()
            .with_var("APPDATA", roaming)
            .with_var("USERPROFILE", "C:\\Users\\Alice");
        assert_eq!(
            default_os_sqlite_path(TargetOs::Windows, &no_local),
            Some(PathBuf::from(roaming).join("vela").join("sessions.db"))
        );
    }

    #[test]
    fn missing_env_and_overrides_refuses_silent_in_memory_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let env = MapEnv::new();
        let err = resolve_sqlite_db_path(None, None, &env)
            .err()
            .ok_or("expected startup error when env vars are missing")?;
        assert!(matches!(err, VelaError::Startup { .. }));
        Ok(())
    }
}
