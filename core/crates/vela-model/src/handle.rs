//! External control handle returned after mounting `Model` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{ModelMetrics, ModelMetricsSnapshot};

/// Handle returned after mounting `Model` on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct ModelHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<ModelMetrics>,
}

impl ModelHandle {
    /// Returns the `Model` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Model` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> ModelMetricsSnapshot {
        self.metrics.snapshot()
    }
}
