//! External control handle returned after mounting `Skill` onto [`vela_bus::BusRuntime`].

use std::sync::Arc;

use arc_swap::ArcSwap;
use vela_bus::MailboxSender;
use vela_protocol::contracts::skill::SkillCatalog;

use crate::metrics::{SkillMetrics, SkillMetricsSnapshot};

/// Handle returned after spawning the `Skill` module on [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct SkillHandle {
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<SkillMetrics>,
    pub(crate) catalog: Arc<ArcSwap<SkillCatalog>>,
}

impl SkillHandle {
    /// Returns the `Skill` module's mailbox sender.
    #[must_use]
    pub const fn mailbox(&self) -> &MailboxSender {
        &self.mailbox
    }

    /// Returns a point-in-time snapshot of `Skill` observability metrics.
    #[must_use]
    pub fn metrics(&self) -> SkillMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Loads the latest immutable [`SkillCatalog`] snapshot.
    #[must_use]
    pub fn catalog(&self) -> Arc<SkillCatalog> {
        self.catalog.load_full()
    }
}
