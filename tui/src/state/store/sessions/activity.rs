//! Session execution state machine (`SessionActivity`) and active streaming buffer.

use std::time::Instant;

use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::{RunId, StepIndex, ToolCallId};

use crate::contracts::{ApprovalContext, TimelineItemId};
use crate::state::events::ExecId;

/// Active sub-phase within [`SessionActivity::AgentRunning`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPhase {
    /// Receiving `ModelThinkingDelta`.
    Thinking,
    /// Receiving `ModelTextDelta`.
    Streaming,
    /// Executing one or more tools (`ToolStarted`..`ToolFinished`).
    ToolExecuting,
}

/// Mutually exclusive execution state for a single root session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionActivity {
    /// No active run, approval gate, or inline shell process.
    #[default]
    Idle,
    /// An agent run is actively executing.
    AgentRunning {
        /// Active run identifier.
        run_id: RunId,
        /// Current step index once `StepStarted` is observed.
        step_index: Option<StepIndex>,
        /// Profile `max_steps` ceiling once `StepStarted` is observed.
        max_steps: Option<u32>,
        /// Fine-grained execution phase driving the divider rhythm.
        phase: AgentPhase,
    },
    /// Run is paused awaiting a human decision (`[y]` / `[n]` / `[a]`).
    WaitingApproval {
        /// Active run identifier for this workspace.
        run_id: RunId,
        /// Current step in the workspace's run, if known.
        step_index: Option<StepIndex>,
        /// Pending approval, which can belong to a child run.
        approval: PendingApprovalItem,
    },
    /// Inline `!cmd` subprocess is running.
    InlineShellRunning {
        /// Process-local execution identifier.
        exec_id: ExecId,
        /// Command line passed to the shell.
        command: String,
        /// Timeline [`super::ShellCardState`] item receiving streamed lines.
        item_id: TimelineItemId,
        /// Start instant used for elapsed duration display.
        started_at: Instant,
    },
}

impl SessionActivity {
    /// Returns `true` when the session is idle.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// Returns `true` when any run, approval wait, or inline shell is active.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        !self.is_idle()
    }

    /// Projects this activity into the read-only [`ApprovalContext`] used by `input`.
    #[must_use]
    pub fn to_approval_context(&self) -> ApprovalContext {
        match self {
            Self::WaitingApproval { approval, .. } => ApprovalContext::Pending {
                has_scopes: !approval.suggested_scopes.is_empty(),
            },
            Self::Idle | Self::AgentRunning { .. } | Self::InlineShellRunning { .. } => {
                ApprovalContext::None
            }
        }
    }
}

/// Partial tool call accumulated from `ModelToolCallDelta` before `ToolStarted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightToolCall {
    /// Zero-based index within the assistant turn.
    pub index: usize,
    /// Tool call ID once emitted by the model stream.
    pub tool_call_id: Option<ToolCallId>,
    /// Tool name once emitted by the model stream.
    pub tool_name: Option<String>,
    /// Accumulated raw JSON argument fragment.
    pub arguments_buf: String,
}

/// Temporary streaming buffer for the currently executing step of a run.
///
/// Cleared for the current `attempt` upon `ModelStreamReset` without touching committed items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStreamBuffer {
    /// Reserve the future archived identity so a selection survives stream completion.
    pub(crate) assistant_id: crate::contracts::TimelineItemId,
    /// Active run identifier.
    pub run_id: RunId,
    /// Current step index, if `StepStarted` has arrived.
    pub step_index: Option<StepIndex>,
    /// One-based model attempt counter.
    pub attempt: u32,
    /// Streaming reasoning text for the current step/attempt.
    pub thinking_text: String,
    /// Timestamp when thinking deltas started in this step.
    pub thinking_started_at: Option<Instant>,
    /// Streaming assistant markdown text for the current step/attempt.
    pub assistant_text: String,
    /// Final sources for this attempt.
    pub citations: Vec<vela_protocol::WebCitation>,
    /// Hosted web actions in order of first appearance.
    pub web_searches: Vec<vela_protocol::WebSearchCall>,
    /// Partial tool calls streamed before `ToolStarted`.
    pub tool_calls_in_flight: Vec<InFlightToolCall>,
}

impl ActiveStreamBuffer {
    /// Returns the in-flight calls that can contribute a preview to the timeline.
    pub(crate) fn visible_tool_calls(&self) -> impl Iterator<Item = &InFlightToolCall> {
        self.tool_calls_in_flight
            .iter()
            .filter(|call| call.tool_name.as_deref().is_none_or(super::shows_tool_call))
    }

    /// Creates a fresh stream buffer for `run_id`.
    #[must_use]
    pub fn new(run_id: RunId) -> Self {
        Self {
            assistant_id: crate::contracts::TimelineItemId::next(),
            run_id,
            step_index: None,
            attempt: 1,
            thinking_text: String::new(),
            thinking_started_at: None,
            assistant_text: String::new(),
            citations: Vec::new(),
            web_searches: Vec::new(),
            tool_calls_in_flight: Vec::new(),
        }
    }

    /// Resets transient streaming buffers when `ModelStreamReset` fires.
    pub fn reset_for_attempt(&mut self, next_attempt: u32) {
        self.assistant_id = crate::contracts::TimelineItemId::next();
        self.attempt = next_attempt;
        self.thinking_text.clear();
        self.thinking_started_at = None;
        self.assistant_text.clear();
        self.citations.clear();
        self.web_searches.clear();
        self.tool_calls_in_flight.clear();
    }
}
