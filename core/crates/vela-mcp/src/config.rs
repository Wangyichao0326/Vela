//! Startup configuration for the `MCP` Mode B bridge module.

use std::collections::BTreeMap;

use vela_bus::MailboxConfig;
use vela_protocol::contracts::mcp::McpServerConfig;

/// Default Tokio worker thread count for the `MCP` async IO pool.
pub const DEFAULT_WORKER_THREADS: usize = 2;

/// Configuration used when spawning the `MCP` plugin module onto [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct McpModuleConfig {
    /// Number of Tokio worker threads dedicated to MCP connections and invocations.
    pub worker_threads: usize,
    /// Initial configured MCP server entries keyed by server name.
    pub servers: BTreeMap<String, McpServerConfig>,
    /// Dual-lane mailbox configuration for the `MCP` module.
    pub mailbox_config: MailboxConfig,
}

impl McpModuleConfig {
    /// Creates an [`McpModuleConfig`] with the given initial server map and default pool settings.
    #[must_use]
    pub fn new(servers: BTreeMap<String, McpServerConfig>) -> Self {
        Self {
            worker_threads: DEFAULT_WORKER_THREADS,
            servers,
            mailbox_config: MailboxConfig::default(),
        }
    }
}

impl Default for McpModuleConfig {
    fn default() -> Self {
        Self::new(BTreeMap::new())
    }
}
