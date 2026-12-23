//! External control handle returned after mounting `Policy` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{PolicyMetrics, PolicyMetricsSnapshot};

/// Handle returned after mounting `Policy` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct PolicyHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<PolicyMetrics>,
}

impl PolicyHandle {
    /// Returns the `Policy` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Policy` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> PolicyMetricsSnapshot {
        self.metrics.snapshot()
    }
}
