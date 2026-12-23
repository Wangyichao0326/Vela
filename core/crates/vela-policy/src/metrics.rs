//! Thread-safe runtime observability metrics for the `Policy` module.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::rules::{FunnelOutcome, Level};
use vela_protocol::{PolicyDecision, PolicyMode};

/// Approval candidates by operation level, before same-batch grant reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApprovalCounts {
    /// Ordinary edits.
    pub workspace: u64,
    /// Builds, downloads and local programs.
    pub development: u64,
    /// External, destructive or uncertain operations.
    pub elevated: u64,
    /// Mandatory one-time confirmations.
    pub critical: u64,
}

/// Point-in-time snapshot of `Policy` module observability counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PolicyMetricsSnapshot {
    /// Active static policy configuration revision.
    pub config_revision: u64,
    /// Number of cached tool risk entries.
    pub cached_tool_count: usize,
    /// Total tool calls directly allowed (Layers 2–4).
    pub allowed_direct: u64,
    /// Total tool calls allowed via `AllowForSession` cache (Layer 3).
    pub allowed_by_session_grant: u64,
    /// Total `shell` calls automatically allowed by `WorkspaceAuto` safety analysis.
    pub allowed_shell_auto: u64,
    /// Total tool calls routed to `AskUser`.
    pub asked_user: u64,
    /// Interactive mode candidates.
    pub interactive: ApprovalCounts,
    /// Workspace auto mode candidates.
    pub workspace_auto: ApprovalCounts,
    /// Full auto mode candidates.
    pub full_auto: ApprovalCounts,
    /// Actual approval events published, excluding queued items resolved by grants.
    pub prompts_sent: u64,
    /// Total tool calls denied (`Static Deny` or human `Deny`).
    pub denied: u64,
    /// Current batches awaiting metadata/config sync.
    pub pending_metadata_batches: usize,
    /// Current batches awaiting human approval.
    pub pending_approval_batches: usize,
    /// Total pending approvals cancelled by `RunCancelNotice` or `ShutdownSignal`.
    pub cancelled_approvals: u64,
    /// Total static rule hot-reload updates applied.
    pub config_reloads: u64,
}

/// Lock-free atomic metrics container shared between `PolicyServiceState` and `PolicyHandle`.
#[derive(Debug, Default)]
pub struct PolicyMetrics {
    config_revision: AtomicU64,
    cached_tool_count: AtomicUsize,
    allowed_direct: AtomicU64,
    allowed_by_session_grant: AtomicU64,
    allowed_shell_auto: AtomicU64,
    asked_user: AtomicU64,
    by_mode: [[AtomicU64; 4]; 3],
    prompts_sent: AtomicU64,
    denied: AtomicU64,
    pending_metadata_batches: AtomicUsize,
    pending_approval_batches: AtomicUsize,
    cancelled_approvals: AtomicU64,
    config_reloads: AtomicU64,
}

impl PolicyMetrics {
    /// Captures a consistent point-in-time snapshot of all `Policy` metrics.
    #[must_use]
    pub fn snapshot(&self) -> PolicyMetricsSnapshot {
        PolicyMetricsSnapshot {
            config_revision: self.config_revision.load(Ordering::Relaxed),
            cached_tool_count: self.cached_tool_count.load(Ordering::Relaxed),
            allowed_direct: self.allowed_direct.load(Ordering::Relaxed),
            allowed_by_session_grant: self.allowed_by_session_grant.load(Ordering::Relaxed),
            allowed_shell_auto: self.allowed_shell_auto.load(Ordering::Relaxed),
            asked_user: self.asked_user.load(Ordering::Relaxed),
            interactive: self.counts(PolicyMode::Interactive),
            workspace_auto: self.counts(PolicyMode::WorkspaceAuto),
            full_auto: self.counts(PolicyMode::FullAuto),
            prompts_sent: self.prompts_sent.load(Ordering::Relaxed),
            denied: self.denied.load(Ordering::Relaxed),
            pending_metadata_batches: self.pending_metadata_batches.load(Ordering::Relaxed),
            pending_approval_batches: self.pending_approval_batches.load(Ordering::Relaxed),
            cancelled_approvals: self.cancelled_approvals.load(Ordering::Relaxed),
            config_reloads: self.config_reloads.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_config_revision(&self, revision: u64) {
        self.config_revision.store(revision, Ordering::Relaxed);
    }

    pub(crate) fn set_cached_tool_count(&self, count: usize) {
        self.cached_tool_count.store(count, Ordering::Relaxed);
    }

    pub(crate) fn record_evaluation(&self, mode: PolicyMode, tool: &str, outcome: &FunnelOutcome) {
        let decision = match &outcome.decision {
            PolicyDecision::Allow { .. } => {
                if outcome.from_session_grant {
                    self.record_allow_session_grant();
                } else if outcome.from_shell_auto_approval {
                    self.record_allow_shell_auto();
                } else {
                    self.record_allow_direct();
                }
                "allow"
            }
            PolicyDecision::AskUser { .. } => {
                self.record_ask_user(mode, outcome.risk.level);
                "ask"
            }
            PolicyDecision::Deny { .. } => {
                self.record_deny();
                "deny"
            }
        };
        tracing::debug!(?mode, tool, level=?outcome.risk.level, reason=outcome.risk.reason,
                        decision, via_grant=outcome.from_session_grant, "policy evaluation");
    }

    pub(crate) fn record_allow_direct(&self) {
        self.allowed_direct.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_allow_session_grant(&self) {
        self.allowed_by_session_grant
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_allow_shell_auto(&self) {
        self.allowed_shell_auto.fetch_add(1, Ordering::Relaxed);
    }

    fn counts(&self, mode: PolicyMode) -> ApprovalCounts {
        let [workspace, development, elevated, critical] = self.by_mode
            [usize::from(mode.strictness_rank())]
        .each_ref()
        .map(|count| count.load(Ordering::Relaxed));
        ApprovalCounts {
            workspace,
            development,
            elevated,
            critical,
        }
    }

    pub(crate) fn record_prompt(&self) {
        self.prompts_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_ask_user(&self, mode: PolicyMode, level: Level) {
        let index = match level {
            Level::Workspace => 0,
            Level::Development => 1,
            Level::Elevated => 2,
            Level::Critical => 3,
            Level::SafeRead | Level::Forbidden => return,
        };
        self.by_mode[usize::from(mode.strictness_rank())][index].fetch_add(1, Ordering::Relaxed);
        self.asked_user.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_deny(&self) {
        self.denied.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn set_pending_metadata_batches(&self, count: usize) {
        self.pending_metadata_batches
            .store(count, Ordering::Relaxed);
    }

    pub(crate) fn set_pending_approval_batches(&self, count: usize) {
        self.pending_approval_batches
            .store(count, Ordering::Relaxed);
    }

    pub(crate) fn record_cancelled_approval(&self, count: u64) {
        self.cancelled_approvals.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn record_config_reload(&self) {
        self.config_reloads.fetch_add(1, Ordering::Relaxed);
    }
}
