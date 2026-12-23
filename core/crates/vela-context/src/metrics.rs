//! Thread-safe runtime observability metrics for the `Context` module.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Point-in-time snapshot of `Context` module observability counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextMetricsSnapshot {
    /// Active `ContextConfig` revision.
    pub config_revision: u64,
    /// Number of root sessions currently held in the main history LRU cache.
    pub cached_root_sessions: usize,
    /// Number of child sub-sessions currently held in the isolated temporary cache.
    pub cached_sub_sessions: usize,
    /// Number of cached tool descriptors.
    pub cached_tools: usize,
    /// Number of cached model descriptors.
    pub cached_models: usize,
    /// Total `SessionHistoryCache` hits (zero `SessionLoad` needed).
    pub cache_hits: u64,
    /// Total `SessionHistoryCache` misses requiring `SessionLoad(Effective)`.
    pub cache_misses: u64,
    /// Total `ContextAssemble` requests completed successfully.
    pub assemble_succeeded: u64,
    /// Total `ContextAssemble` requests failed with `SystemError`.
    pub assemble_failed: u64,
    /// Total `ContextAssemble` requests cancelled before completion.
    pub assemble_cancelled: u64,
    /// Total observation masking passes persisted.
    pub mask_triggered: u64,
    /// Total tool outputs masked across all masking passes.
    pub masked_tool_outputs_total: u64,
    /// Cumulative estimated tokens freed by observation masking.
    pub mask_saved_tokens_est_total: u64,
    /// Total fallback LLM compaction passes persisted.
    pub compaction_triggered: u64,
    /// Total `SystemError::ContextOverflow` errors returned.
    pub overflow_errors: u64,
    /// Total assemblies where progressive tool disclosure (`discover_tools`) was active.
    pub progressive_disclosure_steps: u64,
    /// Most recent absolute token calibration error (`|actual - estimated|`).
    pub last_calibration_error_abs: u64,
    /// Number of `ContextAssemble` state machines currently in flight.
    pub pending_assembles: usize,
}

/// Lock-free atomic metrics container shared between `ContextServiceState` and `ContextHandle`.
#[derive(Debug, Default)]
pub struct ContextMetrics {
    config_revision: AtomicU64,
    cached_root_sessions: AtomicUsize,
    cached_sub_sessions: AtomicUsize,
    cached_tools: AtomicUsize,
    cached_models: AtomicUsize,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    assemble_succeeded: AtomicU64,
    assemble_failed: AtomicU64,
    assemble_cancelled: AtomicU64,
    mask_triggered: AtomicU64,
    masked_tool_outputs_total: AtomicU64,
    mask_saved_tokens_est_total: AtomicU64,
    compaction_triggered: AtomicU64,
    overflow_errors: AtomicU64,
    progressive_disclosure_steps: AtomicU64,
    last_calibration_error_abs: AtomicU64,
    pending_assembles: AtomicUsize,
}

impl ContextMetrics {
    /// Captures a consistent point-in-time snapshot of all `Context` metrics.
    #[must_use]
    pub fn snapshot(&self) -> ContextMetricsSnapshot {
        ContextMetricsSnapshot {
            config_revision: self.config_revision.load(Ordering::Relaxed),
            cached_root_sessions: self.cached_root_sessions.load(Ordering::Relaxed),
            cached_sub_sessions: self.cached_sub_sessions.load(Ordering::Relaxed),
            cached_tools: self.cached_tools.load(Ordering::Relaxed),
            cached_models: self.cached_models.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            assemble_succeeded: self.assemble_succeeded.load(Ordering::Relaxed),
            assemble_failed: self.assemble_failed.load(Ordering::Relaxed),
            assemble_cancelled: self.assemble_cancelled.load(Ordering::Relaxed),
            mask_triggered: self.mask_triggered.load(Ordering::Relaxed),
            masked_tool_outputs_total: self.masked_tool_outputs_total.load(Ordering::Relaxed),
            mask_saved_tokens_est_total: self.mask_saved_tokens_est_total.load(Ordering::Relaxed),
            compaction_triggered: self.compaction_triggered.load(Ordering::Relaxed),
            overflow_errors: self.overflow_errors.load(Ordering::Relaxed),
            progressive_disclosure_steps: self.progressive_disclosure_steps.load(Ordering::Relaxed),
            last_calibration_error_abs: self.last_calibration_error_abs.load(Ordering::Relaxed),
            pending_assembles: self.pending_assembles.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_config_revision(&self, revision: u64) {
        self.config_revision.store(revision, Ordering::Relaxed);
    }

    pub(crate) fn set_cache_counts(&self, root_sessions: usize, sub_sessions: usize) {
        self.cached_root_sessions
            .store(root_sessions, Ordering::Relaxed);
        self.cached_sub_sessions
            .store(sub_sessions, Ordering::Relaxed);
    }

    pub(crate) fn set_metadata_counts(&self, tools: usize, models: usize) {
        self.cached_tools.store(tools, Ordering::Relaxed);
        self.cached_models.store(models, Ordering::Relaxed);
    }

    pub(crate) fn record_cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_assemble_succeeded(&self) {
        self.assemble_succeeded.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_assemble_failed(&self) {
        self.assemble_failed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_assemble_cancelled(&self, count: u64) {
        self.assemble_cancelled.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn record_mask(&self, masked_outputs: usize, saved_tokens_est: u64) {
        self.mask_triggered.fetch_add(1, Ordering::Relaxed);
        self.masked_tool_outputs_total
            .fetch_add(masked_outputs as u64, Ordering::Relaxed);
        self.mask_saved_tokens_est_total
            .fetch_add(saved_tokens_est, Ordering::Relaxed);
    }

    pub(crate) fn record_compaction(&self) {
        self.compaction_triggered.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_overflow(&self) {
        self.overflow_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_progressive_disclosure(&self) {
        self.progressive_disclosure_steps
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn set_last_calibration_error_abs(&self, abs_err: u64) {
        self.last_calibration_error_abs
            .store(abs_err, Ordering::Relaxed);
    }

    pub(crate) fn set_pending_assembles(&self, count: usize) {
        self.pending_assembles.store(count, Ordering::Relaxed);
    }
}
