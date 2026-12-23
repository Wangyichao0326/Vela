//! Boundary error classification and sanitization for `Gateway` responses.

use serde::{Deserialize, Serialize};
use vela_protocol::SystemError;
use vela_protocol::contracts::policy::ApprovalSubmitError;

/// External error code returned inside [`GatewayError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GatewayErrorCode {
    /// Missing or invalid WebSocket handshake token.
    Unauthorized,
    /// Malformed JSON, unsupported protocol version, missing field, or unknown method.
    InvalidRequest,
    /// System is executing graceful shutdown and rejects new `run.start` requests.
    ShuttingDown,
    /// Target session already has an active run, pending init, or deletion lock.
    SessionBusy,
    /// Target session does not exist or is in trash.
    SessionNotFound,
    /// Requested agent profile is not registered in configuration.
    ProfileNotFound,
    /// Target pending approval does not exist or already resolved/expired.
    ApprovalNotFound,
    /// Submitted `ApprovalScope` violates policy security rules.
    InvalidApprovalScope,
    /// Underlying infrastructure or storage error (sanitized).
    InternalError,
}

/// Structured external error payload returned in `ServerResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayError {
    /// Machine-readable error classification.
    pub code: GatewayErrorCode,
    /// Human-readable error message.
    pub message: String,
    /// Whether retrying the request may succeed.
    pub retryable: bool,
}

impl GatewayError {
    /// Constructs a new [`GatewayError`].
    #[must_use]
    pub fn new(code: GatewayErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    /// Constructs an [`GatewayErrorCode::Unauthorized`] error.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(GatewayErrorCode::Unauthorized, message, false)
    }

    /// Constructs an [`GatewayErrorCode::InvalidRequest`] error.
    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(GatewayErrorCode::InvalidRequest, message, false)
    }

    /// Constructs a [`GatewayErrorCode::ShuttingDown`] error.
    #[must_use]
    pub fn shutting_down() -> Self {
        Self::new(
            GatewayErrorCode::ShuttingDown,
            "gateway is shutting down",
            false,
        )
    }

    /// Constructs a sanitized [`GatewayErrorCode::InternalError`] error.
    #[must_use]
    pub fn internal(message: impl Into<String>, retryable: bool) -> Self {
        Self::new(GatewayErrorCode::InternalError, message, retryable)
    }

    /// Maps a kernel [`SystemError`] to a boundary [`GatewayError`], redacting internal faults.
    #[must_use]
    pub fn from_system_error(err: &SystemError) -> Self {
        match err {
            SystemError::SessionBusy(msg) => {
                Self::new(GatewayErrorCode::SessionBusy, msg.clone(), true)
            }
            SystemError::SessionNotFound(id) => Self::new(
                GatewayErrorCode::SessionNotFound,
                format!("session not found: {id}"),
                false,
            ),
            SystemError::ProfileNotFound(id) => Self::new(
                GatewayErrorCode::ProfileNotFound,
                format!("profile not found: {id}"),
                false,
            ),
            SystemError::BusError(_) | SystemError::StorageError(_) => {
                Self::internal("internal infrastructure error", true)
            }
            SystemError::ModelProviderError { .. }
            | SystemError::SkillActivation(_)
            | SystemError::ContextOverflow(_)
            | SystemError::MaxStepsExceeded { .. }
            | SystemError::RunTimeout(_) => Self::internal(err.to_string(), false),
        }
    }

    /// Maps a policy [`ApprovalSubmitError`] to a boundary [`GatewayError`].
    #[must_use]
    pub fn from_approval_error(err: &ApprovalSubmitError) -> Self {
        match err {
            ApprovalSubmitError::NotFoundOrExpired(id) => Self::new(
                GatewayErrorCode::ApprovalNotFound,
                format!("pending approval not found or expired: {id}"),
                false,
            ),
            ApprovalSubmitError::InvalidScope(msg) => {
                Self::new(GatewayErrorCode::InvalidApprovalScope, msg.clone(), false)
            }
        }
    }
}
