//! Workspace roots, scopes, and validated filesystem operation descriptors.

use std::path::PathBuf;
use std::sync::Arc;

use crate::{PolicyMode, ToolFilter};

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
