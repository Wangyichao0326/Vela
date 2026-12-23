//! Vela `Context` module: cache-friendly prompt assembly, progressive tool disclosure,
//! deterministic batch observation masking, fallback silent compaction, and rehydration.

mod assembler;
mod cache;
mod config;
mod handle;
mod handlers;
mod metrics;
mod pending;
mod service;
mod worker;

pub use config::{
    ContextModuleConfig, DEFAULT_CONTEXT_WINDOW, DEFAULT_OUTPUT_RESERVE_TOKENS,
    DEFAULT_SUB_SESSION_CACHE_SLOTS,
};
pub use handle::ContextHandle;
pub use metrics::{ContextMetrics, ContextMetricsSnapshot};
pub use service::{CONTEXT_MODULE_ID, spawn_context_module};
