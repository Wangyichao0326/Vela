//! Thread-safe observability metrics and point-in-time snapshots for `MCP`.

use std::sync::atomic::{AtomicU64, Ordering};

/// Read-only point-in-time snapshot of [`McpMetrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct McpMetricsSnapshot {
    /// Total `McpBrowse` requests dispatched.
    pub browse_requests: u64,
    /// Total Mode B `ToolInvoke` requests dispatched.
    pub invoke_requests: u64,
    /// Total Mode B `ToolInvoke` requests returning a tool error outcome.
    pub invoke_errors: u64,
    /// Total configuration `apply(...)` generations processed.
    pub config_reloads: u64,
}

/// Thread-safe metrics accumulator shared across the `MCP` main loop, tasks, and handle.
#[derive(Debug, Default)]
pub struct McpMetrics {
    browse_requests: AtomicU64,
    invoke_requests: AtomicU64,
    invoke_errors: AtomicU64,
    config_reloads: AtomicU64,
}

impl McpMetrics {
    /// Captures a consistent read-only [`McpMetricsSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> McpMetricsSnapshot {
        McpMetricsSnapshot {
            browse_requests: self.browse_requests.load(Ordering::Relaxed),
            invoke_requests: self.invoke_requests.load(Ordering::Relaxed),
            invoke_errors: self.invoke_errors.load(Ordering::Relaxed),
            config_reloads: self.config_reloads.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn inc_browse_requests(&self) {
        self.browse_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_invoke_requests(&self) {
        self.invoke_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_invoke_errors(&self) {
        self.invoke_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_config_reloads(&self) {
        self.config_reloads.fetch_add(1, Ordering::Relaxed);
    }
}
