//! Runtime observability counters, latency windows, and token usage metrics for `Model`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::RwLock;

use vela_protocol::TokenUsage;

const LATENCY_WINDOW_SIZE: usize = 256;

/// Categorized failure reason recorded in [`ProviderMetrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderErrorKind {
    /// Transient HTTP/network/stream failures exhausted all retry attempts.
    TransientExhausted,
    /// Non-retryable upstream rejection (e.g., `400`, `401`, `403`, `404`) or capability error.
    Rejected,
    /// Per-provider bounded wait queue was full.
    QueueFull,
    /// Model identifier could not be routed to an enabled provider.
    Routing,
    /// Request was cancelled while queued, connecting, streaming, or backing off.
    Cancelled,
    /// Unsupported protocol adapter or invalid provider configuration.
    Config,
}

/// Per-provider request, latency, retry, and error counters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderMetrics {
    /// Total completed requests (succeeded or failed).
    pub requests: u64,
    /// Total transient retry attempts issued.
    pub retries: u64,
    /// Total `ModelStreamReset` notifications emitted mid-stream.
    pub stream_resets: u64,
    /// Failure counts grouped by [`ProviderErrorKind`].
    pub failures_by_kind: BTreeMap<ProviderErrorKind, u64>,
    /// Cumulative end-to-end request duration in milliseconds.
    pub total_duration_ms: u64,
    /// Median end-to-end duration in milliseconds over the recent window.
    pub p50_duration_ms: u64,
    /// Median time-to-first-token (TTFT) in milliseconds over the recent window.
    pub p50_ttft_ms: u64,
    /// Aggregated token usage across all models served by this provider.
    pub token_usage: TokenUsage,
}

#[derive(Debug, Default)]
struct ProviderStatsTracker {
    requests: u64,
    retries: u64,
    stream_resets: u64,
    failures_by_kind: BTreeMap<ProviderErrorKind, u64>,
    total_duration_ms: u64,
    recent_durations_ms: VecDeque<u64>,
    recent_ttft_ms: VecDeque<u64>,
    token_usage: TokenUsage,
}

impl ProviderStatsTracker {
    fn record_duration(&mut self, duration_ms: u64) {
        self.requests = self.requests.saturating_add(1);
        self.total_duration_ms = self.total_duration_ms.saturating_add(duration_ms);
        push_window(&mut self.recent_durations_ms, duration_ms);
    }

    fn record_ttft(&mut self, ttft_ms: u64) {
        push_window(&mut self.recent_ttft_ms, ttft_ms);
    }

    fn record_failure(&mut self, kind: ProviderErrorKind) {
        let count = self.failures_by_kind.entry(kind).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn snapshot(&self) -> ProviderMetrics {
        ProviderMetrics {
            requests: self.requests,
            retries: self.retries,
            stream_resets: self.stream_resets,
            failures_by_kind: self.failures_by_kind.clone(),
            total_duration_ms: self.total_duration_ms,
            p50_duration_ms: median(&self.recent_durations_ms),
            p50_ttft_ms: median(&self.recent_ttft_ms),
            token_usage: self.token_usage,
        }
    }
}

fn push_window(window: &mut VecDeque<u64>, value: u64) {
    if window.len() >= LATENCY_WINDOW_SIZE {
        window.pop_front();
    }
    window.push_back(value);
}

fn median(window: &VecDeque<u64>) -> u64 {
    if window.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = window.iter().copied().collect();
    sorted.sort_unstable();
    sorted[sorted.len().saturating_sub(1) / 2]
}

/// Point-in-time observability snapshot for the `Model` module.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelMetricsSnapshot {
    /// Active provider configuration revision loaded in the router snapshot.
    pub config_revision: u64,
    /// Number of configured providers currently mounted.
    pub provider_count: usize,
    /// Number of currently in-flight `ModelGenerate` requests.
    pub in_flight_requests: usize,
    /// Number of `ModelGenerate` requests currently waiting on config sync.
    pub pending_config_sync_requests: usize,
    /// Per-provider execution, retry, reset, error, latency, and token metrics.
    pub per_provider: BTreeMap<String, ProviderMetrics>,
    /// Aggregated token usage keyed by `"<provider>:<model>"`.
    pub per_model_usage: BTreeMap<String, TokenUsage>,
}

#[derive(Debug, Default)]
struct MetricsState {
    config_revision: u64,
    provider_count: usize,
    in_flight_requests: usize,
    pending_config_sync_requests: usize,
    per_provider: BTreeMap<String, ProviderStatsTracker>,
    per_model_usage: BTreeMap<String, TokenUsage>,
}

/// Thread-safe handle for inspecting [`ModelMetricsSnapshot`] outside the `Model` main loop.
#[derive(Debug, Default)]
pub struct ModelMetrics {
    inner: RwLock<MetricsState>,
}

impl ModelMetrics {
    /// Returns a point-in-time clone of `Model` observability metrics.
    #[must_use]
    pub fn snapshot(&self) -> ModelMetricsSnapshot {
        let Ok(guard) = self.inner.read() else {
            return ModelMetricsSnapshot::default();
        };
        let per_provider = guard
            .per_provider
            .iter()
            .map(|(k, v)| (k.clone(), v.snapshot()))
            .collect();
        ModelMetricsSnapshot {
            config_revision: guard.config_revision,
            provider_count: guard.provider_count,
            in_flight_requests: guard.in_flight_requests,
            pending_config_sync_requests: guard.pending_config_sync_requests,
            per_provider,
            per_model_usage: guard.per_model_usage.clone(),
        }
    }

    pub(crate) fn set_snapshot_meta(&self, revision: u64, provider_count: usize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.config_revision = revision;
            guard.provider_count = provider_count;
        }
    }

    pub(crate) fn adjust_in_flight(&self, delta: isize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.in_flight_requests = guard.in_flight_requests.saturating_add_signed(delta);
        }
    }

    pub(crate) fn set_pending_sync(&self, count: usize) {
        if let Ok(mut guard) = self.inner.write() {
            guard.pending_config_sync_requests = count;
        }
    }

    pub(crate) fn record_retry(&self, provider: &str) {
        if let Ok(mut guard) = self.inner.write() {
            let entry = guard.per_provider.entry(provider.to_owned()).or_default();
            entry.retries = entry.retries.saturating_add(1);
        }
    }

    pub(crate) fn record_stream_reset(&self, provider: &str) {
        if let Ok(mut guard) = self.inner.write() {
            let entry = guard.per_provider.entry(provider.to_owned()).or_default();
            entry.stream_resets = entry.stream_resets.saturating_add(1);
        }
    }

    pub(crate) fn record_ttft(&self, provider: &str, ttft_ms: u64) {
        if let Ok(mut guard) = self.inner.write() {
            guard
                .per_provider
                .entry(provider.to_owned())
                .or_default()
                .record_ttft(ttft_ms);
        }
    }

    pub(crate) fn record_success(
        &self,
        provider: &str,
        model: &str,
        duration_ms: u64,
        usage: &TokenUsage,
    ) {
        if let Ok(mut guard) = self.inner.write() {
            let entry = guard.per_provider.entry(provider.to_owned()).or_default();
            entry.record_duration(duration_ms);
            entry.token_usage.accumulate(usage);

            let key = format!("{provider}:{model}");
            guard
                .per_model_usage
                .entry(key)
                .or_default()
                .accumulate(usage);
        }
    }

    pub(crate) fn record_failure(&self, provider: &str, kind: ProviderErrorKind, duration_ms: u64) {
        if let Ok(mut guard) = self.inner.write() {
            let entry = guard.per_provider.entry(provider.to_owned()).or_default();
            entry.record_duration(duration_ms);
            entry.record_failure(kind);
        }
    }
}
