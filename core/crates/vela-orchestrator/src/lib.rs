//! Vela `Orchestrator` module: single-layer Step state machine, session locks,
//! side-effect-bounded cancellation settlement, `WorkingState` maintenance, and read-only `SubAgent`s.

mod config;
mod handle;
mod handlers;
mod locks;
mod metrics;
mod run;
mod service;
mod worker;

pub use config::{
    DEFAULT_INIT_TIMEOUT_SECS, DEFAULT_MAX_ACTIVE_RUNS, DEFAULT_MAX_CONCURRENT_SUBAGENTS_PER_STEP,
    DEFAULT_WORKING_STATE_ACTIVE_FILES, DEFAULT_WORKING_STATE_GOAL_CHARS, OrchestratorModuleConfig,
};
pub use handle::OrchestratorHandle;
pub use metrics::{OrchestratorMetrics, OrchestratorMetricsSnapshot};
pub use service::{ORCHESTRATOR_MODULE_ID, spawn_orchestrator_module};
