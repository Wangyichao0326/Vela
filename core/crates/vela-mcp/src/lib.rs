//! Vela `MCP` module: per-server connection supervision, Mode B tool registration and invocation,
//! and user-driven resource/prompt browsing.

mod bridge;
mod config;
mod handle;
mod handlers;
mod metrics;
mod service;
mod worker;

pub use bridge::{ServerState, Status};
pub use config::{DEFAULT_WORKER_THREADS, McpModuleConfig};
pub use handle::McpHandle;
pub use metrics::{McpMetrics, McpMetricsSnapshot};
pub use service::{MCP_MODULE_ID, spawn_mcp_module};
