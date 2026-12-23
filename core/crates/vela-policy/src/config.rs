//! Configuration types and defaults for the `Policy` guardrail module.

/// Default maximum cached `AllowForSession` grants retained per `root_session_id`.
pub const DEFAULT_MAX_GRANTS_PER_ROOT_SESSION: usize = 256;

/// Runtime configuration for the `Policy` module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyModuleConfig {
    /// Maximum number of `ApprovalScope` grants cached per `root_session_id` (LRU evicted).
    pub max_grants_per_root_session: usize,
    /// Whether to eagerly dispatch an initial `ToolList` warm-up on module startup.
    pub warmup_tool_cache_on_start: bool,
}

impl Default for PolicyModuleConfig {
    fn default() -> Self {
        Self {
            max_grants_per_root_session: DEFAULT_MAX_GRANTS_PER_ROOT_SESSION,
            warmup_tool_cache_on_start: true,
        }
    }
}
