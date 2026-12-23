//! Two-tier protocol error model (`ModelFacingError` and `SystemError`).

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::core::id::{ProfileId, SessionId};

/// Tier 1 model-facing error code returned inside `ToolResult` without aborting the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelErrorCode {
    /// Requested tool is unregistered or disallowed by the active profile allowlist.
    ToolNotFound,
    /// Tool arguments failed JSON parsing or schema/semantic validation.
    InvalidToolArgs,
    /// Tool execution failed (e.g., non-zero exit code, missing file, remote error).
    ToolExecFailed,
    /// Placeholder for an unsettled tool slot, never sent to the model.
    ToolPending,
    /// Single tool invocation exceeded its execution timeout.
    ToolTimedOut,
    /// Tool execution was cancelled by user, parent run, or system shutdown.
    ToolCancelled,
    /// Process crashed before tool completion could be persisted (reconciled at startup).
    ToolInterrupted,
    /// Static rule denied the operation or human reviewer rejected approval.
    PolicyDenied,
    /// Delegated single-level sub-agent failed to start or finish.
    SubAgentFailed,
}

impl fmt::Display for ModelErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::ToolNotFound => "tool_not_found",
            Self::InvalidToolArgs => "invalid_tool_args",
            Self::ToolPending => "tool_pending",
            Self::ToolExecFailed => "tool_exec_failed",
            Self::ToolTimedOut => "tool_timed_out",
            Self::ToolCancelled => "tool_cancelled",
            Self::ToolInterrupted => "tool_interrupted",
            Self::PolicyDenied => "policy_denied",
            Self::SubAgentFailed => "sub_agent_failed",
        };
        f.write_str(label)
    }
}

/// Tier 1 business/execution error fed back to the model for autonomous recovery.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{code}: {message}")]
pub struct ModelFacingError {
    /// Structured error classification.
    pub code: ModelErrorCode,
    /// Human- and model-readable error details.
    pub message: String,
    /// Hint indicating whether retrying the operation may succeed.
    pub retryable: bool,
}

impl ModelFacingError {
    /// Constructs a new [`ModelFacingError`].
    #[must_use]
    pub fn new(code: ModelErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    /// Constructs a [`ModelErrorCode::ToolNotFound`] error.
    #[must_use]
    pub fn tool_not_found(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::ToolNotFound, message, false)
    }

    /// Constructs a [`ModelErrorCode::InvalidToolArgs`] error.
    #[must_use]
    pub fn invalid_tool_args(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::InvalidToolArgs, message, true)
    }

    /// Constructs a [`ModelErrorCode::ToolExecFailed`] error.
    #[must_use]
    pub fn tool_exec_failed(message: impl Into<String>, retryable: bool) -> Self {
        Self::new(ModelErrorCode::ToolExecFailed, message, retryable)
    }

    /// Constructs a [`ModelErrorCode::ToolTimedOut`] error.
    #[must_use]
    pub fn tool_timed_out(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::ToolTimedOut, message, true)
    }

    /// Constructs a [`ModelErrorCode::ToolCancelled`] error.
    #[must_use]
    pub fn tool_cancelled(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::ToolCancelled, message, false)
    }

    /// Constructs a [`ModelErrorCode::ToolInterrupted`] error.
    #[must_use]
    pub fn tool_interrupted(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::ToolInterrupted, message, false)
    }

    /// Constructs a [`ModelErrorCode::PolicyDenied`] error.
    #[must_use]
    pub fn policy_denied(message: impl Into<String>) -> Self {
        Self::new(ModelErrorCode::PolicyDenied, message, false)
    }

    /// Constructs a [`ModelErrorCode::SubAgentFailed`] error.
    #[must_use]
    pub fn sub_agent_failed(message: impl Into<String>, retryable: bool) -> Self {
        Self::new(ModelErrorCode::SubAgentFailed, message, retryable)
    }
}

/// Infrastructure routing or delivery error originating from `Bus`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BusError {
    /// No handler is currently registered for the target `Opcode`.
    #[error("no handler registered for opcode {opcode_name}")]
    NoHandler {
        /// Readable name of the target opcode.
        opcode_name: String,
    },
    /// Command `Opcode` already has an active registered handler.
    #[error("opcode conflict for {opcode_name}")]
    OpcodeConflict {
        /// Readable name of the conflicting opcode.
        opcode_name: String,
    },
    /// Target mailbox has been closed or the module has shut down.
    #[error("mailbox closed for {target}")]
    MailboxClosed {
        /// Name or identifier of the target mailbox/module.
        target: String,
    },
    /// Target mailbox queue remained full beyond the send timeout.
    #[error("backpressure timeout delivering to {target}")]
    BackpressureTimeout {
        /// Name or identifier of the target mailbox/module.
        target: String,
    },
    /// Handler dropped its reply handle without sending a response.
    #[error("reply handle dropped for opcode {opcode_name}")]
    ReplyDropped {
        /// Readable name of the command opcode whose reply was dropped.
        opcode_name: String,
    },
}

/// Tier 2 fatal system error that immediately terminates the active run cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SystemError {
    /// Target session is locked by an active run, pending init, deletion gate, or global limit.
    #[error("session is busy: {0}")]
    SessionBusy(String),
    /// Target session does not exist or is in the trash.
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    /// Requested profile identifier is not registered in configuration.
    #[error("profile not found: {0}")]
    ProfileNotFound(ProfileId),
    /// Model provider authentication, quota, queue, content filter, or transport failure.
    #[error("model provider error: {message}")]
    ModelProviderError {
        /// Optional provider identifier where the failure occurred.
        provider: Option<String>,
        /// Error description.
        message: String,
    },
    /// Prompt still exceeds the model context window after masking and compaction.
    #[error("context overflow: {0}")]
    ContextOverflow(String),
    /// An explicitly requested skill could not be prepared.
    #[error("skill activation failed: {0}")]
    SkillActivation(String),
    /// Session persistence read/write or integrity failure.
    #[error("storage error: {0}")]
    StorageError(String),
    /// Internal `Bus` routing or mailbox delivery failure.
    #[error("bus error: {0}")]
    BusError(#[from] BusError),
    /// Run reached the profile `max_steps` limit while still requesting tools.
    #[error("max steps exceeded ({max_steps})")]
    MaxStepsExceeded {
        /// Configured step limit that was reached.
        max_steps: u32,
    },
    /// Run exceeded its execution or wall-clock timeout limit.
    #[error("run timeout: {0}")]
    RunTimeout(String),
}

impl SystemError {
    /// Constructs a [`SystemError::ModelProviderError`] without a provider tag.
    #[must_use]
    pub fn model_provider(message: impl Into<String>) -> Self {
        Self::ModelProviderError {
            provider: None,
            message: message.into(),
        }
    }

    /// Constructs a [`SystemError::ModelProviderError`] with a provider tag.
    #[must_use]
    pub fn model_provider_for(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::ModelProviderError {
            provider: Some(provider.into()),
            message: message.into(),
        }
    }
}
