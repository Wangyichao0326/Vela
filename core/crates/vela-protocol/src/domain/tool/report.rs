//! Execution facts for filesystem cards, persistence and working state.

use serde::{Deserialize, Serialize};

/// A plan in source order. The index of each operation refers to the original call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilesystemReport {
    /// A named workspace root was added successfully.
    WorkspaceAdded,
    /// Authorization, validation or execution ended without per-operation results.
    Failed,
    /// No commit receipt survived. Never infer that a retry is safe.
    Unknown,
    /// Finalized file operations, including failures and skipped dependencies.
    Operations {
        /// One entry per submitted operation.
        ops: Vec<FilesystemResult>,
    },
    /// One continuation page, without the handle or snapshot.
    Resume {
        /// Whether this is captured shell output.
        shell: bool,
        /// Number of payload bytes returned on this page.
        bytes: usize,
        /// More captured data remains.
        truncated: bool,
    },
    /// Commit receipts in operation order, with one preview per committed file.
    Edit {
        /// Operations may share a target.
        ops: Vec<EditResult>,
        /// Failed operation index, when execution stopped.
        failed_at: Option<usize>,
        /// Only confirmed writes can have a preview.
        files: Vec<FileChange>,
    },
}

/// Filesystem statistics measured before page splitting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FilesystemStats {
    /// Directory traversal.
    List {
        /// Listed entries.
        entries: usize,
    },
    /// Search or file listing.
    Search {
        /// Matched files.
        files: usize,
        /// Matched lines or spans, absent for listings.
        hits: Option<usize>,
        /// Bounded query and glob for in-process cards, derived from the paired call.
        #[serde(skip)]
        preview: Option<String>,
    },
    /// Explicit file ranges.
    Read {
        /// Captured lines.
        lines: usize,
    },
    /// Context around hits.
    Context {
        /// Producing search index.
        search: usize,
        /// Captured lines.
        lines: usize,
    },
}

/// One filesystem result, independent of the model-facing text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FilesystemResult {
    /// Declared relative scope, absent for derived reads.
    pub path: Option<String>,
    /// Operation and observed counts.
    #[serde(flatten)]
    pub stats: FilesystemStats,
    /// Execution disposition.
    pub status: FilesystemStatus,
    /// Output continued onto another page.
    pub continued: bool,
    /// Capture stopped before exhausting the requested range.
    pub capture_limit: bool,
    /// First line to request after hitting a capture limit.
    pub next_start_line: Option<usize>,
}

/// Distinguishes scan limits from actual failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemStatus {
    /// Completed.
    Ok,
    /// Dependency unavailable.
    Skipped,
    /// Scan budget exhausted.
    Incomplete,
    /// Binary or unsupported encoding.
    NonText,
    /// Missing or inaccessible.
    Unavailable,
}

/// A single requested change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EditResult {
    /// Approved relative target.
    pub path: String,
    /// Requested change.
    pub op: EditKind,
    /// Authoritative rename disposition.
    pub status: CommitState,
}

/// Type of a validated edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    /// New file.
    Create,
    /// Complete replacement.
    Overwrite,
    /// Sequence of changes.
    Sequence,
    /// Original coordinates.
    Anchor,
}

/// Rename disposition for one edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitState {
    /// Not renamed.
    Uncommitted,
    /// Completion unconfirmed.
    Unknown,
    /// Rename confirmed.
    Committed,
}

/// A distinct committed file. Counts use the complete change, independent of preview limits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileChange {
    /// Index of the first operation on this file.
    pub first_op: usize,
    /// Size of the final file.
    pub bytes: usize,
    /// Added and removed lines. Absent when the diff computation was skipped.
    pub lines: Option<LineChanges>,
    /// Bounded unified diff, absent if the preview was omitted.
    pub diff: Option<String>,
    /// The preview is incomplete or omitted.
    pub truncated: bool,
}

/// Counts of changed lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineChanges {
    /// Insertions.
    pub added: usize,
    /// Deletions.
    pub removed: usize,
}
