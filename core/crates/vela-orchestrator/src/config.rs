//! Configuration types and defaults for the `Orchestrator` single-layer step state machine.

use vela_protocol::contracts::config::HybridSnapshot;
use vela_protocol::{PolicyMode, ProfileId};

/// Default global limit on concurrently active runs across all sessions.
pub const DEFAULT_MAX_ACTIVE_RUNS: u32 = 32;

/// Default maximum concurrent single-level sub-agents active within one step.
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS_PER_STEP: u32 = 4;

/// Default timeout in seconds for `RunStart` metadata/profile initialization.
pub const DEFAULT_INIT_TIMEOUT_SECS: u64 = 10;

/// Default maximum Unicode scalar count preserved in `WorkingState.goal`.
pub const DEFAULT_WORKING_STATE_GOAL_CHARS: usize = 240;

/// Default maximum recently accessed file paths retained in `WorkingState.active_files`.
pub const DEFAULT_WORKING_STATE_ACTIVE_FILES: usize = 16;

/// Runtime configuration for the `Orchestrator` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorModuleConfig {
    /// Prepare run-scoped skills if the Skill module is mounted.
    pub prepare_skills: bool,
    /// Initial user-global permission mode for runs without an explicit mode.
    pub global_policy_mode: Option<PolicyMode>,
    /// Maximum concurrent single-level sub-agents spawned in a single step.
    pub max_concurrent_subagents_per_step: u32,
    /// Global ceiling on concurrent active runs (including pending initializations).
    pub max_active_runs: u32,
    /// Optional base profile used for read-only single-level sub-agent runs.
    pub subagent_profile: Option<ProfileId>,
    /// Initial resolved hybrid delegation routing snapshot.
    pub hybrid: HybridSnapshot,
    /// Timeout in seconds guarding `RunStart` `PendingInit` lock acquisition.
    pub init_timeout_secs: u64,
    /// Maximum Unicode chars extracted from user input into `WorkingState.goal`.
    pub working_state_goal_max_chars: usize,
    /// Maximum recent file paths retained in `WorkingState.active_files`.
    pub working_state_max_active_files: usize,
}

impl Default for OrchestratorModuleConfig {
    fn default() -> Self {
        Self {
            prepare_skills: false,
            global_policy_mode: None,
            max_concurrent_subagents_per_step: DEFAULT_MAX_CONCURRENT_SUBAGENTS_PER_STEP,
            max_active_runs: DEFAULT_MAX_ACTIVE_RUNS,
            subagent_profile: None,
            hybrid: HybridSnapshot::default(),
            init_timeout_secs: DEFAULT_INIT_TIMEOUT_SECS,
            working_state_goal_max_chars: DEFAULT_WORKING_STATE_GOAL_CHARS,
            working_state_max_active_files: DEFAULT_WORKING_STATE_ACTIVE_FILES,
        }
    }
}
