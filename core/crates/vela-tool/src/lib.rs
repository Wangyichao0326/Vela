//! Vela `Tool` module: unified Mode A/B tool registry, 4-step entry validation,
//! bounded Tokio worker pool, cooperative cancellation, and built-in workspace tools.

mod builtin;
mod config;
mod dispatch;
mod handle;
mod handlers;
mod metrics;
mod registry;
mod service;
mod worker;

pub use config::{
    DEFAULT_LIST_DIR_MAX_BYTES, DEFAULT_LIST_DIR_MAX_ENTRIES, DEFAULT_MAX_TOOL_TIMEOUT_MS,
    DEFAULT_MODE_B_CANCEL_GRACE_MS, DEFAULT_READ_MAX_BYTES, DEFAULT_READ_MAX_LINES,
    DEFAULT_SEARCH_MAX_MATCHES, DEFAULT_SHELL_IDLE_ABORT_MS, DEFAULT_SHELL_MAX_OUTPUT_BYTES,
    DEFAULT_TOOL_TIMEOUT_MS, DEFAULT_WORKER_THREADS, ToolLimits, ToolModuleConfig,
};
pub use handle::ToolHandle;
pub use metrics::{ToolExecutionMetrics, ToolMetrics, ToolMetricsSnapshot};
pub use registry::{
    ExtensionCatalog, ModeAToolContext, ModeAToolFuture, ModeAToolHandler, ModeAToolRegistration,
    TimeoutPolicy,
};
pub use service::{TOOL_MODULE_ID, spawn_tool_module};
