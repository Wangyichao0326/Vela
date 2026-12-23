//! Capability micro-contract for the `Policy` permission and approval guardrail module.

use std::path::PathBuf;

use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::core::envelope::{Command, Event};
use crate::core::error::SystemError;
use crate::core::id::{ApprovalId, RunId, SessionId, ToolCallId};
use crate::domain::execution::{ApprovalDecision, ApprovalScope, PolicyMode};
use crate::domain::tool::{ToolCall, ToolRiskLevel};

/// Final per-call verdict produced by [`PolicyCheck`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallVerdict {
    /// Execution is permitted.
    Allow {
        /// Optional matched rule or scope description.
        matched_rule: Option<String>,
    },
    /// Execution is denied and converted to Tier 1 `PolicyDenied`.
    Deny {
        /// Denial explanation.
        reason: String,
    },
}

/// Batch reply from [`PolicyCheck`], strictly matching `tool_calls` length and order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCheckReply {
    /// Ordered verdicts aligned one-to-one with `PolicyCheck.tool_calls`.
    pub verdicts: Vec<ToolCallVerdict>,
}

/// Evaluates a step's batch of ordinary tool calls through the four-layer policy funnel.
#[derive(Debug, Clone)]
pub struct PolicyCheck {
    /// Permission mode at the time of this check.
    pub policy_mode: PolicyMode,
    /// Expected configuration revision for stale-rule reconciliation.
    pub expected_config_revision: u64,
    /// Canonical working directory bound to the session.
    pub working_directory: PathBuf,
    /// Ordered list of ordinary tool calls to evaluate.
    pub tool_calls: Vec<ToolCall>,
    /// Cooperative cancellation token bound to the run.
    pub cancellation: CancellationToken,
}

impl Command for PolicyCheck {
    type Reply = Result<PolicyCheckReply, SystemError>;
}

/// Applies new modes to checks that are still in progress for the specified runs.
#[derive(Debug, Clone)]
pub struct PolicyUpdateModes {
    /// New effective modes, keyed by run ID.
    pub modes: Vec<(RunId, PolicyMode)>,
}

impl Command for PolicyUpdateModes {
    type Reply = ();
}

/// Acknowledgment returned after processing [`ApprovalSubmit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSubmitAck {
    /// Approval request identifier that was resolved.
    pub approval_id: ApprovalId,
}

/// Error returned when an [`ApprovalSubmit`] cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApprovalSubmitError {
    /// Target approval request does not exist or has already been resolved/cancelled.
    #[error("pending approval not found or expired: {0}")]
    NotFoundOrExpired(ApprovalId),
    /// Supplied `ApprovalScope` violates security constraints (e.g., `Tool` scope on `shell`).
    #[error("invalid approval scope: {0}")]
    InvalidScope(String),
}

/// Submits a human decision for a pending [`ApprovalRequired`] prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSubmit {
    /// Identifier of the pending approval prompt.
    pub approval_id: ApprovalId,
    /// Human decision.
    pub decision: ApprovalDecision,
}

impl Command for ApprovalSubmit {
    type Reply = Result<ApprovalSubmitAck, ApprovalSubmitError>;
}

/// Pending approval entry returned by [`PolicyListPending`] for reconnect reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApprovalItem {
    /// Unique approval request identifier.
    pub approval_id: ApprovalId,
    /// Session identifier of the waiting run (root or child).
    pub session_id: SessionId,
    /// Waiting run identifier.
    pub run_id: RunId,
    /// Waiting tool call identifier.
    pub tool_call_id: ToolCallId,
    /// Tool name awaiting approval.
    pub tool_name: String,
    /// Declared tool risk level.
    pub risk_level: ToolRiskLevel,
    /// Human-readable reason approval is requested.
    pub reason: String,
    /// Redacted argument summary.
    pub args_summary: String,
    /// Safe session-grant scopes offered to the user.
    pub suggested_scopes: Vec<ApprovalScope>,
}

/// Queries all currently pending approvals beneath a `root_session_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyListPending {
    /// Root session identifier (includes child sub-session pending approvals).
    pub root_session_id: SessionId,
}

impl Command for PolicyListPending {
    type Reply = Result<Vec<PendingApprovalItem>, SystemError>;
}

/// Broadcast one at a time when a tool call requires human confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequired {
    /// Unique approval request identifier.
    pub approval_id: ApprovalId,
    /// Tool call identifier awaiting decision.
    pub tool_call_id: ToolCallId,
    /// Tool name awaiting decision.
    pub tool_name: String,
    /// Tool risk level.
    pub risk_level: ToolRiskLevel,
    /// Reason confirmation is required.
    pub reason: String,
    /// Redacted argument summary.
    pub args_summary: String,
    /// Safe session-grant scopes offered to the user.
    pub suggested_scopes: Vec<ApprovalScope>,
}

impl Event for ApprovalRequired {}

/// Withdraws an approval prompt while the pending batch is evaluated again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalWithdrawn {
    /// Prompt identifier that can no longer accept decisions.
    pub approval_id: ApprovalId,
}

impl Event for ApprovalWithdrawn {}
