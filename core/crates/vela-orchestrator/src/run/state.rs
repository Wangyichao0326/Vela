//! Core `RunState`, run start timestamp, and terminal state.

use std::time::{Duration, Instant};

use vela_protocol::contracts::config::HybridSnapshot;
use vela_protocol::contracts::context::WorkingState;
use vela_protocol::contracts::filesystem::WorkspaceRoots;
use vela_protocol::contracts::session::HistoryEntry;
use vela_protocol::{
    CancelReason, CancellationToken, FinishReason, ParentRunId, PolicyMode, ProfileSnapshot, RunId,
    RunOutcome, SessionId, SessionRole, StepIndex, SystemError, ThinkingEffort, TokenUsage,
    TraceContext,
};

use crate::run::phase::StepPhase;

/// One invocation, including a fresh budget on resume. The last step is for the report.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkerBudget {
    max_steps: u32,
    output_tokens: u64,
    elapsed: Duration,
    report_retry: bool,
}

impl WorkerBudget {
    /// An empty terminal reply gets one report step within the original profile limit.
    fn report_after(step: StepIndex) -> Self {
        Self {
            max_steps: step.as_u32().saturating_add(1),
            output_tokens: 0,
            elapsed: Duration::ZERO,
            report_retry: true,
        }
    }

    /// Use the requested depth even when the provider maps several efforts to one tier.
    pub(crate) fn read_only(requested: Option<ThinkingEffort>) -> Self {
        let (rounds, output_tokens, seconds) =
            if requested.is_some_and(|e| e >= ThinkingEffort::High) {
                (24, 24_576, 180)
            } else {
                (12, 12_288, 90)
            };
        Self {
            max_steps: rounds + 1,
            output_tokens,
            elapsed: Duration::from_secs(seconds),
            report_retry: false,
        }
    }

    fn check(&mut self, step: u32, usage: TokenUsage, elapsed: Duration) {
        // Normalized output already includes reasoning. Check only at a step boundary
        // so an in-flight tool batch can finish and supply evidence for the report.
        if usage.output_tokens >= self.output_tokens || elapsed >= self.elapsed {
            self.max_steps = self.max_steps.min(step);
        }
    }
}

/// Terminal cause recorded while draining in-flight work before calling `SessionFinishRun`.
#[derive(Debug, Clone)]
pub(crate) enum TerminalIntent {
    Completed {
        finish_reason: FinishReason,
        truncated: bool,
    },
    Failed {
        error: SystemError,
    },
    Cancelled {
        reason: CancelReason,
    },
}

/// Active run state managed exclusively on the `Orchestrator` main loop thread.
#[derive(Debug)]
pub(crate) struct RunState {
    pub(crate) run_id: RunId,
    pub(crate) session_id: SessionId,
    pub(crate) root_session_id: SessionId,
    pub(crate) parent_run_id: Option<ParentRunId>,
    pub(crate) parent_link: Option<(RunId, usize)>,
    pub(crate) role: SessionRole,
    pub(crate) allow_write: bool,
    pub(crate) worker_budget: Option<WorkerBudget>,
    pub(crate) hybrid: HybridSnapshot,
    pub(crate) profile: ProfileSnapshot,
    pub(crate) policy_mode: PolicyMode,
    pub(crate) policy_mode_limit: Option<PolicyMode>,
    pub(crate) working_directory: std::path::PathBuf,
    pub(crate) workspace_roots: WorkspaceRoots,
    pub(crate) step_index: StepIndex,
    pub(crate) expected_seq: u64,
    pub(crate) committed_delta: Option<HistoryEntry>,
    pub(crate) last_usage: Option<TokenUsage>,
    pub(crate) last_usage_seq: Option<u64>,
    pub(crate) total_usage: TokenUsage,
    pub(crate) working_state: WorkingState,
    pub(crate) cancellation: CancellationToken,
    pub(crate) started_at: Instant,
    pub(crate) phase: StepPhase,
    pub(crate) terminal_intent: Option<TerminalIntent>,
    pub(crate) last_assistant_text: Option<String>,
    pub(crate) pages: super::pages::Pages,
    pub(crate) headroom: u64,
    pub(crate) native_tools: Vec<String>,
    pub(crate) extensions: vela_protocol::contracts::context::ExtensionRoutes,
    pub(crate) had_side_effects_on_cancel: bool,
}

impl RunState {
    pub(crate) fn slot_limit(&self, usage: TokenUsage, calls: usize) -> usize {
        super::pages::slot_limit(self.headroom, usage.output_tokens, calls)
    }

    pub(crate) fn step_budget(&self, usage: TokenUsage, calls: usize) -> usize {
        super::pages::step_budget(self.headroom, usage.output_tokens, calls)
    }

    pub(crate) fn trace_run(&self) -> TraceContext {
        let mut trace = TraceContext::new()
            .with_session_id(self.session_id.clone())
            .with_root_session_id(self.root_session_id.clone())
            .with_run_id(self.run_id.clone());
        if let Some(parent) = &self.parent_run_id {
            trace = trace.with_parent_run_id(parent.clone());
        }
        trace
    }

    pub(crate) fn prepare_step(&mut self) {
        if let Some(budget) = &mut self.worker_budget {
            budget.check(
                self.step_index.as_u32(),
                self.total_usage,
                self.started_at.elapsed(),
            );
        }
    }

    pub(crate) fn max_steps(&self) -> u32 {
        self.worker_budget.map_or(self.profile.max_steps, |budget| {
            self.profile.max_steps.min(budget.max_steps)
        })
    }

    pub(crate) fn retrying_worker_report(&self) -> bool {
        self.worker_budget.is_some_and(|budget| budget.report_retry)
    }

    /// A soft investigation limit may leave room for one text-only recovery call.
    pub(crate) fn retry_empty_worker_report(&mut self) -> bool {
        if self.retrying_worker_report() || self.step_index.as_u32() >= self.profile.max_steps {
            return false;
        }
        self.worker_budget = Some(WorkerBudget::report_after(self.step_index));
        true
    }

    pub(crate) fn is_final_step(&self) -> bool {
        self.step_index.as_u32() >= self.max_steps()
    }

    pub(crate) fn trace_step(&self) -> TraceContext {
        self.trace_run().with_step_index(self.step_index)
    }

    pub(crate) const fn is_settling(&self) -> bool {
        self.terminal_intent.is_some()
    }

    pub(crate) const fn has_worker(&self) -> bool {
        matches!(self.role, SessionRole::Manager) && self.hybrid.is_active()
    }

    pub(crate) fn build_outcome(&self) -> Option<RunOutcome> {
        let steps = self.step_index.as_u32();
        match self.terminal_intent.as_ref()? {
            TerminalIntent::Completed {
                finish_reason,
                truncated,
            } => Some(RunOutcome::Completed {
                total_steps: steps,
                total_usage: self.total_usage,
                finish_reason: finish_reason.clone(),
                truncated: *truncated,
            }),
            TerminalIntent::Failed { error } => Some(RunOutcome::Failed {
                error: error.clone(),
                total_steps: steps,
            }),
            TerminalIntent::Cancelled { reason } => Some(RunOutcome::Cancelled {
                reason: *reason,
                total_steps: steps,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_limits_include_one_report_and_count_reasoning_once() {
        for (requested, steps, tokens, seconds) in [
            (None, 13, 12_288, 90),
            (Some(ThinkingEffort::Medium), 13, 12_288, 90),
            (Some(ThinkingEffort::High), 25, 24_576, 180),
            (Some(ThinkingEffort::Max), 25, 24_576, 180),
        ] {
            let mut budget = WorkerBudget::read_only(requested);
            let mut usage = TokenUsage {
                output_tokens: tokens - 1,
                reasoning_tokens: Some(tokens - 2),
                ..Default::default()
            };
            budget.check(2, usage, Duration::from_secs(seconds - 1));
            assert_eq!(budget.max_steps, steps);
            let mut timed = budget;
            timed.check(3, usage, Duration::from_secs(seconds));
            assert_eq!(timed.max_steps, 3);
            usage.output_tokens += 1;
            budget.check(4, usage, Duration::ZERO);
            assert_eq!(budget.max_steps, 4);
        }
    }
}
