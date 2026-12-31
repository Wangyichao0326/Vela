//! Session timeline items, tool call cards, and bounded in-memory `!cmd` shell cards.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vela_protocol::{
    ModelErrorCode, RunId, StepIndex, TokenUsage, ToolAdvisory, ToolCallId, ToolRiskLevel,
};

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

/// Maximum number of recent child activities retained per delegation card.
pub const CHILD_ACTIVITY_LIMIT: usize = 6;

/// One filesystem operation count grouped for worker activity display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildFileOperation {
    /// Number of `read` operations.
    Read {
        /// Observed read operation count.
        count: u32,
    },
    /// Number of `search` operations.
    Search {
        /// Observed search operation count.
        count: u32,
    },
    /// Number of `list` operations.
    List {
        /// Observed list operation count.
        count: u32,
    },
    /// Number of `context` operations.
    Context {
        /// Observed context operation count.
        count: u32,
    },
}

/// Structured safe detail for a completed worker activity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChildActivityDetail {
    /// Grouped `files` report operations.
    Files(Vec<ChildFileOperation>),
    /// One or more `edit` operations, optionally failed.
    Edit {
        /// Number of submitted edit operations.
        count: u32,
        /// Whether execution stopped at a failed operation.
        failed: bool,
    },
    /// Workspace root added.
    WorkspaceAdded,
    /// One continuation page.
    Page,
    /// Filesystem operation failed.
    Failed,
    /// Filesystem outcome unknown.
    Unknown,
}

/// Live child activity. Child text, reasoning and tool arguments stay out of the parent timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildProgress {
    /// Child run assigned to this delegation.
    pub run_id: RunId,
    /// Latest reported child step.
    pub step_index: Option<StepIndex>,
    /// Current child work.
    pub phase: ChildPhase,
    /// Start time of the current phase, when observed.
    pub phase_started_at: Option<Instant>,
    /// Child run start time, when observed.
    pub started_at: Option<Instant>,
    /// Child tool calls currently executing in this step, oldest first.
    pub active_tools: Vec<ChildActiveTool>,
    /// Bounded recent completed child activities, oldest first.
    pub activities: VecDeque<ChildActivity>,
    /// Number of observed child tool calls.
    pub tool_count: u32,
    /// Settled step token usage accumulated from child `StepFinished` events only.
    pub usage: Option<TokenUsage>,
    /// Number of child steps whose usage was settled.
    pub settled_steps: u32,
    /// Terminal child run outcome, or `Running` while active.
    pub outcome: ChildOutcome,
    /// Child run completion time, when observed.
    pub finished_at: Option<Instant>,
    /// `true` after the user manually collapsed this card, suppressing auto preview.
    pub auto_preview_suppressed: bool,
    /// Tool call IDs already finalized in the current step.
    finished_tool_ids: Vec<ToolCallId>,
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

/// Terminal state of a child (`worker`) run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildOutcome {
    /// Child run has not reached a terminal event.
    Running,
    /// Child run completed normally.
    Completed,
    /// Child run failed or its delegation reported failure.
    Failed,
    /// Child run or its delegation was cancelled.
    Cancelled,
}

impl ChildOutcome {
    /// Precedence used to reconcile child terminal events with parent settlement.
    const fn rank(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Completed => 1,
            Self::Cancelled => 2,
            Self::Failed => 3,
        }
    }
}

/// Execution outcome of one recent child activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildActivityOutcome {
    /// Activity completed successfully.
    Succeeded,
    /// Activity failed.
    Failed,
    /// Activity was cancelled before completion.
    Cancelled,
}

/// One bounded recent activity entry for a child run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildActivity {
    /// Safe phase or tool associated with the activity.
    pub phase: ChildPhase,
    /// Structured safe detail derived only from filesystem report facts.
    pub detail: Option<ChildActivityDetail>,
    /// Outcome of the activity.
    pub outcome: ChildActivityOutcome,
    /// Number of consecutive similar activities merged into this entry.
    pub count: u32,
}

/// One child tool call currently executing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildActiveTool {
    /// Child tool call identifier.
    pub tool_call_id: ToolCallId,
    /// Safe tool name.
    pub tool_name: String,
    /// Local start time of the tool call.
    pub started_at: Instant,
}

impl ChildProgress {
    /// Creates a running progress record for `run_id` at `now`.
    #[must_use]
    pub(crate) fn new(run_id: RunId, now: Instant) -> Self {
        Self {
            run_id,
            step_index: None,
            phase: ChildPhase::Running,
            phase_started_at: Some(now),
            started_at: Some(now),
            active_tools: Vec::new(),
            activities: VecDeque::new(),
            tool_count: 0,
            usage: None,
            settled_steps: 0,
            outcome: ChildOutcome::Running,
            finished_at: None,
            auto_preview_suppressed: false,
            finished_tool_ids: Vec::new(),
        }
    }

    /// Returns `true` while the child run has not reached a terminal outcome.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self.outcome, ChildOutcome::Running)
    }

    /// Returns the most recently started active child tool, if any.
    #[must_use]
    pub fn current_tool(&self) -> Option<&ChildActiveTool> {
        self.active_tools.last()
    }

    /// Marks a new child step, clearing previous-step tool tracking.
    pub(crate) fn begin_step(&mut self, step_index: StepIndex, now: Instant) -> bool {
        let mut changed = self.step_index != Some(step_index);
        if changed {
            self.step_index = Some(step_index);
            self.finished_tool_ids.clear();
            self.active_tools.clear();
        }
        changed |= self.switch_phase(ChildPhase::Thinking, now);
        changed
    }

    /// Clears current-step settled tool IDs at step completion.
    pub(crate) fn end_step(&mut self) -> bool {
        let had_tracking = !self.finished_tool_ids.is_empty() || !self.active_tools.is_empty();
        self.finished_tool_ids.clear();
        self.active_tools.clear();
        had_tracking
    }

    /// Switches to `phase`, recording a finished web-search segment and its start time.
    pub(crate) fn switch_phase(&mut self, phase: ChildPhase, started_at: Instant) -> bool {
        if self.phase == phase {
            return false;
        }
        if matches!(self.phase, ChildPhase::WebSearch) {
            self.push_activity(ChildActivity {
                phase: self.phase.clone(),
                detail: None,
                outcome: ChildActivityOutcome::Succeeded,
                count: 1,
            });
        }
        self.phase = phase;
        self.phase_started_at = Some(started_at);
        true
    }

    /// Updates a tool phase, including a new start point for a different same-name tool.
    fn set_tool_phase(&mut self, phase: ChildPhase, started_at: Instant) -> bool {
        if self.phase != phase {
            return self.switch_phase(phase, started_at);
        }
        if self.phase_started_at == Some(started_at) {
            return false;
        }
        self.phase_started_at = Some(started_at);
        true
    }

    /// Records a started child tool call; duplicate call IDs are ignored.
    pub(crate) fn start_tool(
        &mut self,
        tool_call_id: ToolCallId,
        tool_name: String,
        now: Instant,
    ) -> bool {
        if self
            .active_tools
            .iter()
            .any(|tool| tool.tool_call_id == tool_call_id)
            || self.finished_tool_ids.contains(&tool_call_id)
        {
            return false;
        }
        self.active_tools.push(ChildActiveTool {
            tool_call_id,
            tool_name: tool_name.clone(),
            started_at: now,
        });
        self.tool_count = self.tool_count.saturating_add(1);
        self.set_tool_phase(ChildPhase::Tool(tool_name), now);
        true
    }

    /// Records a finished child tool call and advances to the remaining active tool, if any.
    #[allow(
        clippy::too_many_arguments,
        reason = "the reducer owns event fields that are bound separately at the call site"
    )]
    pub(crate) fn finish_tool(
        &mut self,
        tool_call_id: &ToolCallId,
        tool_name: &str,
        detail: Option<ChildActivityDetail>,
        outcome: ChildActivityOutcome,
        visible: bool,
        now: Instant,
    ) -> bool {
        if self.finished_tool_ids.contains(tool_call_id) {
            return false;
        }
        self.finished_tool_ids.push(tool_call_id.clone());
        let mut changed = true;
        let removed = self
            .active_tools
            .iter()
            .position(|tool| &tool.tool_call_id == tool_call_id);
        if let Some(index) = removed {
            self.active_tools.remove(index);
        } else if visible {
            // A preflight-finished visible call never emitted `ToolStarted`.
            self.tool_count = self.tool_count.saturating_add(1);
        }
        if visible {
            self.push_activity(ChildActivity {
                phase: ChildPhase::Tool(tool_name.to_owned()),
                detail,
                outcome,
                count: 1,
            });
        }
        let next = self
            .active_tools
            .last()
            .map(|tool| (ChildPhase::Tool(tool.tool_name.clone()), tool.started_at));
        if let Some((phase, started_at)) = next {
            changed |= self.set_tool_phase(phase, started_at);
        } else {
            changed |= self.switch_phase(ChildPhase::Running, now);
        }
        changed
    }

    /// Accumulates one settled child step's token usage without touching parent usage.
    pub(crate) fn record_settled_step(&mut self, usage: &TokenUsage) -> bool {
        match &mut self.usage {
            Some(total) => total.accumulate(usage),
            None => self.usage = Some(*usage),
        }
        self.settled_steps = self.settled_steps.saturating_add(1);
        true
    }

    /// Finalizes or escalates the child outcome; an earlier `Completed` never hides a failure.
    pub(crate) fn settle(&mut self, outcome: ChildOutcome, now: Instant) -> bool {
        if outcome == ChildOutcome::Running {
            return false;
        }
        let first = self.is_running();
        if !first && outcome.rank() <= self.outcome.rank() {
            return false;
        }
        let activity_outcome = match outcome {
            ChildOutcome::Completed => ChildActivityOutcome::Succeeded,
            ChildOutcome::Failed => ChildActivityOutcome::Failed,
            ChildOutcome::Cancelled | ChildOutcome::Running => ChildActivityOutcome::Cancelled,
        };
        if first {
            if matches!(self.phase, ChildPhase::WebSearch) {
                self.push_activity(ChildActivity {
                    phase: self.phase.clone(),
                    detail: None,
                    outcome: activity_outcome,
                    count: 1,
                });
            }
            let active: Vec<ChildActiveTool> = std::mem::take(&mut self.active_tools);
            for tool in active {
                self.push_activity(ChildActivity {
                    phase: ChildPhase::Tool(tool.tool_name),
                    detail: None,
                    outcome: activity_outcome,
                    count: 1,
                });
            }
            self.finished_at = Some(now);
            self.finished_tool_ids.clear();
        }
        self.outcome = outcome;
        true
    }

    fn push_activity(&mut self, activity: ChildActivity) {
        if let Some(last) = self.activities.back_mut()
            && last.outcome == activity.outcome
            && last.phase == activity.phase
            && last.detail == activity.detail
            && mergeable_activity(&last.phase, last.detail.as_ref(), last.outcome)
        {
            last.count = last.count.saturating_add(activity.count);
            return;
        }
        if self.activities.len() >= CHILD_ACTIVITY_LIMIT {
            self.activities.pop_front();
        }
        self.activities.push_back(activity);
    }
}

impl Hash for ChildProgress {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.run_id.hash(state);
        self.step_index.hash(state);
        self.phase.hash(state);
        self.phase_started_at.hash(state);
        self.started_at.hash(state);
        self.active_tools.hash(state);
        self.activities.hash(state);
        self.tool_count.hash(state);
        self.usage
            .map(|usage| {
                (
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_tokens,
                    usage.cache_write_tokens,
                    usage.reasoning_tokens,
                )
            })
            .hash(state);
        self.settled_steps.hash(state);
        self.outcome.hash(state);
        self.finished_at.hash(state);
        self.auto_preview_suppressed.hash(state);
    }
}

fn mergeable_activity(
    phase: &ChildPhase,
    detail: Option<&ChildActivityDetail>,
    outcome: ChildActivityOutcome,
) -> bool {
    if outcome != ChildActivityOutcome::Succeeded {
        return false;
    }
    match (phase, detail) {
        (ChildPhase::WebSearch, None) => true,
        (ChildPhase::Tool(name), Some(ChildActivityDetail::Files(ops))) if name == "files" => {
            ops.len() == 1
        }
        _ => false,
    }
}

/// Execution state of a [`TimelineItem::ToolCallCard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCardStatus {
    /// Tool execution is in progress.
    Running {
        /// Local start time, absent on cards reconstructed from a snapshot.
        started_at: Option<Instant>,
        /// Populated by the child `RunStarted` event for a `delegate_task` card.
        child: Option<Box<ChildProgress>>,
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
        /// Retained child summary and activity for an expanded delegation card.
        child: Option<Box<ChildProgress>>,
    },
}

impl ToolCardStatus {
    /// Returns the delegation child progress attached to this card, if any.
    #[must_use]
    pub fn child(&self) -> Option<&ChildProgress> {
        match self {
            Self::Running { child, .. } | Self::Finished { child, .. } => child.as_deref(),
        }
    }

    /// Returns mutable access to the attached delegation child progress, if any.
    pub fn child_mut(&mut self) -> Option<&mut ChildProgress> {
        match self {
            Self::Running { child, .. } | Self::Finished { child, .. } => child.as_deref_mut(),
        }
    }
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
        /// Full delegation task text for expanded details.
        task: Option<Arc<str>>,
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
