//! Vela `Session` module: folder-organized session metadata, two-stage trash lifecycle,
//! append-only step-atomic history persistence, and WAL-backed `SQLite` / in-memory storage.

mod config;
mod handle;
mod handlers;
mod metrics;
mod service;
mod store;
mod worker;

pub use config::{
    DEFAULT_SQLITE_FILENAME, SessionModuleConfig, SessionStorageBackend, SessionSyncMode,
};
pub use handle::SessionHandle;
pub use metrics::{SessionIoStats, SessionMetrics, SessionMetricsSnapshot};
pub use service::{SESSION_MODULE_ID, spawn_session_module};
