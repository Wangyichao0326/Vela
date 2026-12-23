//! Control-plane signals delivered over the `Bus` priority lane.

use crate::core::id::RunId;
use crate::domain::execution::CancelReason;

/// Graceful shutdown directive sent on the priority lane by `BusRuntime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownSignal {
    /// Shutdown phase (`Active` modules drain first, `Passive` storage modules second).
    pub phase: ShutdownPhase,
    /// Optional grace period hint in milliseconds.
    pub grace_period_ms: Option<u64>,
}

/// Ordered shutdown phase for two-stage `BusRuntime` termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShutdownPhase {
    /// Phase 1: frontends and active coordinators (`Gateway`, `Orchestrator`, workers, plugins).
    Active,
    /// Phase 2: passive repositories (`Session`, `Config`, audit sinks) after active runs drain.
    Passive,
}

/// Priority-lane run cancellation notice forwarded to modules holding run-scoped pending state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCancelNotice {
    /// Run identifier being cancelled.
    pub run_id: RunId,
    /// Cancellation reason.
    pub reason: CancelReason,
}
