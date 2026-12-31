//! Multi-session state, directory selection, queues, and usage statistics.

mod activity;
mod metrics;
mod timeline;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use vela_protocol::contracts::model::ModelRequestFinished;
use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::contracts::session::SessionMeta;
use vela_protocol::{FilesystemReport, RunId, SessionId, TokenUsage};

use crate::contracts::ActivityContext;

pub use activity::{ActiveStreamBuffer, AgentPhase, InFlightToolCall, SessionActivity};
pub use metrics::{ActiveRunMetrics, LlmRunStats, RunCompletionMetrics};
pub use timeline::{
    CHILD_ACTIVITY_LIMIT, ChildActiveTool, ChildActivity, ChildActivityDetail,
    ChildActivityOutcome, ChildFileOperation, ChildOutcome, ChildPhase, ChildProgress, NoticeLevel,
    ShellCardState, ShellCardStatus, ShellOutputLine, ShellStreamKind, TimelineItem,
    ToolCardStatus,
};

/// Whether a named tool is shown as a call in the TUI timeline.
pub(crate) fn shows_tool_call(tool_name: &str) -> bool {
    tool_name != "discover_tools"
}

/// Whether a finished workspace card starts collapsed in the timeline.
///
/// A batch edit (one `edit` call carrying more than one operation) opens expanded so every
/// operation and its diff is visible without a click. Single-operation edits and other
/// workspace reports keep their one-line summary.
pub(crate) fn starts_collapsed(report: Option<&FilesystemReport>) -> bool {
    !matches!(report, Some(FilesystemReport::Edit { ops, .. }) if ops.len() > 1)
}

/// Synchronization state of a [`SessionState`] relative to `vela-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionSyncStatus {
    /// Known from `SessionList` metadata only; full history has not been loaded yet.
    #[default]
    SummaryOnly,
    /// `load_session` request is currently in flight.
    Loading,
    /// Rechecking persisted history while keeping the local view usable.
    Refreshing,
    /// Synchronized with `VelaSessionSnapshot` and subscribed to live events.
    Synced,
}

/// Symmetric turn item queued while a session is busy or paused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedTurn {
    /// User prompt queued for `VelaClient::send_message` / `start_run_with`.
    Prompt {
        /// Ordered user input captured when the prompt was submitted.
        input: vela_protocol::ConversationMessage,
    },
    /// Inline `!cmd` queued for `local_exec`.
    InlineShell {
        /// Shell command string (without leading `!`).
        command: String,
    },
}

/// Strict FIFO queue for pending prompts and `!cmd` commands within one session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnQueueState {
    /// Queued turns in FIFO submission order.
    pub pending: VecDeque<QueuedTurn>,
    /// `true` after user interruption (`Esc` / `Ctrl+C`) until `[Enter]` or `[x]` confirmation.
    pub paused: bool,
}

/// Cumulative and latest-step token accounting for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextUsage {
    /// Token usage from the most recent finished step.
    pub last_step: Option<TokenUsage>,
    /// Cumulative token usage across observed steps in this session.
    pub cumulative: TokenUsage,
}

/// Brief divider status feedback following a failure or cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DividerNotice {
    /// Error pulse / steady line (`RunFailed`, gateway error, non-zero `!cmd`, config error).
    Error {
        /// Timestamp when the error state was recorded.
        at: Instant,
    },
    /// Brief shrink-and-recover pulse after `RunCancelled` / `!cmd` cancellation.
    Cancelled {
        /// Timestamp when cancellation settled.
        at: Instant,
    },
}

/// Isolated state for a single root session (`SessionId`).
///
/// `timeline` is shared through [`Arc`] so cloning the store (which
/// [`AppStore`](super::AppStore) change tracking does per event) stays a refcount bump instead of
/// a deep copy of every rendered item. Equality short-circuits on pointer identity for the same
/// reason: unchanged events must not compare the full text of every loaded session.
#[derive(Debug, Clone)]
pub struct SessionState {
    /// Session metadata.
    pub meta: SessionMeta,
    /// Working directory selected by inline shell commands for this session.
    pub(crate) shell_cwd: Option<PathBuf>,
    /// Synchronization status with `vela-core`.
    pub sync_status: SessionSyncStatus,
    /// Core only holds an in-memory draft until its first user message is saved.
    pub(crate) unsaved: bool,
    /// Ordered timeline items rendered in the main reading pane.
    pub timeline: Arc<Vec<TimelineItem>>,
    /// Active streaming buffer while a run is generating.
    pub stream: Option<ActiveStreamBuffer>,
    /// Mutually exclusive session activity state machine.
    pub activity: SessionActivity,
    /// Approvals waiting behind the prompt currently displayed in `activity`.
    pub(crate) queued_approvals: VecDeque<PendingApprovalItem>,
    /// Symmetric FIFO pending turn queue.
    pub queue: TurnQueueState,
    /// Token usage statistics.
    pub usage: ContextUsage,
    /// In-memory execution and LLM throughput tracker for the current run.
    pub(crate) active_run_metrics: Option<ActiveRunMetrics>,
    /// Transient divider error/cancel indicator.
    pub divider_notice: Option<DividerNotice>,
}

impl PartialEq for SessionState {
    fn eq(&self, other: &Self) -> bool {
        let timeline_eq =
            Arc::ptr_eq(&self.timeline, &other.timeline) || self.timeline == other.timeline;
        timeline_eq
            && self.meta == other.meta
            && self.shell_cwd == other.shell_cwd
            && self.sync_status == other.sync_status
            && self.unsaved == other.unsaved
            && self.stream == other.stream
            && self.activity == other.activity
            && self.queued_approvals == other.queued_approvals
            && self.queue == other.queue
            && self.usage == other.usage
            && self.active_run_metrics == other.active_run_metrics
            && self.divider_notice == other.divider_notice
    }
}

impl Eq for SessionState {}

impl SessionState {
    /// Creates an unloaded session state from [`SessionMeta`].
    #[must_use]
    pub fn from_meta(meta: SessionMeta) -> Self {
        Self {
            meta,
            shell_cwd: None,
            sync_status: SessionSyncStatus::SummaryOnly,
            unsaved: false,
            timeline: Arc::new(Vec::new()),
            stream: None,
            activity: SessionActivity::Idle,
            queued_approvals: VecDeque::new(),
            queue: TurnQueueState::default(),
            usage: ContextUsage::default(),
            active_run_metrics: None,
            divider_notice: None,
        }
    }

    /// Returns the timeline for mutation, cloning the shared buffer only when another reference
    /// (typically the `track_change` before-image) still holds it.
    pub fn timeline_mut(&mut self) -> &mut Vec<TimelineItem> {
        Arc::make_mut(&mut self.timeline)
    }

    pub(crate) fn begin_run_metrics(&mut self, now: Instant) {
        self.active_run_metrics = Some(ActiveRunMetrics::new(None, now));
    }

    pub(crate) fn bind_run_metrics(&mut self, run_id: &RunId, now: Instant) {
        match self.active_run_metrics.as_mut() {
            Some(metrics) if metrics.run_id.is_none() => {
                metrics.run_id = Some(run_id.clone());
            }
            Some(metrics) if metrics.run_id.as_ref() == Some(run_id) => {}
            _ => {
                self.active_run_metrics = Some(ActiveRunMetrics::new(Some(run_id.clone()), now));
            }
        }
        self.sync_approval_pause(now);
    }

    pub(crate) fn sync_approval_pause(&mut self, now: Instant) {
        let waiting = matches!(self.activity, SessionActivity::WaitingApproval { .. });
        if let Some(metrics) = self.active_run_metrics.as_mut() {
            metrics.sync_approval_pause(waiting, now);
        }
    }

    pub(crate) fn record_model_request(
        &mut self,
        run_id: Option<&RunId>,
        event: &ModelRequestFinished,
    ) {
        let Some(metrics) = self.active_run_metrics.as_mut() else {
            return;
        };
        if run_id.is_some_and(|id| metrics.run_id.as_ref().is_some_and(|active| active != id)) {
            return;
        }
        metrics.llm.record_request(event);
    }

    pub(crate) fn record_child_model_request(
        &mut self,
        parent_run_id: Option<&RunId>,
        event: &ModelRequestFinished,
    ) {
        let Some(metrics) = self.active_run_metrics.as_mut() else {
            return;
        };
        if parent_run_id
            .is_some_and(|id| metrics.run_id.as_ref().is_some_and(|active| active != id))
        {
            return;
        }
        metrics.llm.record_child_request(event);
    }

    pub(crate) fn record_step_usage(&mut self, run_id: Option<&RunId>, usage: &TokenUsage) {
        let Some(metrics) = self.active_run_metrics.as_mut() else {
            return;
        };
        if run_id.is_some_and(|id| metrics.run_id.as_ref().is_some_and(|active| active != id)) {
            return;
        }
        metrics.llm.record_step_usage(usage);
    }

    pub(crate) fn finish_run_metrics(
        &mut self,
        run_id: &RunId,
        now: Instant,
    ) -> Option<RunCompletionMetrics> {
        let matches = self
            .active_run_metrics
            .as_ref()
            .is_some_and(|m| m.run_id.as_ref().is_none_or(|id| id == run_id));
        if !matches {
            return None;
        }
        self.active_run_metrics.take().map(|m| m.finish(now))
    }

    /// Advances the approval prompt and returns whether the composer can be unlocked.
    pub(crate) fn advance_approval(&mut self) -> bool {
        let SessionActivity::WaitingApproval {
            run_id,
            step_index,
            approval,
        } = &mut self.activity
        else {
            return false;
        };

        if let Some(next) = self.queued_approvals.pop_front() {
            *approval = next;
            return false;
        }

        self.activity = SessionActivity::AgentRunning {
            run_id: run_id.clone(),
            step_index: *step_index,
            max_steps: None,
            phase: AgentPhase::ToolExecuting,
        };
        true
    }

    /// Returns the current local working directory for this session.
    #[must_use]
    pub fn working_directory(&self) -> &Path {
        self.shell_cwd
            .as_deref()
            .unwrap_or(&self.meta.working_directory)
    }

    /// Projects this session into the read-only [`ActivityContext`] used by `input`.
    #[must_use]
    pub const fn to_activity_context(&self) -> ActivityContext {
        if self.activity.is_busy() {
            ActivityContext::Busy {
                queue_paused: self.queue.paused,
            }
        } else {
            ActivityContext::Idle {
                queue_paused: self.queue.paused,
            }
        }
    }
}

/// Session to resume automatically when initial session summaries load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    /// Resume the most recently updated session for the current working directory.
    Latest,
    /// Resume the session matching an ID or title query.
    Query(String),
}

/// Session registry, directory selection, and isolated session state (`Store.sessions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRegistrySlice {
    /// Default working directory captured from the launch terminal.
    pub default_working_directory: PathBuf,
    /// Working directory selected by a successful foreground `!cd`.
    pub(crate) working_directory_override: Option<PathBuf>,
    /// Optional startup resume request consumed once initial `SessionsListed` arrives.
    pub(crate) pending_resume: Option<ResumeTarget>,
    /// Known root sessions ordered by recent update (drives left `Sidebar`).
    pub summaries: Vec<SessionMeta>,
    /// Local changes that take precedence over the in-flight startup snapshot.
    pub(crate) startup_changes: Option<HashSet<SessionId>>,
    /// Currently displayed root session, or `None` while the view is empty or drafting a session.
    pub active_session_id: Option<SessionId>,
    /// New session waiting for its first submitted turn.
    pub(crate) draft: Option<SessionDraft>,
    /// Per-session state, including sessions active in the background.
    pub session_states: HashMap<SessionId, SessionState>,
}

impl Default for SessionRegistrySlice {
    fn default() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::with_working_directory(cwd)
    }
}

impl SessionRegistrySlice {
    /// Creates a [`SessionRegistrySlice`] bound to an explicit `default_working_directory`.
    #[must_use]
    pub fn with_working_directory(default_working_directory: PathBuf) -> Self {
        Self {
            default_working_directory,
            working_directory_override: None,
            pending_resume: None,
            summaries: Vec::new(),
            startup_changes: Some(HashSet::new()),
            active_session_id: None,
            draft: None,
            session_states: HashMap::new(),
        }
    }

    pub(crate) fn remember_session(&mut self, session_id: &SessionId) {
        if let Some(ws) = self.session_states.get(session_id)
            && !self
                .summaries
                .iter()
                .any(|meta| &meta.session_id == session_id)
        {
            self.summaries.insert(0, ws.meta.clone());
        }
    }

    /// Returns a shared reference to the currently active [`SessionState`], if any.
    #[must_use]
    pub fn active_session_state(&self) -> Option<&SessionState> {
        let id = self.active_session_id.as_ref()?;
        self.session_states.get(id)
    }

    /// Returns a mutable reference to the currently active [`SessionState`], if any.
    #[must_use]
    pub fn active_session_state_mut(&mut self) -> Option<&mut SessionState> {
        let id = self.active_session_id.as_ref()?;
        self.session_states.get_mut(id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionDraft {
    pub(crate) title: Option<String>,
    pub(crate) working_directory: PathBuf,
}
