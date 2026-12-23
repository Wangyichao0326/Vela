//! Cross-platform `tui.toml` path discovery, layered merge, security filtering, and `@` file scan.

mod loader;
mod scanner;

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::state::events::{ConfigSyncEvent, TuiConfigLoadOutcome, WorkingDirectoryFileEntry};

pub use loader::{discover_config_paths, load_tui_config_lenient, load_tui_config_strict};
pub(crate) use scanner::working_directory_walk;
pub use scanner::{
    MAX_WORKING_DIRECTORY_FILE_INDEX, MAX_WORKING_DIRECTORY_FILE_RESULTS,
    scan_working_directory_files_sync,
};

/// Discovered `tui.toml` candidate paths in ascending precedence order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigPathSet {
    /// User-global `tui.toml` path, if resolved.
    pub user_global: Option<PathBuf>,
    /// Optional project-local `.vela/tui.toml` path (`[shell]` overrides stripped).
    pub project_local: Option<PathBuf>,
    /// Optional explicit override path (`VELA_TUI_CONFIG` / `--tui-config`).
    pub explicit_override: Option<PathBuf>,
}

/// Error raised during synchronous or asynchronous `tui.toml` loading.
#[derive(Debug, Error)]
pub enum ConfigSyncError {
    /// Underlying filesystem IO error.
    #[error("config io error at {path}: {source}")]
    Io {
        /// Target file path.
        path: String,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },
    /// TOML deserialization failure.
    #[error("invalid tui.toml syntax at {path}: {message}")]
    Parse {
        /// Target file path.
        path: String,
        /// TOML error message.
        message: String,
    },
}

/// Configuration synchronization and working-directory file-scan coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigSyncManager {
    explicit_override: Option<PathBuf>,
    ignore_config: bool,
}

impl ConfigSyncManager {
    /// Creates a [`ConfigSyncManager`] with an optional CLI/env explicit `tui.toml` override path.
    #[must_use]
    pub const fn new(explicit_override: Option<PathBuf>) -> Self {
        Self {
            explicit_override,
            ignore_config: false,
        }
    }

    /// Configures whether `tui.toml` loading should be skipped in favor of built-in defaults.
    #[must_use]
    pub const fn with_ignore_config(mut self, ignore_config: bool) -> Self {
        self.ignore_config = ignore_config;
        self
    }

    /// Returns the explicit override path, if configured.
    #[must_use]
    pub fn explicit_override(&self) -> Option<&PathBuf> {
        self.explicit_override.as_ref()
    }

    /// Backs up and rebuilds the target `tui.toml` only if it exists and is invalid.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if backing up or writing the rebuilt `tui.toml` fails.
    pub fn rebuild_if_invalid(&self) -> std::io::Result<Option<(PathBuf, PathBuf)>> {
        loader::rebuild_tui_config_if_invalid(self.explicit_override.as_deref())
    }

    /// Synchronously discovers and loads `tui.toml` with safe fallback diagnostics.
    #[must_use]
    pub fn load_startup(&self, working_directory: Option<&Path>) -> TuiConfigLoadOutcome {
        if self.ignore_config {
            return TuiConfigLoadOutcome {
                config: crate::config::TuiConfig::default(),
                diagnostics: Vec::new(),
            };
        }
        let paths = discover_config_paths(working_directory, self.explicit_override.as_deref());
        load_tui_config_lenient(&paths)
    }

    /// Asynchronously reloads and validates `tui.toml` off the main UI loop.
    pub async fn reload_async(&self, working_directory: Option<PathBuf>) -> ConfigSyncEvent {
        if self.ignore_config {
            return ConfigSyncEvent::Reloaded(Ok(TuiConfigLoadOutcome {
                config: crate::config::TuiConfig::default(),
                diagnostics: Vec::new(),
            }));
        }
        let explicit = self.explicit_override.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let paths = discover_config_paths(working_directory.as_deref(), explicit.as_deref());
            load_tui_config_strict(&paths)
        })
        .await
        .map_err(|err| format!("config reload task panicked: {err}"))
        .and_then(|res| res.map_err(|err| err.to_string()));

        ConfigSyncEvent::Reloaded(outcome)
    }

    /// Asynchronously scans `working_directory` respecting `.gitignore` for `@` completion.
    ///
    /// The full entry list is cached by the store; prefix filtering then happens in memory per
    /// keystroke, so this walk only runs on a cache miss or after the index goes stale.
    pub async fn scan_working_directory_files(
        &self,
        working_directory: PathBuf,
    ) -> ConfigSyncEvent {
        let root_clone = working_directory.clone();
        let entries: Vec<WorkingDirectoryFileEntry> = tokio::task::spawn_blocking(move || {
            scan_working_directory_files_sync(&root_clone, MAX_WORKING_DIRECTORY_FILE_INDEX)
        })
        .await
        .unwrap_or_default();

        ConfigSyncEvent::WorkingDirectoryFilesScanned {
            working_directory,
            entries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn merges_layers_and_strips_workspace_shell_section() {
        let Ok(temp) = tempfile::tempdir() else {
            return;
        };
        let global_path = temp.path().join("global_tui.toml");
        let ws_dir = temp.path().join("repo");
        let ws_cfg_dir = ws_dir.join(".vela");
        if fs::create_dir_all(&ws_cfg_dir).is_err() {
            return;
        }
        let ws_cfg_path = ws_cfg_dir.join("tui.toml");

        let _ = fs::write(
            &global_path,
            "
[ui]
fps = 120

[shell]
shell_card_max_lines = 500
",
        );
        let _ = fs::write(
            &ws_cfg_path,
            "
[shell]
shell_card_max_lines = 5
",
        );

        let paths = ConfigPathSet {
            user_global: Some(global_path),
            project_local: Some(ws_cfg_path),
            explicit_override: None,
        };
        let outcome = load_tui_config_lenient(&paths);
        assert_eq!(outcome.config.ui.fps, 120);
        assert_eq!(outcome.config.shell.shell_card_max_lines, 500);
        assert_eq!(outcome.diagnostics.len(), 1);
    }

    #[test]
    fn lenient_load_falls_back_on_syntax_error_while_strict_rejects() {
        let Ok(temp) = tempfile::tempdir() else {
            return;
        };
        let bad_path = temp.path().join("bad.toml");
        let _ = fs::write(&bad_path, "[ui\nfps = broken");

        let paths = ConfigPathSet {
            user_global: Some(bad_path),
            project_local: None,
            explicit_override: None,
        };
        let lenient = load_tui_config_lenient(&paths);
        assert_eq!(lenient.config.ui.fps, 60);
        assert_ne!(lenient.diagnostics.len(), 0);

        let strict = load_tui_config_strict(&paths);
        assert!(strict.is_err());
    }

    #[test]
    fn scanner_respects_gitignore_and_returns_full_index() {
        let Ok(temp) = tempfile::tempdir() else {
            return;
        };
        let root = temp.path();
        let _ = fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n");
        let _ = fs::create_dir_all(root.join("src"));
        let _ = fs::create_dir_all(root.join("ignored_dir"));
        let _ = fs::create_dir_all(root.join(".git"));
        let _ = fs::write(root.join("src").join("main.rs"), "fn main() {}");
        let _ = fs::write(root.join("ignored_dir").join("secret.rs"), "secret");
        let _ = fs::write(root.join("app.log"), "noise");
        let _ = fs::write(root.join(".git").join("HEAD"), "ref: refs/heads/main");

        let all = scan_working_directory_files_sync(root, 32);
        let paths: Vec<&str> = all.iter().map(|e| e.relative_path.as_str()).collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"src"));
        assert!(!paths.contains(&"ignored_dir/secret.rs"));
        assert!(!paths.contains(&"app.log"));
        assert!(!paths.contains(&".git"));
        assert!(!paths.iter().any(|p| p.starts_with(".git/")));

        // The walk stops at the requested cap instead of materialising an unbounded index.
        assert_eq!(scan_working_directory_files_sync(root, 1).len(), 1);
        assert_eq!(scan_working_directory_files_sync(root, 0).len(), 0);
    }

    #[test]
    fn ignore_config_skips_tui_toml_and_rebuild_fixes_only_invalid_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let tui_cfg = temp.path().join("tui.toml");
        fs::write(&tui_cfg, "[ui\nfps = broken")?;

        let ignored = ConfigSyncManager::new(Some(tui_cfg.clone())).with_ignore_config(true);
        let outcome = ignored.load_startup(Some(temp.path()));
        assert_eq!(outcome.diagnostics.len(), 0);
        assert_eq!(outcome.config.ui.fps, 60);

        let manager = ConfigSyncManager::new(Some(tui_cfg.clone()));
        let rebuilt = manager.rebuild_if_invalid()?;
        assert!(rebuilt.is_some());
        assert!(temp.path().join("tui.toml.bak").exists());
        let strict = load_tui_config_strict(&ConfigPathSet {
            user_global: None,
            project_local: None,
            explicit_override: Some(tui_cfg.clone()),
        });
        assert!(strict.is_ok());

        // Valid tui.toml is preserved untouched.
        fs::write(&tui_cfg, "[ui]\nlanguage = \"zh\"\n")?;
        assert_eq!(manager.rebuild_if_invalid()?, None);
        assert!(fs::read_to_string(&tui_cfg)?.contains("zh"));
        Ok(())
    }
}
