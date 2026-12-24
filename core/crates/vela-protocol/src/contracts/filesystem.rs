//! In-process filesystem preflight. No plan or authorization is a model argument.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    CancellationToken, Command, ModelFacingError, PolicyMode, SystemError, ToolCall, ToolCallId,
    ToolFilter, TraceContext,
};

mod stamp;
pub use stamp::FileStamp;

/// A named workspace root available to the current run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    /// Stable identifier used in `files` operations.
    pub id: String,
    /// Canonical directory path.
    pub path: PathBuf,
    /// Optional model-facing description.
    pub description: Option<String>,
}

/// Immutable workspace roots captured by a run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceRoots {
    /// Identifier used when an operation omits `workspace`.
    pub default_id: String,
    /// Ordered roots available to the run.
    pub roots: Arc<[WorkspaceRoot]>,
}

impl WorkspaceRoots {
    #[must_use]
    /// Creates the default single-root set.
    pub fn single(path: PathBuf) -> Self {
        Self {
            default_id: "workspace".to_owned(),
            roots: Arc::from([WorkspaceRoot {
                id: "workspace".to_owned(),
                path,
                description: None,
            }]),
        }
    }

    #[must_use]
    /// Finds a root by identifier.
    pub fn get(&self, id: &str) -> Option<&WorkspaceRoot> {
        self.roots.iter().find(|root| root.id == id)
    }

    #[must_use]
    /// Returns the default root.
    pub fn default_root(&self) -> Option<&WorkspaceRoot> {
        self.get(&self.default_id)
    }

    /// Returns a copy with one additional root. Callers must validate the path first.
    ///
    /// # Errors
    /// Rejects a duplicate id or a path that overlaps an existing root.
    pub fn with_added(&self, root: WorkspaceRoot) -> Result<Self, &'static str> {
        if self.get(&root.id).is_some() {
            return Err("workspace id already exists");
        }
        if self.roots.iter().any(|existing| {
            existing.path.starts_with(&root.path) || root.path.starts_with(&existing.path)
        }) {
            return Err("workspace roots overlap");
        }
        let mut roots = self.roots.to_vec();
        roots.push(root);
        Ok(Self {
            default_id: self.default_id.clone(),
            roots: roots.into(),
        })
    }
}

/// The run snapshot comes from Orchestrator, never from the submitted JSON.
#[derive(Clone, PartialEq, Eq)]
pub struct FilesystemScope {
    /// Canonical working directory of this run.
    pub working_directory: PathBuf,
    /// Named roots available to this run.
    pub workspace_roots: WorkspaceRoots,
    /// Active profile, including any sub-agent restrictions.
    pub filter: ToolFilter,
    /// Effective mode for this step.
    pub mode: PolicyMode,
    /// Minimum policy revision required by the profile.
    pub expected_revision: u64,
}

/// Closed instructions. A plan contains only reads or only replacements. A match reference contains a resolved earlier index.
pub enum FilesystemOp {
    /// A validated file change.
    Replace(Replacement),
    /// List a directory.
    List {
        /// Declared file or directory.
        path: String,
        /// Traversal settings.
        options: ListOptions,
    },
    /// Search text or list files.
    Search {
        /// Declared file or directory.
        path: String,
        /// Matching and rendering.
        options: SearchOptions,
    },
    /// Read normalized inclusive ranges or trailing lines.
    Read {
        /// Declared file or directory.
        path: String,
        /// Normalized one-based line ranges.
        ranges: Vec<[usize; 2]>,
        /// Optional trailing line count from EOF (mutually exclusive with ranges).
        tail_lines: Option<usize>,
        /// Local line cap.
        max_lines: usize,
        /// Local byte cap.
        max_bytes: usize,
    },
    /// Read context from search hits. Each actual file still requires authorization.
    Context {
        /// Earlier search index.
        search: usize,
        /// Number of context lines on either side.
        context: u8,
    },
    /// Add a named workspace root after Policy approval.
    WorkspaceAdd {
        /// New root identifier.
        id: String,
        /// Absolute or default-root-relative directory path.
        path: String,
        /// Optional description retained in run state.
        description: Option<String>,
    },
}

/// Rendering of a file search.
#[derive(serde::Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutput {
    /// Matching lines.
    Matches,
    /// File names.
    Files,
    /// Counts by file and a total.
    Count,
}

/// Validated search parameters.
#[allow(clippy::struct_excessive_bools)]
pub struct SearchOptions {
    /// File listing when absent.
    pub query: Option<String>,
    /// Working-directory-relative, root-relative or basename glob.
    pub glob: Option<String>,
    /// Interpret the query as a regular expression.
    pub regex: bool,
    /// Effective case after applying smart case.
    pub case_sensitive: bool,
    /// Match across lines.
    pub multiline: bool,
    /// Include ignored entries if allowed by policy.
    pub include_ignored: bool,
    /// Output format.
    pub output: SearchOutput,
    /// Maximum displayed hits or files.
    pub max_matches: usize,
    /// Leading context lines.
    pub context_before: usize,
    /// Trailing context lines.
    pub context_after: usize,
}

/// Traversal controls.
pub struct ListOptions {
    /// Relative depth.
    pub max_depth: usize,
    /// Include ignored entries if allowed by policy.
    pub include_ignored: bool,
    /// Count descendants of collapsed directories.
    pub subtree_counts: bool,
}

/// A file change.
pub struct Replacement {
    /// Relative filename.
    pub path: String,
    /// Tag emitted by files, absent for exclusive creation.
    pub version: Option<String>,
    /// Validated operation.
    pub change: Change,
}

/// Mutually exclusive edit modes.
pub enum Change {
    /// Create or replace the complete body.
    Content(String),
    /// Ordered operations on the intermediate body.
    Sequence(Vec<EditOp>),
    /// Exact match against original coordinates.
    Anchor {
        /// One-based line.
        line: usize,
        /// One-based Unicode scalar.
        column: usize,
        /// Literal match.
        old_text: String,
        /// Replacement text.
        new_text: String,
    },
}

/// A single sequential edit.
pub enum EditOp {
    /// Literal snippet.
    Patch(PatchRequest),
    /// Whole lines.
    Range {
        /// Inclusive first line.
        start: usize,
        /// Inclusive last line.
        end: usize,
        /// Replacement text.
        text: String,
    },
}

/// Literal matching options.
pub struct PatchRequest {
    /// Nonempty original snippet.
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
    /// Select one match by one-based index.
    pub occurrence: Option<usize>,
    /// Ignore trailing spaces and CRLF differences.
    pub ignore_trailing_whitespace: bool,
}

/// A label and its compiled operation in source order.
pub struct FilesystemStep {
    /// Unique within this plan.
    pub id: String,
    /// Workspace root identifier used by this operation.
    pub workspace: String,
    /// Validated operation.
    pub op: FilesystemOp,
}

/// The declared target of an filesystem or edit step. A derived target covers only its search root.
pub struct FilesystemAccess<'a> {
    /// Workspace root identifier.
    pub workspace: &'a str,
    /// Declared path, or the producing search root for derived reads.
    pub path: &'a str,
    /// True if the final target is still unknown.
    pub derived: bool,
}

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
        if !Arc::ptr_eq(&self.plan.0, &plan.0)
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
        self.plan.0.snapshot.as_deref()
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
    pub versions: Arc<std::collections::BTreeMap<PathBuf, FileStamp>>,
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
    pub remainder: std::sync::OnceLock<FilesystemSnapshot>,
}

/// Bytes reserved for the harness-generated continuation footer.
pub const RESUME_FOOTER: usize = 120;

/// Execute an authorized plan instead of the preflight-only admission probe.
pub struct ExecuteFilesystem(pub AdmitFilesystem, pub Arc<FilesystemPage>);

impl Command for ExecuteFilesystem {
    type Reply = Result<crate::ToolResult, SystemError>;
}

/// No authoritative report survived. Never infer a failed rename from a missing reply.
pub const EDIT_UNKNOWN: &str =
    "edit_interrupted: all ops unknown. Inspect files before proceeding. Do not replay";

/// Fixed trailer of the compact per-operation commit report persisted in Tier 1 errors.
pub const EDIT_REPORT_TRAILER: &str =
    " C=committed N=uncommitted U=unknown. Inspect first. Do not replay";

/// Fixed, non-disclosing failure for lost authorization context.
///
/// The cause stays hidden, the recovery does not: nothing was applied, so the same call
/// is safe to repeat once. Saying so keeps one stale call from retiring the tool — an
/// opaque failure is what teaches a model to route around `files` for the rest of a run.
#[must_use]
pub fn stale_filesystem() -> ModelFacingError {
    ModelFacingError::tool_exec_failed(
        "stale_filesystem: the authorization for this call went stale before it ran, so nothing \
         was changed. Retry the same call once; if it fails again, stop retrying and continue \
         with another tool.",
        true,
    )
}

/// Internal Orchestrator request for a current run. No model-facing registration.
pub struct PreflightFilesystem(pub ToolCall);

/// Wake Policy to withdraw prompts for cancelled filesystem tokens.
pub struct FilesystemCancelled;

/// Tool compiler input.
pub struct CompileFilesystem {
    /// Untrusted model call.
    pub call: ToolCall,
    /// Trusted run snapshot.
    pub scope: FilesystemScope,
    /// Run cancellation.
    pub cancellation: CancellationToken,
}

/// Policy evaluates the same allocation retained by Orchestrator.
pub struct AuthorizeFilesystem(pub FilesystemPlan);

/// Tool checks the retained plan against the move-only permit.
pub struct AdmitFilesystem {
    /// Original compiler output.
    pub plan: FilesystemPlan,
    /// Returned by Policy.
    pub permit: FilesystemPermit,
    /// Current snapshot from Orchestrator.
    pub scope: FilesystemScope,
}

/// Tier 1 failures remain separate from infrastructure errors.
pub type FilesystemReply<T> = Result<Result<T, ModelFacingError>, SystemError>;

impl Command for CompileFilesystem {
    type Reply = FilesystemReply<FilesystemPlan>;
}
impl Command for AuthorizeFilesystem {
    type Reply = FilesystemReply<FilesystemPermit>;
}
impl Command for AdmitFilesystem {
    type Reply = FilesystemReply<u64>;
}
impl Command for PreflightFilesystem {
    type Reply = FilesystemReply<u64>;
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
