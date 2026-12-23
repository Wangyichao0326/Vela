//! Runtime observability metrics for the `Session` persistence module.

use std::collections::VecDeque;
use std::sync::RwLock;

const DURATION_WINDOW_SIZE: usize = 256;

/// Latency and outcome counters for a single category of `Session` IO operations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionIoStats {
    /// Total completed operations.
    pub calls: u64,
    /// Total failed operations.
    pub failures: u64,
    /// Cumulative latency in milliseconds.
    pub total_duration_ms: u64,
    /// Average latency in milliseconds across all recorded calls.
    pub avg_duration_ms: u64,
    /// 95th-percentile latency in milliseconds over the recent sliding window.
    pub p95_duration_ms: u64,
}

#[derive(Debug, Default)]
struct IoStatsTracker {
    calls: u64,
    failures: u64,
    total_duration_ms: u64,
    recent_durations_ms: VecDeque<u64>,
}

impl IoStatsTracker {
    fn record(&mut self, duration_ms: u64, ok: bool) {
        self.calls = self.calls.saturating_add(1);
        if !ok {
            self.failures = self.failures.saturating_add(1);
        }
        self.total_duration_ms = self.total_duration_ms.saturating_add(duration_ms);
        if self.recent_durations_ms.len() >= DURATION_WINDOW_SIZE {
            self.recent_durations_ms.pop_front();
        }
        self.recent_durations_ms.push_back(duration_ms);
    }

    fn snapshot(&self) -> SessionIoStats {
        let mut sorted: Vec<u64> = self.recent_durations_ms.iter().copied().collect();
        sorted.sort_unstable();
        let avg = self
            .total_duration_ms
            .checked_div(self.calls)
            .unwrap_or_default();
        SessionIoStats {
            calls: self.calls,
            failures: self.failures,
            total_duration_ms: self.total_duration_ms,
            avg_duration_ms: avg,
            p95_duration_ms: percentile(&sorted, 95),
        }
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_sub(1) * pct) / 100;
    sorted[idx]
}

/// Point-in-time scale, queue, and IO latency snapshot for `Session`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionMetricsSnapshot {
    /// Count of active (non-trashed) sessions.
    pub active_sessions: usize,
    /// Count of soft-deleted sessions currently in trash.
    pub trashed_sessions: usize,
    /// Count of active (non-trashed) folders.
    pub active_folders: usize,
    /// Total persisted history items across all sessions.
    pub total_history_items: u64,
    /// Number of IO jobs currently queued or executing on the worker.
    pub pending_io_jobs: usize,
    /// Current `SQLite` WAL file size in bytes (`0` for in-memory or absent WAL).
    pub wal_size_bytes: u64,
    /// Latency and error statistics for `SessionLoad`.
    pub load_stats: SessionIoStats,
    /// Latency and error statistics for `SessionCommitStep`.
    pub commit_step_stats: SessionIoStats,
    /// Latency and error statistics for `SessionPurge` and `FolderPurge`.
    pub purge_stats: SessionIoStats,
}

/// Operation kind tracked by [`SessionMetrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMetricOp {
    Load,
    CommitStep,
    Purge,
    Other,
}

/// Scale counters updated from store snapshots after mutations or startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StoreCounts {
    pub(crate) active_sessions: usize,
    pub(crate) trashed_sessions: usize,
    pub(crate) active_folders: usize,
    pub(crate) total_history_items: u64,
    pub(crate) wal_size_bytes: u64,
}

#[derive(Debug, Default)]
struct MetricsState {
    counts: StoreCounts,
    pending_io_jobs: usize,
    load: IoStatsTracker,
    commit_step: IoStatsTracker,
    purge: IoStatsTracker,
}

/// Thread-safe metrics handle readable outside the `Session` main loop.
#[derive(Debug, Default)]
pub struct SessionMetrics {
    inner: RwLock<MetricsState>,
}

impl SessionMetrics {
    /// Returns a point-in-time clone of `Session` observability metrics.
    #[must_use]
    pub fn snapshot(&self) -> SessionMetricsSnapshot {
        let Ok(guard) = self.inner.read() else {
            return SessionMetricsSnapshot::default();
        };
        SessionMetricsSnapshot {
            active_sessions: guard.counts.active_sessions,
            trashed_sessions: guard.counts.trashed_sessions,
            active_folders: guard.counts.active_folders,
            total_history_items: guard.counts.total_history_items,
            pending_io_jobs: guard.pending_io_jobs,
            wal_size_bytes: guard.counts.wal_size_bytes,
            load_stats: guard.load.snapshot(),
            commit_step_stats: guard.commit_step.snapshot(),
            purge_stats: guard.purge.snapshot(),
        }
    }

    pub(crate) fn set_counts(&self, counts: StoreCounts) {
        if let Ok(mut guard) = self.inner.write() {
            guard.counts = counts;
        }
    }

    pub(crate) fn adjust_pending(&self, delta: isize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.pending_io_jobs = guard.pending_io_jobs.saturating_add_signed(delta);
        }
    }

    pub(crate) fn record_op(&self, op: SessionMetricOp, duration_ms: u64, ok: bool) {
        if let Ok(mut guard) = self.inner.write() {
            match op {
                SessionMetricOp::Load => guard.load.record(duration_ms, ok),
                SessionMetricOp::CommitStep => guard.commit_step.record(duration_ms, ok),
                SessionMetricOp::Purge => guard.purge.record(duration_ms, ok),
                SessionMetricOp::Other => {}
            }
        }
    }
}
