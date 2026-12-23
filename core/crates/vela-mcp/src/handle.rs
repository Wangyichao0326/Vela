//! External control handle returned after mounting `MCP` onto [`vela_bus::BusRuntime`].

use std::collections::BTreeMap;
use std::sync::Arc;

use vela_bus::MailboxSender;
use vela_protocol::BusError;

use crate::bridge::lifecycle::McpManager;
use crate::bridge::{ServerState, Settings, Status};
use crate::metrics::{McpMetrics, McpMetricsSnapshot};

/// Control handle returned after spawning the `MCP` plugin module on [`vela_bus::BusRuntime`].
#[derive(Clone)]
pub struct McpHandle {
    mailbox: MailboxSender,
    metrics: Arc<McpMetrics>,
    manager: McpManager,
}

impl McpHandle {
    pub(crate) const fn new(
        mailbox: MailboxSender,
        metrics: Arc<McpMetrics>,
        manager: McpManager,
    ) -> Self {
        Self {
            mailbox,
            metrics,
            manager,
        }
    }

    /// Returns the `MCP` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `MCP` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> McpMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Retire changed workers before starting replacements. Ignore stale reloads.
    ///
    /// # Errors
    /// Returns a bus error if the plugin has shut down.
    pub async fn apply(&self, revision: u64, servers: Settings) -> Result<(), BusError> {
        self.manager.apply(revision, servers).await
    }

    /// Snapshot of connection states.
    #[must_use]
    pub fn states(&self) -> BTreeMap<String, ServerState> {
        self.manager.states()
    }

    /// Snapshot without launch arguments or environment variables.
    #[must_use]
    pub fn diagnostics(&self) -> BTreeMap<String, Status> {
        self.manager.diagnostics()
    }

    /// Retry only while waiting for automatic reconnection.
    #[must_use]
    pub fn retry(&self, name: &str) -> bool {
        self.manager.retry(name)
    }

    /// Temporary runtime override, retained until settings change or the process exits.
    #[must_use]
    pub fn set_running(&self, name: &str, enabled: bool) -> bool {
        self.manager.set_running(name, enabled)
    }
}
