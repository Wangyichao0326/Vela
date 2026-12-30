//! Core `RunState`, run start timestamp, and terminal state.

use std::time::Instant;

use vela_protocol::contracts::config::HybridSnapshot;
use vela_protocol::contracts::context::WorkingState;
use vela_protocol::contracts::filesystem::WorkspaceRoots;
use vela_protocol::contracts::session::HistoryEntry;
use vela_protocol::{
    CancelReason, CancellationToken, FinishReason, ParentRunId, PolicyMode, ProfileSnapshot, RunId,
    RunOutcome, SessionId, SessionRole, StepIndex, SystemError, TokenUsage, TraceContext,
};

use crate::run::phase::StepPhase;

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

    pub(crate) fn is_final_step(&self) -> bool {
        self.step_index.as_u32() >= self.profile.max_steps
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
