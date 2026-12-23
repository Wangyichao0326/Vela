//! External control handle returned after mounting `Tool` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{ToolMetrics, ToolMetricsSnapshot};

/// Handle returned after mounting `Tool` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct ToolHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<ToolMetrics>,
}

impl ToolHandle {
    /// Returns the `Tool` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Tool` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> ToolMetricsSnapshot {
        self.metrics.snapshot()
    }
}
