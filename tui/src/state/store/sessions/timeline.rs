//! Session timeline items, tool call cards, and bounded in-memory `!cmd` shell cards.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vela_protocol::{ModelErrorCode, RunId, StepIndex, ToolAdvisory, ToolCallId, ToolRiskLevel};

use crate::contracts::TimelineItemId;
use crate::state::events::ExecId;
use crate::state::store::sessions::RunCompletionMetrics;

/// Output stream origin for a line in [`ShellCardState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellStreamKind {
    /// Standard output line.
    Stdout,
    /// Standard error line.
    Stderr,
}

/// Single output line stored inside an in-memory [`ShellCardState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutputLine {
    /// Whether the line came from stdout or stderr.
    pub stream: ShellStreamKind,
    /// Line text without trailing newline.
    pub text: String,
}

/// Lifecycle state of an in-memory `!cmd` [`ShellCardState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCardStatus {
    /// Subprocess is currently running.
    Running {
        /// Start instant for elapsed time display.
        started_at: Instant,
    },
    /// Subprocess exited naturally.
    Exited {
        /// Exit code (`None` if terminated by signal without status).
        exit_code: Option<i32>,
        /// Total execution duration in milliseconds.
        duration_ms: u64,
    },
    /// Subprocess was cancelled by user (`Ctrl+C` / `Esc`).
    Cancelled {
        /// Elapsed execution duration before cancellation in milliseconds.
        duration_ms: u64,
    },
    /// Subprocess failed to spawn.
    SpawnFailed {
        /// Diagnostic error text.
        error: String,
    },
}

/// In-memory card for an inline `!cmd` execution.
///
/// Phase 1 `ShellCard` state is kept strictly in memory with bounded line retention
/// and is not persisted into `vela-session` history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCardState {
    /// Execution identifier correlating `local_exec` events.
    pub exec_id: ExecId,
    /// Executed command string (without leading `!`).
    pub command: String,
    /// Working directory where the command was started.
    pub cwd: PathBuf,
    /// Bounded ring buffer of retained output lines.
    pub lines: VecDeque<ShellOutputLine>,
    /// Unterminated trailing line currently awaiting newline or stdin.
    pub pending_line: Option<ShellOutputLine>,
    /// Number of oldest lines evicted after exceeding `shell_card_max_lines`.
    pub evicted_lines: usize,
    /// Execution status.
    pub status: ShellCardStatus,
    /// Whether the card body is collapsed to its single-line summary.
    pub collapsed: bool,
}

impl ShellCardState {
    /// Creates a new running [`ShellCardState`].
    #[must_use]
    pub fn running(exec_id: ExecId, command: String, cwd: PathBuf, started_at: Instant) -> Self {
        Self {
            exec_id,
            command,
            cwd,
            lines: VecDeque::new(),
            pending_line: None,
            evicted_lines: 0,
            status: ShellCardStatus::Running { started_at },
            collapsed: false,
        }
    }

    /// Appends an output line while enforcing `max_lines` retention.
    pub fn push_line(&mut self, stream: ShellStreamKind, text: String, max_lines: usize) {
        self.pending_line = None;
        if max_lines == 0 {
            self.evicted_lines = self.evicted_lines.saturating_add(1);
            return;
        }
        while self.lines.len() >= max_lines {
            let _ = self.lines.pop_front();
            self.evicted_lines = self.evicted_lines.saturating_add(1);
        }
        self.lines.push_back(ShellOutputLine { stream, text });
    }

    /// Updates the current unterminated trailing line (e.g. interactive `[Y/n] ` prompt).
    pub fn set_pending_line(&mut self, stream: ShellStreamKind, text: String) {
        self.pending_line = Some(ShellOutputLine { stream, text });
    }

    /// Commits any remaining partial line when the command exits.
    pub fn flush_pending_line(&mut self, max_lines: usize) {
        if let Some(pending) = self.pending_line.take()
            && !pending.text.is_empty()
        {
            self.push_line(pending.stream, pending.text, max_lines);
        }
    }
}

/// Live child activity. Child text, reasoning and tool arguments stay out of the parent timeline.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildProgress {
    /// Child run assigned to this delegation.
    pub run_id: RunId,
    /// Latest reported child step.
    pub step_index: Option<StepIndex>,
    /// Current child work.
    pub phase: ChildPhase,
}

/// Short status shown next to a running delegation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChildPhase {
    /// Starting a run or transitioning between steps.
    Running,
    /// Preparing context or reasoning.
    Thinking,
    /// Generating a response.
    Writing,
    /// Searching the web.
    WebSearch,
    /// Executing a tool.
    Tool(String),
}

/// Execution state of a [`TimelineItem::ToolCallCard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCardStatus {
    /// Tool execution is in progress.
    Running {
        /// Local start time, absent on cards reconstructed from a snapshot.
        started_at: Option<Instant>,
        /// Populated by the child `RunStarted` event for a `delegate_task` card.
        child: Option<ChildProgress>,
    },
    /// Tool execution finished.
    Finished {
        /// Whether the tool succeeded.
        success: bool,
        /// Time between live start and finish events, never persisted.
        duration: Option<Duration>,
        /// Execution facts shared by live and replayed cards.
        report: Option<Arc<vela_protocol::FilesystemReport>>,
        /// Truncated summary emitted by `ToolFinished`.
        output_summary: String,
        /// Tier 1 model-facing error code on failure.
        error_code: Option<ModelErrorCode>,
        /// Non-fatal advisory when the call ran but a better-suited route exists.
        advisory: Option<ToolAdvisory>,
    },
}

/// Severity level for inline timeline system notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Informational note (e.g. compaction anchor or cancellation).
    Info,
    /// Warning note.
    Warn,
    /// Error note (e.g. `RunFailed`).
    Error,
}

/// Renderable item inside a session timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    /// User message turn.
    UserMessage {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Plain user message text.
        text: String,
        /// Originating run identifier once assigned.
        run_id: Option<RunId>,
    },
    /// Assistant prose/markdown turn.
    AssistantTurn {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Owning run identifier.
        run_id: RunId,
        /// Owning step index.
        step_index: StepIndex,
        /// Assistant text content.
        text: String,
        /// Cited sources and their positions in the original text.
        citations: Vec<vela_protocol::WebCitation>,
        /// Whether output hit `FinishReason::Length`.
        truncated: bool,
    },
    /// Model reasoning block (collapsible summary after completion).
    ThinkingBlock {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Owning run identifier.
        run_id: RunId,
        /// Owning step index.
        step_index: StepIndex,
        /// Accumulated reasoning text.
        text: String,
        /// Elapsed reasoning duration in milliseconds, if measured.
        duration_ms: Option<u64>,
        /// Whether collapsed to single-line summary.
        collapsed: bool,
    },
    /// Provider-hosted actions grouped by assistant turn.
    WebSearch {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Owning run identifier.
        run_id: RunId,
        /// Actions in order of first appearance.
        calls: Vec<vela_protocol::WebSearchCall>,
        /// Whether to show only a compact preview.
        collapsed: bool,
    },
    /// Single tool call card (`read`, `edit`, `search`, `shell`, etc.).
    ToolCallCard {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Owning run identifier.
        run_id: RunId,
        /// Owning step index.
        step_index: StepIndex,
        /// Kernel tool call identifier.
        tool_call_id: ToolCallId,
        /// Tool name.
        tool_name: String,
        /// Declared tool risk level.
        risk_level: ToolRiskLevel,
        /// Truncated/redacted arguments summary.
        args_summary: String,
        /// Full shell command for expanded details.
        command: Option<Arc<str>>,
        /// Full or expanded output/diff detail when loaded from history.
        detail_output: Option<String>,
        /// Current execution status.
        status: ToolCardStatus,
        /// Whether the tool details are collapsed to their default preview.
        collapsed: bool,
    },
    /// In-memory `!cmd` shell card.
    ShellCard {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Shell execution payload.
        card: ShellCardState,
    },
    /// System/lifecycle notice (run failure, cancellation, compaction).
    SystemNotice {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Notice severity.
        level: NoticeLevel,
        /// Message formatted in the current UI language.
        text: crate::i18n::UiText,
    },
    /// Ephemeral completion summary (elapsed time and LLM throughput) for a finished run.
    RunMetrics {
        /// Stable item identifier.
        id: TimelineItemId,
        /// Owning run identifier.
        run_id: RunId,
        /// Aggregated active duration and LLM throughput metrics.
        metrics: RunCompletionMetrics,
    },
}

impl TimelineItem {
    pub(crate) fn web_search(run_id: &RunId, mut calls: Vec<vela_protocol::WebSearchCall>) -> Self {
        for call in &mut calls {
            if call.status == vela_protocol::WebSearchStatus::Running {
                call.status = vela_protocol::WebSearchStatus::Incomplete;
            }
        }
        Self::WebSearch {
            id: TimelineItemId::next(),
            run_id: run_id.clone(),
            calls,
            collapsed: true,
        }
    }

    pub(crate) fn command(&self) -> Option<&str> {
        match self {
            Self::ToolCallCard { command, .. } => command.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn report(&self) -> Option<&vela_protocol::FilesystemReport> {
        match self {
            Self::ToolCallCard {
                status: ToolCardStatus::Finished { report, .. },
                ..
            } => report.as_deref(),
            _ => None,
        }
    }

    /// Returns the stable [`TimelineItemId`] of this item.
    #[must_use]
    pub const fn id(&self) -> TimelineItemId {
        match self {
            Self::UserMessage { id, .. }
            | Self::AssistantTurn { id, .. }
            | Self::ThinkingBlock { id, .. }
            | Self::WebSearch { id, .. }
            | Self::ToolCallCard { id, .. }
            | Self::ShellCard { id, .. }
            | Self::SystemNotice { id, .. }
            | Self::RunMetrics { id, .. } => *id,
        }
    }
}
