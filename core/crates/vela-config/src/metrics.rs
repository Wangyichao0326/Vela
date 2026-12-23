//! Runtime observability metrics for `Config`.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::SystemTime;

use vela_protocol::contracts::config::ConfigSection;

use crate::state::ConfigState;

/// Runtime observability snapshot exported by the `Config` service.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigMetricsSnapshot {
    /// Currently active configuration revision.
    pub revision: u64,
    /// Number of loaded agent profiles.
    pub profile_count: usize,
    /// Number of loaded LLM providers.
    pub provider_count: usize,
    /// Total successful `ConfigReload` executions.
    pub reload_success_count: u64,
    /// Total failed `ConfigReload` executions.
    pub reload_failure_count: u64,
    /// Timestamp of the most recent successful reload that changed state.
    pub last_reload_at: Option<SystemTime>,
    /// Cumulative `ConfigUpdated` broadcast counts per section.
    pub section_broadcast_counts: HashMap<ConfigSection, u64>,
    /// Total `ConfigGetProfile` requests handled.
    pub get_profile_requests: u64,
    /// Cumulative nanoseconds spent handling `ConfigGetProfile` on the main loop.
    pub get_profile_total_nanos: u64,
}

/// Thread-safe shared handle for reading [`ConfigMetricsSnapshot`] outside the module thread.
#[derive(Debug, Default)]
pub struct ConfigMetrics {
    inner: RwLock<ConfigMetricsSnapshot>,
}

impl ConfigMetrics {
    pub(crate) fn new(state: &ConfigState) -> Self {
        Self {
            inner: RwLock::new(ConfigMetricsSnapshot {
                revision: state.revision,
                profile_count: state.profiles.len(),
                provider_count: state.providers.len(),
                ..ConfigMetricsSnapshot::default()
            }),
        }
    }

    /// Returns a point-in-time clone of the `Config` observability metrics.
    #[must_use]
    pub fn snapshot(&self) -> ConfigMetricsSnapshot {
        self.inner
            .read()
            .map_or_else(|_| ConfigMetricsSnapshot::default(), |g| g.clone())
    }

    pub(crate) fn update(&self, mutate: impl FnOnce(&mut ConfigMetricsSnapshot)) {
        if let Ok(mut guard) = self.inner.write() {
            mutate(&mut guard);
        }
    }
}
