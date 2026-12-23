//! External control handle returned after mounting `Config` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use vela_bus::MailboxSender;

use crate::metrics::{ConfigMetrics, ConfigMetricsSnapshot};

/// Handle returned after spawning the `Config` module on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct ConfigHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) preset_changes: tokio::sync::watch::Receiver<()>,
    pub(crate) metrics: Arc<ConfigMetrics>,
}

impl ConfigHandle {
    /// Subscribe to changes in template availability and refresh status.
    #[must_use]
    pub fn watch_preset_changes(&self) -> tokio::sync::watch::Receiver<()> {
        let mut changes = self.preset_changes.clone();
        changes.mark_unchanged();
        changes
    }

    /// Returns the `Config` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Config` runtime metrics.
    #[must_use]
    pub fn metrics(&self) -> ConfigMetricsSnapshot {
        self.metrics.snapshot()
    }
}
