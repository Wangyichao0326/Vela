//! Thread-safe runtime observability metrics for the `Orchestrator` module.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Point-in-time snapshot of `Orchestrator` observability counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrchestratorMetricsSnapshot {
    /// Current number of active runs (`ActiveRuns`).
    pub active_runs: usize,
    /// Current number of `RunStart` requests in `PendingInit` validation.
    pub pending_inits: usize,
    /// Total `RunStart` requests accepted into active execution.
    pub run_start_accepted: u64,
    /// Total `RunStart` requests rejected with `SystemError::SessionBusy`.
    pub run_start_rejected_busy: u64,
    /// Total `RunStart` requests rejected due to validation or downstream errors.
    pub run_start_rejected_error: u64,
    /// Total runs ending in `RunOutcome::Completed`.
    pub runs_completed: u64,
    /// Total runs ending in `RunOutcome::Failed`.
    pub runs_failed: u64,
    /// Total runs ending in `RunOutcome::Cancelled`.
    pub runs_cancelled: u64,
    /// Total runs terminated by `SystemError::MaxStepsExceeded`.
    pub max_steps_exceeded: u64,
    /// Total cancellations settled after entering `ExecutingTools` (side-effect boundary).
    pub cancelled_with_side_effects: u64,
    /// Total single-level sub-agent runs spawned.
    pub subagents_spawned: u64,
    /// Total finalized steps (`Complete` or `Cancelled`) committed to `Session`.
    pub total_steps_committed: u64,
    /// Cumulative duration in milliseconds across all finished runs.
    pub total_run_duration_ms: u64,
}

/// Lock-free atomic metrics shared between `OrchestratorServiceState` and `OrchestratorHandle`.
#[derive(Debug, Default)]
pub struct OrchestratorMetrics {
    active_runs: AtomicUsize,
    pending_inits: AtomicUsize,
    run_start_accepted: AtomicU64,
    run_start_rejected_busy: AtomicU64,
    run_start_rejected_error: AtomicU64,
    runs_completed: AtomicU64,
    runs_failed: AtomicU64,
    runs_cancelled: AtomicU64,
    max_steps_exceeded: AtomicU64,
    cancelled_with_side_effects: AtomicU64,
    subagents_spawned: AtomicU64,
    total_steps_committed: AtomicU64,
    total_run_duration_ms: AtomicU64,
}

impl OrchestratorMetrics {
    /// Captures a consistent point-in-time snapshot of all `Orchestrator` metrics.
    #[must_use]
    pub fn snapshot(&self) -> OrchestratorMetricsSnapshot {
        OrchestratorMetricsSnapshot {
            active_runs: self.active_runs.load(Ordering::Relaxed),
            pending_inits: self.pending_inits.load(Ordering::Relaxed),
            run_start_accepted: self.run_start_accepted.load(Ordering::Relaxed),
            run_start_rejected_busy: self.run_start_rejected_busy.load(Ordering::Relaxed),
            run_start_rejected_error: self.run_start_rejected_error.load(Ordering::Relaxed),
            runs_completed: self.runs_completed.load(Ordering::Relaxed),
            runs_failed: self.runs_failed.load(Ordering::Relaxed),
            runs_cancelled: self.runs_cancelled.load(Ordering::Relaxed),
            max_steps_exceeded: self.max_steps_exceeded.load(Ordering::Relaxed),
            cancelled_with_side_effects: self.cancelled_with_side_effects.load(Ordering::Relaxed),
            subagents_spawned: self.subagents_spawned.load(Ordering::Relaxed),
            total_steps_committed: self.total_steps_committed.load(Ordering::Relaxed),
            total_run_duration_ms: self.total_run_duration_ms.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_counts(&self, active_runs: usize, pending_inits: usize) {
        self.active_runs.store(active_runs, Ordering::Relaxed);
        self.pending_inits.store(pending_inits, Ordering::Relaxed);
    }

    pub(crate) fn record_run_accepted(&self) {
        self.run_start_accepted.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_run_rejected_busy(&self) {
        self.run_start_rejected_busy.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_run_rejected_error(&self) {
        self.run_start_rejected_error
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_completed(&self, duration_ms: u64) {
        self.runs_completed.fetch_add(1, Ordering::Relaxed);
        self.total_run_duration_ms
            .fetch_add(duration_ms, Ordering::Relaxed);
    }

    pub(crate) fn record_failed(&self, duration_ms: u64, is_max_steps: bool) {
        self.runs_failed.fetch_add(1, Ordering::Relaxed);
        self.total_run_duration_ms
            .fetch_add(duration_ms, Ordering::Relaxed);
        if is_max_steps {
            self.max_steps_exceeded.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_cancelled(&self, duration_ms: u64, had_side_effects: bool) {
        self.runs_cancelled.fetch_add(1, Ordering::Relaxed);
        self.total_run_duration_ms
            .fetch_add(duration_ms, Ordering::Relaxed);
        if had_side_effects {
            self.cancelled_with_side_effects
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_subagent_spawned(&self) {
        self.subagents_spawned.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_step_committed(&self) {
        self.total_steps_committed.fetch_add(1, Ordering::Relaxed);
    }
}
