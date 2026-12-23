//! External control handle returned after mounting `Session` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{SessionMetrics, SessionMetricsSnapshot};

/// Handle returned after spawning the `Session` module on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct SessionHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<SessionMetrics>,
}

impl SessionHandle {
    /// Returns the `Session` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Session` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> SessionMetricsSnapshot {
        self.metrics.snapshot()
    }
}
