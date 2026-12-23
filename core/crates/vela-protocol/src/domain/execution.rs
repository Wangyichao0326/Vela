//! Policy decisions, token usage accounting, and run lifecycle outcomes.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::core::envelope::Timestamp;
use crate::core::error::SystemError;
use crate::core::id::{ParentRunId, RunId, SessionId};
use crate::domain::model::FinishReason;

/// Permission guardrail mode ordered from strictest to most permissive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PolicyMode {
    /// Automatically allow safe reads, including recognized read-only shell queries.
    Interactive,
    /// Automatically allow workspace-scoped edits and shell commands that pass static risk checks.
    ///
    /// Also the [`Default`] mode: an unconfigured profile and an unspecified mode both fall back
    /// to it.
    #[default]
    WorkspaceAuto,
    /// Automatically allow elevated operations. Critical actions still require confirmation.
    FullAuto,
}

impl PolicyMode {
    /// Returns a numeric strictness rank (`Interactive = 2`, `WorkspaceAuto = 1`, `FullAuto = 0`).
    #[must_use]
    pub const fn strictness_rank(self) -> u8 {
        match self {
            Self::Interactive => 2,
            Self::WorkspaceAuto => 1,
            Self::FullAuto => 0,
        }
    }

    /// Returns the stricter of `self` and `other`.
    #[must_use]
    pub const fn strictest(self, other: Self) -> Self {
        if self.strictness_rank() >= other.strictness_rank() {
            self
        } else {
            other
        }
    }
}

/// Granular session-grant scope available when approving a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalScope {
    /// Allow the named tool for the root session (disallowed for `Destructive` tools).
    Tool {
        /// Permitted tool name.
        tool_name: String,
    },
    /// Allow a file tool to operate beneath a canonicalized directory prefix.
    PathPrefix {
        /// Permitted file tool name.
        tool_name: String,
        /// Canonicalized root directory path.
        root_path: PathBuf,
    },
    /// Allow simple `shell` commands matching an exact leading token sequence.
    CommandPrefix {
        /// Leading command tokens (e.g., `["cargo", "test"]`).
        tokens: Vec<String>,
    },
}

/// Result of evaluating a tool call through the four-layer policy funnel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyDecision {
    /// Tool call is permitted immediately.
    Allow {
        /// Optional identifier of the rule that allowed execution.
        matched_rule: Option<String>,
    },
    /// Tool call requires human confirmation before execution.
    AskUser {
        /// Explanation shown to the user.
        reason: String,
        /// Safe session-grant scopes offered to the user.
        suggested_scopes: Vec<ApprovalScope>,
    },
    /// Tool call is blocked and converted into Tier 1 `PolicyDenied`.
    Deny {
        /// Explanation returned to the model.
        reason: String,
    },
}

/// Human decision submitted in response to an `ApprovalRequired` prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    /// Approve only this single tool invocation.
    AllowOnce,
    /// Approve this invocation and cache `scope` under `root_session_id`.
    AllowForSession {
        /// Scoped grant cached for the root session.
        scope: ApprovalScope,
    },
    /// Reject this invocation (converted to Tier 1 `PolicyDenied`).
    Deny {
        /// Optional user-provided denial reason.
        reason: Option<String>,
    },
}

/// Token consumption metrics reported by LLM providers and accumulated across steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Input prompt tokens consumed.
    pub input_tokens: u64,
    /// Output completion tokens generated.
    pub output_tokens: u64,
    /// Prompt tokens served from provider prefix cache, if reported.
    pub cached_tokens: Option<u64>,
    /// Prompt tokens written into provider cache (e.g., Anthropic), if reported.
    pub cache_write_tokens: Option<u64>,
    /// Reasoning/thinking tokens billed separately, if reported.
    pub reasoning_tokens: Option<u64>,
}

impl TokenUsage {
    /// Adds `other` token counters into `self` using saturating arithmetic.
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        Self::add_optional(&mut self.cached_tokens, other.cached_tokens);
        Self::add_optional(&mut self.cache_write_tokens, other.cache_write_tokens);
        Self::add_optional(&mut self.reasoning_tokens, other.reasoning_tokens);
    }

    fn add_optional(target: &mut Option<u64>, delta: Option<u64>) {
        if let Some(val) = delta {
            *target = Some(target.unwrap_or(0).saturating_add(val));
        }
    }
}

/// Reason a run transitioned to [`RunStatus::Cancelled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CancelReason {
    /// Initiated explicitly by the user/client.
    UserRequested,
    /// Propagated from a cancelled parent run to an active child sub-agent run.
    ParentCancelled,
    /// Triggered by a run-level or wall-clock timeout.
    Timeout,
    /// Triggered by graceful system shutdown.
    SystemShutdown,
    /// In-flight work interrupted because the run encountered a system error.
    SystemError,
}

/// Lifecycle state of an agent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RunStatus {
    /// Run is currently active.
    Running,
    /// Run completed normally.
    Completed,
    /// Run terminated due to a Tier 2 [`SystemError`].
    Failed,
    /// Run was cancelled gracefully.
    Cancelled,
}

/// Terminal outcome recorded when a run completes, fails, or is cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// Run completed normally (with `truncated = true` when stopped on `FinishReason::Length`).
    Completed {
        /// Total steps executed in this run.
        total_steps: u32,
        /// Aggregated token usage across all steps.
        total_usage: TokenUsage,
        /// Final model finish reason.
        finish_reason: FinishReason,
        /// `true` if final assistant text was truncated due to `FinishReason::Length`.
        truncated: bool,
    },
    /// Run terminated due to a Tier 2 system error.
    Failed {
        /// Fatal error that halted the run.
        error: SystemError,
        /// Total steps attempted before failure.
        total_steps: u32,
    },
    /// Run was cancelled and settled cleanly at a valid history boundary.
    Cancelled {
        /// Cause of cancellation.
        reason: CancelReason,
        /// Total steps attempted before cancellation.
        total_steps: u32,
    },
}

/// Summary record persisted in `Session` and returned for reconnect reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// Run identifier.
    pub run_id: RunId,
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Optional parent run identifier when spawned as a single-level sub-agent.
    pub parent_run_id: Option<ParentRunId>,
    /// Current or terminal run status.
    pub status: RunStatus,
    /// Terminal outcome once the run is no longer [`RunStatus::Running`].
    pub outcome: Option<RunOutcome>,
    /// Run creation timestamp.
    pub started_at: Timestamp,
    /// Run completion timestamp, if finished.
    pub finished_at: Option<Timestamp>,
}
