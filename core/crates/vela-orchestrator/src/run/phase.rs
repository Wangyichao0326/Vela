//! Explicit single-direction `StepPhase` state machine and tool execution queues.

use std::collections::{HashMap, VecDeque};

use vela_protocol::contracts::orchestrator::StepPhaseSummary;
use vela_protocol::contracts::policy::ToolCallVerdict;
use vela_protocol::contracts::tool::WorkerMode;
use vela_protocol::{
    ConversationMessage, ModelFacingError, RunId, SessionId, SessionRole, StepRecord, StepStatus,
    ThinkingEffort, TokenUsage, ToolCall, ToolResult,
};

/// Composite tools get their own mandatory policy round after compilation.
#[derive(Debug, Clone)]
pub(crate) enum ToolRoute {
    Ordinary(ToolCallVerdict),
    Filesystem,
    /// Serial `worker` call (`mode = "write"`): occupies `in_flight_normal`,
    /// so write-mode worker runs never overlap each other or serial tools.
    WorkerSerial,
}

/// Queued ordinary tool entry awaiting serial dispatch through `Tool`.
#[derive(Debug, Clone)]
pub(crate) struct PendingNormalTool {
    pub(crate) slot_idx: usize,
    pub(crate) route: ToolRoute,
}

/// Queued single-level `SubAgent` / `Worker` invocation awaiting a concurrency slot.
#[derive(Debug, Clone)]
pub(crate) struct PendingSubAgent {
    pub(crate) slot_idx: usize,
    pub(crate) task: String,
    pub(crate) mode: WorkerMode,
    pub(crate) resume: Option<SessionId>,
    pub(crate) thinking_effort: Option<ThinkingEffort>,
}

/// Lifecycle state of an active single-level child sub-agent spawned from `ExecutingTools`.
#[derive(Debug, Clone)]
pub(crate) enum ChildTaskState {
    /// Waiting for `SessionCreate`/`SessionLoad` and/or `ConfigGetProfile` before `child_run_id` is assigned.
    Spawning {
        slot_idx: usize,
        task: String,
        mode: WorkerMode,
        resume: Option<SessionId>,
        thinking_effort: Option<ThinkingEffort>,
        role: SessionRole,
        child_session_id: Option<SessionId>,
    },
    /// Child run is active in `ActiveRuns` and will notify parent directly on settlement.
    Running {
        mode: WorkerMode,
        child_session_id: SessionId,
    },
}

impl ChildTaskState {
    pub(crate) const fn counts_toward_parallel_limit(&self) -> bool {
        let mode = match self {
            Self::Spawning { mode, .. } | Self::Running { mode, .. } => mode,
        };
        matches!(mode, WorkerMode::ReadOnly)
    }
}

/// In-flight state while executing ordinary tools and/or parallel single-level sub-agents.
#[derive(Debug)]
pub(crate) struct ExecutingToolsState {
    pub(crate) assistant_msg: ConversationMessage,
    pub(crate) usage: TokenUsage,
    pub(crate) step_budget: usize,
    pub(crate) slot_limit: usize,
    pub(crate) in_flight_limit: usize,
    pub(crate) slot_limits: Vec<usize>,
    pub(crate) results: Vec<Option<ToolResult>>,
    pub(crate) pending_normal: VecDeque<PendingNormalTool>,
    pub(crate) in_flight_normal: Option<usize>,
    pub(crate) pending_children: VecDeque<PendingSubAgent>,
    pub(crate) active_children: HashMap<u64, ChildTaskState>,
    pub(crate) active_child_runs: HashMap<RunId, u64>,
    pub(crate) commit_in_flight: bool,
    pub(crate) checkpointed: bool,
    pub(crate) commit_dirty: bool,
}

impl ExecutingToolsState {
    pub(crate) fn new(
        assistant_msg: ConversationMessage,
        usage: TokenUsage,
        pending_normal: VecDeque<PendingNormalTool>,
        pending_children: VecDeque<PendingSubAgent>,
    ) -> Self {
        let len = assistant_msg.tool_calls.len();
        Self {
            assistant_msg,
            usage,
            step_budget: usize::MAX,
            slot_limit: usize::MAX,
            in_flight_limit: usize::MAX,
            slot_limits: vec![usize::MAX; len],
            results: vec![None; len],
            pending_normal,
            in_flight_normal: None,
            pending_children,
            active_children: HashMap::new(),
            active_child_runs: HashMap::new(),
            commit_in_flight: false,
            checkpointed: false,
            commit_dirty: false,
        }
    }

    pub(crate) fn init_budget(&mut self, step_budget: usize, initial_slot_limit: usize) {
        self.step_budget = step_budget;
        self.slot_limit = initial_slot_limit;
        self.in_flight_limit = initial_slot_limit;
        self.slot_limits.fill(initial_slot_limit);
    }

    /// Recomputes remaining fair-share allowance across unresolved slots so short tool outputs
    /// release unused step budget to larger outputs in the same batch.
    pub(crate) fn refresh_slot_limit(&mut self) -> usize {
        if self.step_budget == usize::MAX {
            self.slot_limit = usize::MAX;
            return usize::MAX;
        }
        let used: usize = self
            .results
            .iter()
            .flatten()
            .map(|res| super::pages::body_len(&res.outcome))
            .sum();
        let unresolved = self
            .results
            .iter()
            .filter(|slot| slot.is_none())
            .count()
            .max(1);
        self.slot_limit = super::pages::share_limit(self.step_budget, used, unresolved);
        self.slot_limit
    }

    pub(crate) fn record_result(&mut self, slot_idx: usize, mut result: ToolResult, limit: usize) {
        let original = &self.assistant_msg.tool_calls[slot_idx];
        result.tool_name.clone_from(&original.name);
        result.tool_call_id.clone_from(&original.id);
        if result.retention() == vela_protocol::RetentionPolicy::Normal {
            super::pages::clamp(&mut result.outcome, limit);
        }
        if let Some(cap) = self.slot_limits.get_mut(slot_idx) {
            *cap = limit;
        }
        self.results[slot_idx] = Some(result);
        self.refresh_slot_limit();
    }

    pub(crate) fn has_in_flight_work(&self) -> bool {
        self.in_flight_normal.is_some() || !self.active_children.is_empty() || self.commit_in_flight
    }

    pub(crate) fn all_slots_resolved(&self) -> bool {
        self.results.iter().all(Option::is_some)
            && self.pending_normal.is_empty()
            && self.in_flight_normal.is_none()
            && self.pending_children.is_empty()
            && self.active_children.is_empty()
    }

    /// Builds a valid paired `StepRecord` for `InProgress` (unfinished slots use a non-cancelled
    /// placeholder per spec), `Complete`, or `Cancelled` (unfinished slots filled with `ToolCancelled`).
    pub(crate) fn build_step_record(
        &self,
        run_id: &RunId,
        step_index: vela_protocol::StepIndex,
        status: StepStatus,
    ) -> StepRecord {
        let tool_results = self
            .assistant_msg
            .tool_calls
            .iter()
            .enumerate()
            .map(|(idx, call)| {
                let (mut result, limit) = match &self.results[idx] {
                    Some(res) => (res.clone(), self.slot_limits[idx]),
                    None => (placeholder_result(call, status), self.slot_limit),
                };
                if result.retention() == vela_protocol::RetentionPolicy::Normal {
                    super::pages::clamp(&mut result.outcome, limit);
                }
                result
            })
            .collect();

        StepRecord {
            run_id: run_id.clone(),
            step_index,
            assistant_message: self.assistant_msg.clone(),
            tool_results,
            usage: self.usage,
            status,
        }
    }
}

fn placeholder_result(call: &ToolCall, status: StepStatus) -> ToolResult {
    if status == StepStatus::Cancelled {
        ToolResult::from_error(
            call.id.clone(),
            call.name.clone(),
            ModelFacingError::tool_cancelled("tool execution cancelled before starting"),
        )
    } else {
        ToolResult::pending(call.id.clone(), call.name.clone())
    }
}

/// Terminal intent once a final `CommittingStep` succeeds.
#[derive(Debug, Clone)]
pub(crate) enum CommitOutcomeIntent {
    ContinueNextStep,
    CompleteRun { truncated: bool },
    CancelRun,
}

/// Explicit per-run step progression phase.
#[derive(Debug)]
pub(crate) enum StepPhase {
    AppendingUserInput(ConversationMessage),
    PreparingSkills,
    AssemblingContext,
    GeneratingModel,
    CheckingPolicy {
        assistant_msg: ConversationMessage,
        usage: TokenUsage,
        normal_indices: Vec<usize>,
        subagent_indices: Vec<usize>,
    },
    ExecutingTools(Box<ExecutingToolsState>),
    CommittingStep {
        step_record: StepRecord,
        intent: CommitOutcomeIntent,
    },
    FinishingRun,
}

impl StepPhase {
    pub(crate) const fn summary(&self) -> StepPhaseSummary {
        match self {
            Self::AppendingUserInput(_) => StepPhaseSummary::AppendingUserInput,
            Self::AssemblingContext => StepPhaseSummary::AssemblingContext,
            Self::GeneratingModel => StepPhaseSummary::GeneratingModel,
            Self::PreparingSkills | Self::CheckingPolicy { .. } => StepPhaseSummary::CheckingPolicy,
            Self::ExecutingTools(_) => StepPhaseSummary::ExecutingTools,
            Self::CommittingStep { .. } | Self::FinishingRun => StepPhaseSummary::CommittingStep,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawning(mode: WorkerMode, resume: Option<SessionId>) -> ChildTaskState {
        ChildTaskState::Spawning {
            slot_idx: 0,
            task: String::new(),
            mode,
            resume,
            thinking_effort: None,
            role: SessionRole::Worker,
            child_session_id: None,
        }
    }

    #[test]
    fn parallel_limit_counts_read_only_children_fresh_or_resumed() {
        let sid = SessionId::new("child-1").unwrap_or_else(|e| unreachable!("{e}"));
        assert!(spawning(WorkerMode::ReadOnly, None).counts_toward_parallel_limit());
        assert!(spawning(WorkerMode::ReadOnly, Some(sid.clone())).counts_toward_parallel_limit());
        assert!(!spawning(WorkerMode::Write, None).counts_toward_parallel_limit());
        assert!(!spawning(WorkerMode::Write, Some(sid.clone())).counts_toward_parallel_limit());
        assert!(
            ChildTaskState::Running {
                mode: WorkerMode::ReadOnly,
                child_session_id: sid.clone(),
            }
            .counts_toward_parallel_limit()
        );
        assert!(
            !ChildTaskState::Running {
                mode: WorkerMode::Write,
                child_session_id: sid,
            }
            .counts_toward_parallel_limit()
        );
    }
}
