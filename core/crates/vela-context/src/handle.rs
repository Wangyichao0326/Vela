//! External control handle returned after mounting `Context` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{ContextMetrics, ContextMetricsSnapshot};

/// Handle returned after mounting `Context` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct ContextHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<ContextMetrics>,
}

impl ContextHandle {
    /// Returns the `Context` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Context` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> ContextMetricsSnapshot {
        self.metrics.snapshot()
    }
}
