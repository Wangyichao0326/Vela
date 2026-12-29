//! Authorization permits, execution leases, and retained pagination snapshots.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::{CancellationToken, ModelFacingError, TraceContext};

use super::ops::FilesystemScope;
use super::plan::{FilesystemPlan, edit_enabled, filesystem_enabled};
use super::stale_filesystem;
use super::stamp::FileStamp;

/// Policy's immutable filesystem constraints, captured before any user interaction.
pub struct FilesystemResources {
    /// Working-directory identity, absent if it could not be established.
    pub root: Option<FileStamp>,
    /// Identity of each named workspace root.
    pub workspace_roots: BTreeMap<String, FileStamp>,
    /// Declared target identities in operation order. Missing resources cannot become readable.
    pub targets: Vec<Option<FileStamp>>,
    /// Policy predicate on absolute, symlink-free paths, including traversal and ignore files.
    pub allows_path: Box<dyn Fn(&Path) -> bool + Send + Sync>,
}

/// Move-only approval for the declared targets. Only trusted in-process Policy issues it.
pub struct FilesystemPermit {
    plan: FilesystemPlan,
    revision: u64,
    revoked: CancellationToken,
    resources: FilesystemResources,
}

impl FilesystemPermit {
    /// Bind the actual evaluated policy snapshot and its revocation signal.
    #[must_use]
    pub fn issue(
        plan: FilesystemPlan,
        revision: u64,
        revoked: CancellationToken,
        resources: FilesystemResources,
    ) -> Self {
        Self {
            plan,
            revision,
            revoked,
            resources,
        }
    }

    /// Observe revocation while a worker result is in transit.
    #[must_use]
    pub fn revocation(&self) -> CancellationToken {
        self.revoked.child_token()
    }

    /// Consume a single approval at Tool admission. This does not authorize opening files.
    ///
    /// # Errors
    /// Refuses cancelled, stale or substituted requests.
    pub fn consume(
        self,
        plan: &FilesystemPlan,
        trace: &TraceContext,
        scope: &FilesystemScope,
    ) -> Result<u64, ModelFacingError> {
        self.check(plan, trace, scope)?;
        Ok(self.revision)
    }

    /// Consume authorization for a single confined execution.
    ///
    /// # Errors
    /// Refuses invalid admission, unavailable platforms and restricted profiles.
    pub fn into_execution(
        self,
        plan: &FilesystemPlan,
        trace: &TraceContext,
        scope: &FilesystemScope,
    ) -> Result<FilesystemLease, ModelFacingError> {
        self.check(plan, trace, scope)?;
        if !filesystem_enabled(&scope.filter)
            || (plan.is_edit() && !edit_enabled(&scope.filter))
            || self.resources.targets.len() != plan.steps().len()
        {
            return Err(stale_filesystem());
        }
        Ok(FilesystemLease {
            plan: self.plan,
            revoked: self.revoked,
            resources: self.resources,
        })
    }

    fn check(
        &self,
        plan: &FilesystemPlan,
        trace: &TraceContext,
        scope: &FilesystemScope,
    ) -> Result<(), ModelFacingError> {
        if self.plan.cancellation().is_cancelled() {
            return Err(ModelFacingError::tool_cancelled("filesystem cancelled"));
        }
        if !self.plan.same_allocation(plan)
            || !plan.matches_trace(trace)
            || plan.scope() != scope
            || self.revision < scope.expected_revision
            || self.revoked.is_cancelled()
        {
            return Err(stale_filesystem());
        }
        Ok(())
    }
}

/// Execution-only state, never accepted from model JSON.
pub struct FilesystemLease {
    /// Same allocation checked by Policy.
    pub plan: FilesystemPlan,
    /// Invalidated on policy or registry changes.
    pub revoked: CancellationToken,
    /// Bound targets and dynamic path checks.
    pub resources: FilesystemResources,
}

impl FilesystemLease {
    /// Retained text is exposed on the execution lease only, after authorization.
    #[must_use]
    pub fn snapshot(&self) -> Option<&FilesystemSnapshot> {
        self.plan.snapshot()
    }
}

/// Remaining per-operation section range inside an [`FilesystemSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSection {
    /// Model-supplied operation identifier (`[a-zA-Z0-9_]{1,32}`).
    pub id: String,
    /// Inclusive UTF-8 start byte offset inside [`FilesystemSnapshot::text`].
    pub start: usize,
    /// Exclusive UTF-8 end byte offset inside [`FilesystemSnapshot::text`].
    pub end: usize,
}

/// A bounded, immutable tail. No file descriptors, permissions or mutable cursors.
#[derive(Clone)]
pub struct FilesystemSnapshot {
    /// Captured UTF-8 data.
    pub text: Arc<str>,
    /// Next UTF-8 boundary in the capture.
    pub offset: usize,
    /// Optional per-operation byte ranges within `text` for targeted `op` resumption.
    pub sections: Arc<[SnapshotSection]>,
    /// Identities of authorized paths, including dynamic targets and ignore files.
    pub versions: Arc<BTreeMap<PathBuf, FileStamp>>,
}

impl FilesystemSnapshot {
    /// Returns active `(id, remaining_bytes)` pairs at or after [`Self::offset`].
    #[must_use]
    pub fn active_sections(&self) -> Vec<(&str, usize)> {
        self.sections
            .iter()
            .filter_map(|sec| {
                let start = sec.start.max(self.offset);
                (sec.end > start && sec.end <= self.text.len())
                    .then(|| (sec.id.as_str(), sec.end - start))
            })
            .collect()
    }

    /// Returns `true` if `op_id` still has unread bytes in this snapshot.
    #[must_use]
    pub fn has_section(&self, op_id: &str) -> bool {
        self.sections.iter().any(|sec| {
            let start = sec.start.max(self.offset);
            sec.id == op_id && sec.end > start && sec.end <= self.text.len()
        })
    }

    /// Reorders unread sections so `op_id` appears first at offset 0.
    #[must_use]
    pub fn focus_section(&self, op_id: &str) -> Option<Self> {
        let target_idx = self.sections.iter().position(|sec| {
            let start = sec.start.max(self.offset);
            sec.id == op_id && sec.end > start && sec.end <= self.text.len()
        })?;
        let mut ordered = Vec::with_capacity(self.sections.len());
        ordered.push(target_idx);
        for (idx, sec) in self.sections.iter().enumerate() {
            if idx != target_idx && sec.end > sec.start.max(self.offset) {
                ordered.push(idx);
            }
        }
        let mut new_text = String::new();
        let mut new_sections = Vec::with_capacity(ordered.len());
        for idx in ordered {
            let sec = &self.sections[idx];
            let slice_start = sec.start.max(self.offset);
            let slice = self.text.get(slice_start..sec.end)?;
            let new_start = new_text.len();
            new_text.push_str(slice);
            if !new_text.ends_with('\n') {
                new_text.push('\n');
            }
            new_sections.push(SnapshotSection {
                id: sec.id.clone(),
                start: new_start,
                end: new_text.len(),
            });
        }
        Some(Self {
            text: new_text.into(),
            offset: 0,
            sections: new_sections.into(),
            versions: self.versions.clone(),
        })
    }
}

/// Private page exchange. Only the visible result goes into `ToolResult` and history.
pub struct FilesystemPage {
    /// Private per-run salt for file version tags. Reset when the mode changes.
    pub version_salt: [u8; 16],
    /// Maximum visible bytes, including the continuation footer.
    pub limit: usize,
    /// Single write by the Tool worker, read only after receiving a successful reply.
    pub remainder: OnceLock<FilesystemSnapshot>,
}
