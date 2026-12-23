//! Startup configuration and storage backend options for `vela-session`.

use std::path::PathBuf;

/// Default `SQLite` database file name inside the configured data directory.
pub const DEFAULT_SQLITE_FILENAME: &str = "sessions.db";

/// Storage backend selection for the `Session` module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SessionStorageBackend {
    /// Durable `SQLite` WAL persistence backend (production default).
    #[default]
    Sqlite,
    /// Volatile in-memory backend for unit and integration tests.
    InMemory,
}

/// `SQLite` synchronous durability setting for `Session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SessionSyncMode {
    /// `PRAGMA synchronous = NORMAL` (balanced WAL performance and durability).
    #[default]
    Normal,
    /// `PRAGMA synchronous = FULL` (maximum power-loss durability).
    Full,
}

/// Startup configuration for mounting the `Session` module onto `BusRuntime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModuleConfig {
    /// Selected persistence backend.
    pub backend: SessionStorageBackend,
    /// Optional path to the `SQLite` database file (or directory containing `sessions.db`).
    /// When `None` with `Sqlite`, falls back to an in-memory `SQLite` database unless overridden.
    pub db_path: Option<PathBuf>,
    /// `SQLite` synchronous durability mode.
    pub sync_mode: SessionSyncMode,
    /// Default working directory assigned to new root sessions when omitted by `SessionCreate`.
    pub default_working_directory: PathBuf,
}

impl Default for SessionModuleConfig {
    fn default() -> Self {
        Self {
            backend: SessionStorageBackend::Sqlite,
            db_path: None,
            sync_mode: SessionSyncMode::Normal,
            default_working_directory: PathBuf::from("."),
        }
    }
}

impl SessionModuleConfig {
    /// Creates an in-memory `SessionModuleConfig` anchored at `default_working_directory`.
    #[must_use]
    pub fn in_memory(default_working_directory: impl Into<PathBuf>) -> Self {
        Self {
            backend: SessionStorageBackend::InMemory,
            db_path: None,
            sync_mode: SessionSyncMode::Normal,
            default_working_directory: default_working_directory.into(),
        }
    }

    /// Creates a `SQLite`-backed `SessionModuleConfig` storing data at `db_path`.
    #[must_use]
    pub fn sqlite(
        db_path: impl Into<PathBuf>,
        default_working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            backend: SessionStorageBackend::Sqlite,
            db_path: Some(db_path.into()),
            sync_mode: SessionSyncMode::Normal,
            default_working_directory: default_working_directory.into(),
        }
    }

    /// Sets the `SQLite` synchronous durability mode.
    #[must_use]
    pub const fn with_sync_mode(mut self, sync_mode: SessionSyncMode) -> Self {
        self.sync_mode = sync_mode;
        self
    }

    /// Resolves the effective `SQLite` database file path if `db_path` is set.
    #[must_use]
    pub fn resolved_sqlite_path(&self) -> Option<PathBuf> {
        self.db_path.as_ref().map(|path| {
            if path.is_dir() || path.extension().is_none() {
                path.join(DEFAULT_SQLITE_FILENAME)
            } else {
                path.clone()
            }
        })
    }
}
