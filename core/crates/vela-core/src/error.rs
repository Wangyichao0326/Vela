//! Error types surfaced by [`crate::VelaCore`] and [`crate::VelaClient`].

use thiserror::Error;
use vela_protocol::contracts::config::ConfigReloadError;
use vela_protocol::contracts::orchestrator::SessionTrashError;
use vela_protocol::contracts::session::SessionOpError;
use vela_protocol::{BusError, SystemError};

/// Top-level error returned when booting, driving, or querying [`crate::VelaCore`].
#[derive(Debug, Error)]
pub enum VelaError {
    /// Configuration loading, validation, or hot-reload failed.
    #[error("configuration error: {0}")]
    Config(#[from] ConfigReloadError),
    /// In-process bus routing, delivery, or mailbox failure.
    #[error("bus error: {0}")]
    Bus(#[from] BusError),
    /// Kernel subsystem initialization or domain failure.
    #[error("system error: {0}")]
    System(#[from] SystemError),
    /// MCP content request failure with a non-sensitive description.
    #[error("MCP: {0}")]
    Mcp(&'static str),
    /// Lock-protected session/folder trash error.
    #[error("trash error: {0}")]
    SessionTrash(#[from] SessionTrashError),
    /// Administrative session or folder operation error.
    #[error("session operation error: {0}")]
    SessionOp(#[from] SessionOpError),
    /// Startup assembly prerequisite failed (e.g. unresolved workspace or storage path).
    #[error("startup failure at {location}: {message}")]
    Startup {
        /// Component or configuration field where startup failed.
        location: String,
        /// Human-readable failure explanation.
        message: String,
    },
    /// Boot rejected because a core in this process is starting, running, or shutting down.
    #[error("a vela core is already starting, running, or shutting down in this process")]
    CoreAlreadyRunning,
    /// Operation rejected because the core runtime is already shutting down.
    #[error("vela core is shutting down")]
    ShuttingDown,
}

impl VelaError {
    pub(crate) fn startup(location: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Startup {
            location: location.into(),
            message: message.into(),
        }
    }
}

/// Machine-readable error classification for [`VelaCallError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VelaCallErrorCode {
    /// Malformed or invalid request payload.
    InvalidRequest,
    /// Core runtime is executing graceful shutdown.
    ShuttingDown,
    /// Target session already has an active run, pending init, or deletion lock.
    SessionBusy,
    /// Target session does not exist or resides in trash.
    SessionNotFound,
    /// Requested agent profile does not exist in configuration.
    ProfileNotFound,
    /// Pending approval does not exist or already resolved/expired.
    ApprovalNotFound,
    /// Submitted approval scope violates policy guardrails.
    InvalidApprovalScope,
    /// Internal infrastructure or execution error.
    InternalError,
}

/// Structured error returned inside a [`crate::VelaInbound::Response`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct VelaCallError {
    /// Machine-readable error code.
    pub code: VelaCallErrorCode,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Whether retrying the operation may succeed.
    pub retryable: bool,
}
