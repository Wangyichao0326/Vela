//! Thread-safe observability metrics and point-in-time snapshots for `Skill`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Read-only point-in-time snapshot of [`SkillMetrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SkillMetricsSnapshot {
    /// Number of background catalog scans completed (including startup).
    pub scans_completed: u64,
    /// Total `PrepareSkills` activation requests started.
    pub activations_started: u64,
    /// Total `PrepareSkills` requests completed successfully.
    pub activations_completed: u64,
    /// Total `PrepareSkills` requests that failed or were cancelled.
    pub activations_failed: u64,
    /// Number of activations currently awaiting `PolicyCheck` or `ReadSkillPage` replies.
    pub pending_activations: usize,
    /// Number of indexed skills in the latest catalog snapshot.
    pub discovered_skills: usize,
}

/// Thread-safe metrics accumulator shared between the `Skill` main loop, worker, and handle.
#[derive(Debug, Default)]
pub struct SkillMetrics {
    scans_completed: AtomicU64,
    activations_started: AtomicU64,
    activations_completed: AtomicU64,
    activations_failed: AtomicU64,
    pending_activations: AtomicUsize,
    discovered_skills: AtomicUsize,
}

impl SkillMetrics {
    /// Captures a consistent read-only [`SkillMetricsSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> SkillMetricsSnapshot {
        SkillMetricsSnapshot {
            scans_completed: self.scans_completed.load(Ordering::Relaxed),
            activations_started: self.activations_started.load(Ordering::Relaxed),
            activations_completed: self.activations_completed.load(Ordering::Relaxed),
            activations_failed: self.activations_failed.load(Ordering::Relaxed),
            pending_activations: self.pending_activations.load(Ordering::Relaxed),
            discovered_skills: self.discovered_skills.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn record_scan(&self, skill_count: usize) {
        self.scans_completed.fetch_add(1, Ordering::Relaxed);
        self.discovered_skills.store(skill_count, Ordering::Relaxed);
    }

    pub(crate) fn inc_activations_started(&self) {
        self.activations_started.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_activations_completed(&self) {
        self.activations_completed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn inc_activations_failed(&self) {
        self.activations_failed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn set_pending_activations(&self, count: usize) {
        self.pending_activations.store(count, Ordering::Relaxed);
    }
}
