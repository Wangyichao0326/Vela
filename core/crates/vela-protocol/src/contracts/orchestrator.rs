//! Capability micro-contract for the `Orchestrator` single-layer step state machine.

use crate::contracts::config::GlobalPolicyMode;
use crate::contracts::session::SessionOpError;
use crate::core::envelope::{Command, Event};
use crate::core::error::SystemError;
use crate::core::id::{
    FolderId, ParentRunId, ProfileId, RunId, SessionId, StepIndex, ToolCallId, TrashBatchId,
};
use crate::domain::conversation::{ConversationMessage, StepStatus};
use crate::domain::execution::{CancelReason, PolicyMode, RunOutcome, TokenUsage};

/// Coarse step phase reported for reconnect diagnostics via [`RunListActive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepPhaseSummary {
    /// Appending initial user message.
    AppendingUserInput,
    /// Assembling model prompt context.
    AssemblingContext,
    /// Waiting on LLM inference.
    GeneratingModel,
    /// Waiting on policy check or human approval.
    CheckingPolicy,
    /// Executing ordinary tools or parallel single-level sub-agent runs.
    ExecutingTools,
    /// Committing step record to `Session`.
    CommittingStep,
}

/// Active run summary returned by [`RunListActive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunInfo {
    /// Active run identifier.
    pub run_id: RunId,
    /// Session identifier.
    pub session_id: SessionId,
    /// Root session identifier.
    pub root_session_id: SessionId,
    /// Optional parent run identifier.
    pub parent_run_id: Option<ParentRunId>,
    /// Current step index.
    pub step_index: StepIndex,
    /// Current step phase.
    pub phase: StepPhaseSummary,
    /// Effective permission mode for new policy verdicts.
    pub policy_mode: PolicyMode,
}

/// Starts a new agent run on a target session (non-blocking acceptance).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStart {
    /// Target session identifier.
    pub session_id: SessionId,
    /// Initial user message (`role == MessageRole::User`).
    pub input: ConversationMessage,
    /// Optional run-level profile override.
    pub profile_id: Option<ProfileId>,
    /// Overrides the resolved profile's permission mode for this run.
    pub policy_mode: Option<PolicyMode>,
    /// Optional explicit root session identifier.
    pub root_session_id: Option<SessionId>,
    /// Optional parent run identifier.
    pub parent_run_id: Option<ParentRunId>,
}

/// Reply returned once `RunStart` passes session lock, metadata, and profile checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStartReply {
    /// Allocated run identifier.
    pub run_id: RunId,
    /// Session identifier.
    pub session_id: SessionId,
    /// Resolved root session identifier.
    pub root_session_id: SessionId,
    /// Final profile identifier after three-tier precedence resolution.
    pub resolved_profile_id: ProfileId,
}

impl Command for RunStart {
    type Reply = Result<RunStartReply, SystemError>;
}

/// Changes the permission mode for a session's current run or for all runs globally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetPolicyMode {
    /// Target session for an in-memory change. When absent, save the change to user config.
    pub session_id: Option<SessionId>,
    /// Mode to use for the next policy verdict.
    pub policy_mode: PolicyMode,
}

impl Command for SetPolicyMode {
    type Reply = Result<Option<GlobalPolicyMode>, SystemError>;
}

/// Requests cancellation of an active run (routed on the `Bus` priority lane).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCancel {
    /// Target run identifier.
    pub run_id: RunId,
    /// Cancellation reason.
    pub reason: CancelReason,
}

/// Idempotent acknowledgment returned by [`RunCancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunCancelAck {
    /// `true` if the run was active and cancellation was triggered; `false` if already ended.
    pub accepted: bool,
}

impl Command for RunCancel {
    type Reply = Result<RunCancelAck, SystemError>;
}

/// Queries active runs scoped to a root session (or specific session) on reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunListActive {
    /// Target root or child session identifier.
    pub session_id: SessionId,
}

impl Command for RunListActive {
    type Reply = Result<Vec<ActiveRunInfo>, SystemError>;
}

/// Lock-protected soft deletion of a session coordinated by `Orchestrator`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTrash {
    /// Target session identifier.
    pub session_id: SessionId,
}

impl Command for SessionTrash {
    type Reply = Result<(), SessionTrashError>;
}

/// Lock-protected soft deletion of a folder coordinated by `Orchestrator`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTrash {
    /// Target folder identifier.
    pub folder_id: FolderId,
}

impl Command for FolderTrash {
    type Reply = Result<TrashBatchId, SessionTrashError>;
}

/// Error returned by lock-protected [`SessionTrash`] or [`FolderTrash`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionTrashError {
    /// Session or nested session is busy (`PendingInit`, `Active`, or `Deleting`).
    #[error("session is busy: {0}")]
    Busy(String),
    /// Underlying session storage operation error.
    #[error(transparent)]
    SessionOp(#[from] SessionOpError),
    /// System or bus failure during lock coordination.
    #[error(transparent)]
    System(#[from] SystemError),
}

/// Broadcast when a run passes validation and begins execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStarted {
    /// Session identifier.
    pub session_id: SessionId,
    /// Root session identifier.
    pub root_session_id: SessionId,
    /// Run identifier.
    pub run_id: RunId,
    /// Optional parent run identifier.
    pub parent_run_id: Option<ParentRunId>,
    /// Parent `delegate_task` call that launched this run, when applicable.
    pub parent_tool_call_id: Option<ToolCallId>,
    /// Resolved profile identifier.
    pub profile_id: ProfileId,
}

impl Event for RunStarted {}

/// Broadcast before assembling context for a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepStarted {
    /// Current one-based step index.
    pub step_index: StepIndex,
    /// Effective current step ceiling: `profile.max_steps`, lowered to the investigation budget
    /// for read-only workers (it can shrink once the budget is reached and increase by one for
    /// an empty-report recovery request).
    pub max_steps: u32,
}

impl Event for StepStarted {}

/// Broadcast once a step reaches a terminal persisted status (`Complete` or `Cancelled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepFinished {
    /// Completed step index.
    pub step_index: StepIndex,
    /// Whether the step included tool calls.
    pub has_tool_calls: bool,
    /// Token usage for this step.
    pub usage: TokenUsage,
    /// Terminal step status (`Complete` or `Cancelled`).
    pub status: StepStatus,
}

impl Event for StepFinished {}

/// Broadcast when a run finishes normally (including `Length`-truncated final text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFinished {
    /// Completed run outcome (`RunOutcome::Completed`).
    pub outcome: RunOutcome,
}

impl Event for RunFinished {}

/// Broadcast when a run fails due to a Tier 2 [`SystemError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailed {
    /// Failed run outcome (`RunOutcome::Failed`).
    pub outcome: RunOutcome,
}

impl Event for RunFailed {}

/// Broadcast when a run finishes cancellation settlement and releases its session lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCancelled {
    /// Cancelled run outcome (`RunOutcome::Cancelled`).
    pub outcome: RunOutcome,
}

impl Event for RunCancelled {}
