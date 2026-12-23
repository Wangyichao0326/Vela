//! External control handle returned after mounting `Orchestrator` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{OrchestratorMetrics, OrchestratorMetricsSnapshot};

/// Handle returned after mounting `Orchestrator` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct OrchestratorHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<OrchestratorMetrics>,
}

impl OrchestratorHandle {
    /// Returns the `Orchestrator` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Orchestrator` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> OrchestratorMetricsSnapshot {
        self.metrics.snapshot()
    }
}
