//! Configuration types and defaults for the `Context` prompt assembly module.

/// Default bounded temporary slot count for single-level child sub-agent sessions.
pub const DEFAULT_SUB_SESSION_CACHE_SLOTS: usize = 8;

/// Fallback context window size (tokens) when a model omits `context_window`.
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;

/// Fallback output token reservation when a model omits `max_output_tokens`.
pub const DEFAULT_OUTPUT_RESERVE_TOKENS: u32 = 4_096;

/// Runtime configuration for the `Context` module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextModuleConfig {
    /// Maximum number of child sub-agent sessions kept in the isolated temporary cache.
    pub sub_session_cache_slots: usize,
    /// Fallback model context window size when `ModelCapabilities.context_window` is `None`.
    pub default_context_window: u32,
    /// Fallback output reservation when `ModelCapabilities.max_output_tokens` is `None`.
    pub default_output_reserve_tokens: u32,
    /// Whether to eagerly dispatch `ToolList` and `ModelList` warm-up commands on startup.
    pub warmup_metadata_on_start: bool,
}

impl Default for ContextModuleConfig {
    fn default() -> Self {
        Self {
            sub_session_cache_slots: DEFAULT_SUB_SESSION_CACHE_SLOTS,
            default_context_window: DEFAULT_CONTEXT_WINDOW,
            default_output_reserve_tokens: DEFAULT_OUTPUT_RESERVE_TOKENS,
            warmup_metadata_on_start: true,
        }
    }
}
