//! Compiled filesystem plan and platform feature checks.

use std::fmt;
use std::path::Path;
#[cfg(any(windows, target_os = "macos"))]
use std::path::PathBuf;
use std::sync::Arc;

use crate::{CancellationToken, ModelFacingError, ToolCall, ToolCallId, ToolFilter, TraceContext};

use super::lease::FilesystemSnapshot;
use super::ops::{FilesystemAccess, FilesystemOp, FilesystemScope, FilesystemStep};
use super::{CompileFilesystem, stale_filesystem};

/// Immutable plan shared across the three services. Identity is the allocation, not the call ID.
#[derive(Clone)]
pub struct FilesystemPlan(Arc<Plan>);

struct Plan {
    trace: TraceContext,
    scope: FilesystemScope,
    cancellation: CancellationToken,
    call_id: ToolCallId,
    edit: bool,
    steps: Arc<[FilesystemStep]>,
    issues: Arc<[Option<&'static str>]>,
    shell: Option<Arc<ToolCall>>,
    snapshot: Option<Arc<FilesystemSnapshot>>,
}

impl fmt::Debug for FilesystemPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilesystemPlan")
            .field("steps", &self.0.steps.len())
            .finish_non_exhaustive()
    }
}

impl FilesystemPlan {
    /// Constructed by Tool after full compilation.
    #[must_use]
    pub fn compiled(
        trace: TraceContext,
        request: CompileFilesystem,
        steps: Vec<FilesystemStep>,
    ) -> Self {
        let issues = vec![None; steps.len()];
        Self::compiled_with_issues(trace, request, steps, issues)
    }

    /// Construct an files plan with path validation failures retained by operation index.
    #[must_use]
    pub fn compiled_with_issues(
        trace: TraceContext,
        request: CompileFilesystem,
        steps: Vec<FilesystemStep>,
        issues: Vec<Option<&'static str>>,
    ) -> Self {
        Self(Arc::new(Plan {
            trace,
            scope: request.scope,
            cancellation: request.cancellation,
            call_id: request.call.id,
            edit: request.call.name == "edit",
            steps: steps.into(),
            issues: issues.into(),
            shell: None,
            snapshot: None,
        }))
    }

    /// Bind a retained result to a fresh approval. Never retain the preceding snapshot chain.
    ///
    /// # Errors
    /// Rejects a changed run, session, working directory, profile or mode.
    pub fn resume(
        &self,
        trace: TraceContext,
        request: CompileFilesystem,
        snapshot: Arc<FilesystemSnapshot>,
    ) -> Result<Self, ModelFacingError> {
        let mut expected = self.0.trace.clone();
        expected.step_index = trace.step_index;
        if expected != trace
            || trace.run_id.is_none()
            || trace.session_id.is_none()
            || trace.step_index.is_none()
            || self.is_edit()
            || request.call.name != "files"
            || self.scope() != &request.scope
            || self.cancellation().is_cancelled()
        {
            return Err(stale_filesystem());
        }
        Ok(Self(Arc::new(Plan {
            trace,
            scope: request.scope,
            cancellation: request.cancellation,
            call_id: request.call.id,
            edit: false,
            steps: self.0.steps.clone(),
            issues: self.0.issues.clone(),
            shell: self.0.shell.clone(),
            snapshot: Some(snapshot),
        })))
    }

    /// Preserve the actual shell arguments for policy evaluation only. No executable steps.
    #[must_use]
    pub fn captured_shell(trace: TraceContext, request: CompileFilesystem) -> Self {
        Self(Arc::new(Plan {
            trace,
            scope: request.scope,
            cancellation: request.cancellation,
            call_id: request.call.id.clone(),
            edit: false,
            steps: Arc::from([]),
            issues: Arc::from([]),
            shell: Some(Arc::new(request.call)),
            snapshot: None,
        }))
    }

    /// The original route cannot be changed after compilation.
    #[must_use]
    pub fn is_edit(&self) -> bool {
        self.0.edit
    }

    /// Virtual tool name for policy and event correlation.
    #[must_use]
    pub fn name(&self) -> &'static str {
        if self.is_edit() { "edit" } else { "files" }
    }

    /// Original shell request for authorization of a captured stream.
    #[must_use]
    pub fn shell(&self) -> Option<&ToolCall> {
        self.0.shell.as_deref()
    }

    /// Policy only needs the origin and whether this is a continuation.
    #[must_use]
    pub fn is_resume(&self) -> bool {
        self.0.snapshot.is_some()
    }

    /// Read-only view of the compiled instructions.
    #[must_use]
    pub fn steps(&self) -> &[FilesystemStep] {
        &self.0.steps
    }

    /// Per-operation validation issue that prevents access to that step.
    #[must_use]
    pub fn issue(&self, index: usize) -> Option<&'static str> {
        self.0.issues.get(index).copied().flatten()
    }

    /// Original call for correlation only.
    #[must_use]
    pub fn call_id(&self) -> &ToolCallId {
        &self.0.call_id
    }

    /// Original run constraints.
    #[must_use]
    pub fn scope(&self) -> &FilesystemScope {
        &self.0.scope
    }

    /// Shared run cancellation.
    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken {
        &self.0.cancellation
    }

    /// Bind to a fully identified run, session and step.
    #[must_use]
    pub fn matches_trace(&self, trace: &TraceContext) -> bool {
        trace.run_id.is_some()
            && trace.session_id.is_some()
            && trace.step_index.is_some()
            && self.0.trace == *trace
    }

    /// Derive policy requirements from the instructions themselves, without a parallel path list.
    #[must_use]
    pub fn access(&self, index: usize) -> Option<FilesystemAccess<'_>> {
        if self.issue(index).is_some() {
            return None;
        }
        let op = &self.steps().get(index)?.op;
        if self.is_edit() != matches!(op, FilesystemOp::Replace(_)) {
            return None;
        }
        let (path, derived) = match op {
            FilesystemOp::Replace(edit) => (&edit.path, false),
            FilesystemOp::List { path, .. }
            | FilesystemOp::Search { path, .. }
            | FilesystemOp::Read { path, .. } => (path, false),
            FilesystemOp::Context { search, .. } => {
                let FilesystemOp::Search { path, .. } = &self.steps().get(*search)?.op else {
                    return None;
                };
                if *search >= index {
                    return None;
                }
                (path, true)
            }
            FilesystemOp::WorkspaceAdd { .. } => return None,
        };
        Some(FilesystemAccess {
            workspace: &self.steps()[index].workspace,
            path,
            derived,
        })
    }

    #[must_use]
    /// Returns the single workspace-add request, if this is one.
    pub fn workspace_add(&self) -> Option<(&str, &str, Option<&str>)> {
        (self.steps().len() == 1).then(|| match &self.steps()[0].op {
            FilesystemOp::WorkspaceAdd {
                id,
                path,
                description,
            } => Some((id.as_str(), path.as_str(), description.as_deref())),
            _ => None,
        })?
    }

    pub(super) fn same_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn snapshot(&self) -> Option<&FilesystemSnapshot> {
        self.0.snapshot.as_deref()
    }
}

/// Conservative key for *denials* and edit collisions on potentially case-insensitive
/// volumes. Never use this comparison to authorize a path or to open a file.
#[must_use]
pub fn filesystem_path_key(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use unicode_normalization::UnicodeNormalization;
        let key = path
            .to_string_lossy()
            .nfc()
            .flat_map(char::to_uppercase)
            .collect::<String>();
        #[cfg(windows)]
        let key = key.replace('/', "\\");
        std::borrow::Cow::Owned(PathBuf::from(key))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    std::borrow::Cow::Borrowed(path)
}

/// Whether this build provides a confined filesystem backend.
pub const FILESYSTEM_SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));

/// Whether the profile permits workspace reads on this platform.
#[must_use]
pub fn filesystem_enabled(filter: &ToolFilter) -> bool {
    FILESYSTEM_SUPPORTED && filter.allows("files")
}

/// Edits require the read route that supplies the version.
#[must_use]
pub fn edit_enabled(filter: &ToolFilter) -> bool {
    filesystem_enabled(filter) && filter.allows("edit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tightening_preserves_filesystem_and_edit_denials() {
        let profile = ToolFilter::Allow(vec!["files".into(), "edit".into()]);
        let deny_edit = ToolFilter::Deny(vec!["edit".into()]);
        for restricted in [profile.tighten(&deny_edit), deny_edit.tighten(&profile)] {
            assert_eq!(filesystem_enabled(&restricted), FILESYSTEM_SUPPORTED);
            assert!(!edit_enabled(&restricted));
        }
        let deny_files = ToolFilter::Deny(vec!["files".into()]);
        for restricted in [profile.tighten(&deny_files), deny_files.tighten(&profile)] {
            assert!(!filesystem_enabled(&restricted));
            assert!(!edit_enabled(&restricted));
        }
    }
}
