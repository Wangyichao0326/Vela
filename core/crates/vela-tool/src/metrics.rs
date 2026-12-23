//! Runtime observability counters and per-tool latency histograms for `Tool`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::RwLock;

use vela_protocol::{ModelErrorCode, ToolOutcome};

const DURATION_WINDOW_SIZE: usize = 256;

/// Per-tool execution statistics exported inside [`ToolMetricsSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolExecutionMetrics {
    /// Total completed invocations.
    pub calls: u64,
    /// Total Tier 1 failures (including timeouts and cancellations).
    pub failures: u64,
    /// Total timeouts.
    pub timeouts: u64,
    /// Total cancellations.
    pub cancellations: u64,
    /// Cumulative duration in milliseconds.
    pub total_duration_ms: u64,
    /// Median duration in milliseconds over the recent sliding window.
    pub p50_duration_ms: u64,
    /// 95th-percentile duration in milliseconds over the recent sliding window.
    pub p95_duration_ms: u64,
}

#[derive(Debug, Default)]
struct ToolStatsTracker {
    calls: u64,
    failures: u64,
    timeouts: u64,
    cancellations: u64,
    total_duration_ms: u64,
    recent_durations_ms: VecDeque<u64>,
}

impl ToolStatsTracker {
    fn record(&mut self, outcome: &ToolOutcome, duration_ms: u64) {
        self.calls = self.calls.saturating_add(1);
        self.total_duration_ms = self.total_duration_ms.saturating_add(duration_ms);
        if self.recent_durations_ms.len() >= DURATION_WINDOW_SIZE {
            self.recent_durations_ms.pop_front();
        }
        self.recent_durations_ms.push_back(duration_ms);

        if let ToolOutcome::Error { code, .. } = outcome {
            self.failures = self.failures.saturating_add(1);
            match code {
                ModelErrorCode::ToolTimedOut => {
                    self.timeouts = self.timeouts.saturating_add(1);
                }
                ModelErrorCode::ToolCancelled => {
                    self.cancellations = self.cancellations.saturating_add(1);
                }
                _ => {}
            }
        }
    }

    fn snapshot(&self) -> ToolExecutionMetrics {
        let mut sorted: Vec<u64> = self.recent_durations_ms.iter().copied().collect();
        sorted.sort_unstable();
        ToolExecutionMetrics {
            calls: self.calls,
            failures: self.failures,
            timeouts: self.timeouts,
            cancellations: self.cancellations,
            total_duration_ms: self.total_duration_ms,
            p50_duration_ms: percentile(&sorted, 50),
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

/// Point-in-time runtime observability snapshot for `Tool`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolMetricsSnapshot {
    /// Registered Mode A tools.
    pub mode_a_tools: usize,
    /// Registered Mode B tools.
    pub mode_b_tools: usize,
    /// Currently in-flight Mode A tasks.
    pub in_flight_mode_a: usize,
    /// Currently in-flight Mode B invocations.
    pub in_flight_mode_b: usize,
    /// Per-tool call, failure, timeout, cancellation, and latency stats.
    pub per_tool: BTreeMap<String, ToolExecutionMetrics>,
}

#[derive(Debug, Default)]
struct MetricsState {
    mode_a_tools: usize,
    mode_b_tools: usize,
    in_flight_mode_a: usize,
    in_flight_mode_b: usize,
    per_tool: BTreeMap<String, ToolStatsTracker>,
}

/// Thread-safe handle for reading [`ToolMetricsSnapshot`] outside the `Tool` main loop.
#[derive(Debug, Default)]
pub struct ToolMetrics {
    inner: RwLock<MetricsState>,
}

impl ToolMetrics {
    /// Returns a point-in-time clone of `Tool` metrics.
    #[must_use]
    pub fn snapshot(&self) -> ToolMetricsSnapshot {
        let Ok(guard) = self.inner.read() else {
            return ToolMetricsSnapshot::default();
        };
        let per_tool = guard
            .per_tool
            .iter()
            .map(|(k, v)| (k.clone(), v.snapshot()))
            .collect();
        ToolMetricsSnapshot {
            mode_a_tools: guard.mode_a_tools,
            mode_b_tools: guard.mode_b_tools,
            in_flight_mode_a: guard.in_flight_mode_a,
            in_flight_mode_b: guard.in_flight_mode_b,
            per_tool,
        }
    }

    pub(crate) fn set_registry_counts(&self, mode_a: usize, mode_b: usize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.mode_a_tools = mode_a;
            guard.mode_b_tools = mode_b;
        }
    }

    pub(crate) fn adjust_in_flight(&self, local_delta: isize, remote_delta: isize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.in_flight_mode_a = guard.in_flight_mode_a.saturating_add_signed(local_delta);
            guard.in_flight_mode_b = guard.in_flight_mode_b.saturating_add_signed(remote_delta);
        }
    }

    pub(crate) fn record_outcome(&self, tool_name: &str, outcome: &ToolOutcome, duration_ms: u64) {
        if let Ok(mut guard) = self.inner.write() {
            guard
                .per_tool
                .entry(tool_name.to_owned())
                .or_default()
                .record(outcome, duration_ms);
        }
    }
}
