//! In-process filesystem preflight. No plan or authorization is a model argument.

use std::sync::Arc;

use crate::{CancellationToken, Command, ModelFacingError, SystemError, ToolCall};

mod lease;
mod ops;
mod plan;
mod stamp;

pub use lease::{
    FilesystemLease, FilesystemPage, FilesystemPermit, FilesystemResources, FilesystemSnapshot,
    SnapshotSection,
};
pub use ops::{
    Change, EditOp, FilesystemAccess, FilesystemOp, FilesystemScope, FilesystemStep, ListOptions,
    PatchRequest, Replacement, SearchOptions, SearchOutput, WorkspaceRoot, WorkspaceRoots,
};
pub use plan::{
    FILESYSTEM_SUPPORTED, FilesystemPlan, edit_enabled, filesystem_enabled, filesystem_path_key,
};
pub use stamp::FileStamp;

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
