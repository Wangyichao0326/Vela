//! Pure batch preflight, sibling staging, then one rename per distinct file.
//! No rollback across files. Keep the ordered status report within a 128-byte slot.

mod commit;
mod matching;
mod prepare;
#[cfg(test)]
mod tests;
mod text;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vela_protocol::contracts::filesystem::{EDIT_REPORT_TRAILER, FilesystemLease, FilesystemPage};
use vela_protocol::{CancellationToken, ModelErrorCode, ModelFacingError, ToolOutcome};

use super::access::{Access, Fault, Node, Stage};
use super::blocking::run_write_blocking;
use crate::registry::ModeAToolContext;
use commit::commit;
use prepare::prepare;
use vela_protocol::contracts::filesystem::{Change, FilesystemOp};
use vela_protocol::{CommitState, EditKind, EditResult, FileChange, FilesystemReport};

pub(super) async fn execute(
    ctx: &ModeAToolContext,
    lease: Arc<FilesystemLease>,
    page: Arc<FilesystemPage>,
) -> ToolOutcome {
    if page.limit < 128 {
        return ModelFacingError::tool_exec_failed(
            "output_limit: split calls. No changes made",
            true,
        )
        .into();
    }
    run_write_blocking(ctx, "edit", move |cancel, timeout| {
        run(&lease, page.version_salt, cancel, &timeout, page.limit)
    })
    .await
}

struct Prepared<'a> {
    // Drop the temporary file while the directory fd is still valid.
    temp: Option<Stage>,
    parent: Node,
    file: Option<Node>,
    path: std::path::PathBuf,
    change: FileChange,
    report: String,
    body: String,
    // Version the caller sent for an existing file; `None` for a fresh creation.
    sent_version: Option<&'a str>,
    // Version describing the committed bytes, reported back so the next edit can chain.
    new_version: String,
    indices: Vec<usize>,
}

struct Failure(usize, String);

impl From<(usize, &'static str)> for Failure {
    fn from((index, reason): (usize, &'static str)) -> Self {
        Self(index, reason.to_owned())
    }
}
type Result<T> = std::result::Result<T, Failure>;

fn reason(fault: Fault) -> &'static str {
    match fault {
        Fault::Cancelled => "cancelled",
        Fault::Stale => "stale_edit",
        Fault::Limit => "file_limit",
        Fault::Binary => "non_text",
        Fault::Exists => "target_exists: pass the version from files to overwrite, or a new path",
        Fault::Missing => "missing_target: check the path or list its parent",
        Fault::Filtered => "filtered_target: choose an allowed regular file",
        Fault::Unavailable => "unavailable: check permissions or retry later",
    }
}

fn run(
    lease: &FilesystemLease,
    salt: [u8; 16],
    cancel: CancellationToken,
    timeout: &AtomicBool,
    limit: usize,
) -> ToolOutcome {
    let mut states = vec![CommitState::Uncommitted; lease.plan.steps().len()];
    let mut changes = Vec::new();
    let result = Access::new(lease, cancel, salt)
        .map_err(|e| Failure::from((0, reason(e))))
        .and_then(|fs| {
            let mut files = prepare(&fs, lease)?;
            let committed = commit(&fs, &mut files, &mut states);
            let (content, reported) = collect(files, &states, limit);
            changes = reported;
            committed.map(|_| content)
        });
    let failed_at = result.as_ref().err().map(|failure| failure.0);
    let outcome = match result {
        Ok(content) => ToolOutcome::Success {
            content,
            metadata: None,
            report: None,
        },
        Err(Failure(index, reason)) => {
            failure(index, &reason, &states, timeout.load(Ordering::Acquire))
        }
    };
    let ops = lease
        .plan
        .steps()
        .iter()
        .zip(states)
        .filter_map(|(step, status)| {
            let FilesystemOp::Replace(edit) = &step.op else {
                return None;
            };
            let op = match edit.change {
                Change::Content(_) if edit.version.is_none() => EditKind::Create,
                Change::Content(_) => EditKind::Overwrite,
                Change::Sequence(_) => EditKind::Sequence,
                Change::Anchor { .. } => EditKind::Anchor,
            };
            Some(EditResult {
                path: edit.path.clone(),
                op,
                status,
            })
        })
        .collect();
    outcome.with_report(FilesystemReport::Edit {
        ops,
        failed_at,
        files: changes,
    })
}

/// Build the committed content: one report per file plus a bounded diff preview.
fn collect(
    files: Vec<Prepared<'_>>,
    states: &[CommitState],
    limit: usize,
) -> (String, Vec<FileChange>) {
    let mut content = format!(
        "committed all {} {} in {} {}",
        states.len(),
        if states.len() == 1 { "op" } else { "ops" },
        files.len(),
        if files.len() == 1 { "file" } else { "files" }
    );
    let mut room = 64 * 1024;
    let mut preview_bytes = 0;
    let mut clipped = false;
    let mut changes = Vec::new();
    for f in files {
        if states[f.indices[0]] != CommitState::Committed {
            continue;
        }
        let mut change = f.change;
        if let Some(diff) = &change.diff {
            if diff.len() > room {
                change.diff = None;
                change.truncated = true;
            } else {
                room -= diff.len();
            }
        }
        changes.push(change);
        if clipped {
            continue;
        }
        let line = format!("{} [version={}]", f.report, f.new_version);
        let output_limit = limit.saturating_sub(5);
        if content.len() + line.len() > output_limit {
            content.push_str("\n…");
            clipped = true;
            continue;
        }
        content.push_str(&line);
        let last = changes.last();
        append_preview(
            &mut content,
            last.and_then(|file| file.diff.as_deref()),
            last.is_some_and(|file| file.truncated),
            output_limit,
            &mut preview_bytes,
        );
    }
    (content, changes)
}

const PREVIEW_PER_FILE: usize = 2048;
const PREVIEW_TOTAL: usize = 8192;
const DIFF_TRUNCATED: &str = "\n[diff truncated]";
const DIFF_OMITTED: &str = "\n[diff omitted by preview limit]";

/// Append the diff slice allowed by the per-file, total and output limits.
fn append_preview(
    content: &mut String,
    diff: Option<&str>,
    truncated: bool,
    output_limit: usize,
    preview_bytes: &mut usize,
) {
    let Some(diff) = diff else { return };
    let requested = diff
        .len()
        .min(PREVIEW_PER_FILE)
        .min(PREVIEW_TOTAL.saturating_sub(*preview_bytes));
    let available = output_limit.saturating_sub(content.len() + 1);
    let room_for_diff = available.saturating_sub(DIFF_TRUNCATED.len());
    let end = diff.floor_char_boundary(requested.min(room_for_diff));
    let has_more = end < diff.len() || truncated;
    if end > 0 {
        content.push('\n');
        content.push_str(&diff[..end]);
        *preview_bytes += end;
        if has_more && content.len() + DIFF_TRUNCATED.len() <= output_limit {
            content.push_str(DIFF_TRUNCATED);
        }
    } else if has_more && content.len() + DIFF_OMITTED.len() <= output_limit {
        content.push_str(DIFF_OMITTED);
    }
}

fn failure(index: usize, reason: &str, states: &[CommitState], timed_out: bool) -> ToolOutcome {
    let code = match reason {
        "cancelled" if timed_out => ModelErrorCode::ToolTimedOut,
        "cancelled" => ModelErrorCode::ToolCancelled,
        _ => ModelErrorCode::ToolExecFailed,
    };
    let report: String = states
        .iter()
        .map(|state| match state {
            CommitState::Uncommitted => 'N',
            CommitState::Unknown => 'U',
            CommitState::Committed => 'C',
        })
        .collect();
    let changed = states.iter().any(|s| *s != CommitState::Uncommitted);
    let message = if changed {
        format!("ops[{index}] {reason} ops={report}{EDIT_REPORT_TRAILER}")
    } else if reason == "stale_version" {
        // Nothing was committed, so naming the fix is safe: the model only has to look again.
        format!(
            "ops[{index}] stale_version: content changed or tag expired; re-read and retry. All uncommitted"
        )
    } else {
        let detailed =
            format!("ops[{index}] {reason}: all uncommitted. Inspect and rebuild the plan");
        if detailed.len() <= 128 {
            detailed
        } else {
            format!("ops[{index}] {reason}: all uncommitted")
        }
    };
    ModelFacingError::new(
        code,
        message,
        !changed && code != ModelErrorCode::ToolCancelled,
    )
    .into()
}
