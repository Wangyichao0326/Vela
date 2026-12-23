//! Execute a read-only plan or resume a bounded page from a verified snapshot.

mod list;
mod render;
mod scan;
mod search;
#[cfg(test)]
mod tests;
mod walk;

use std::sync::Arc;

use vela_protocol::contracts::filesystem::{
    FilesystemLease, FilesystemOp, FilesystemPage, FilesystemSnapshot, RESUME_FOOTER,
    stale_filesystem,
};
use vela_protocol::{CancellationToken, ModelFacingError, ToolOutcome};

use super::access::{Access, Fault, Result};
use super::blocking::run_read_blocking;
use crate::config::ToolLimits;
use crate::registry::ModeAToolContext;
use render::{DIAGNOSTIC_BYTES, Section, render};
use scan::Execution;
use vela_protocol::FilesystemStatus as Status;

const MAX_CAPTURE_BYTES: usize = 512 * 1024;

enum ReadHint {
    NextLine(usize),
    FirstLineTooLong { line: usize, bytes: usize },
}

pub(super) async fn execute(
    ctx: &ModeAToolContext,
    lease: Arc<FilesystemLease>,
    page: Arc<FilesystemPage>,
) -> ToolOutcome {
    let limits = ctx.limits;
    run_read_blocking(ctx, "files", move |cancel| {
        match run_page(&lease, limits, cancel, &page) {
            Ok(outcome) => outcome,
            Err(Fault::Cancelled) => {
                ModelFacingError::tool_cancelled("filesystem cancelled").into()
            }
            Err(_) => stale_filesystem().into(),
        }
    })
    .await
}

fn run_page(
    lease: &FilesystemLease,
    limits: ToolLimits,
    cancel: CancellationToken,
    page: &FilesystemPage,
) -> Result<ToolOutcome> {
    let steps = lease.plan.steps();
    let cap = limits
        .read_max_bytes
        .min(limits.search_max_bytes)
        .min(limits.list_dir_max_bytes)
        .min(32 * 1024)
        .min(page.limit);
    let required = if lease.plan.is_resume() {
        RESUME_FOOTER + 48
    } else {
        RESUME_FOOTER + (DIAGNOSTIC_BYTES + 4) * steps.len().max(1)
    };
    if cap < required {
        return Ok(
            ModelFacingError::tool_exec_failed("output_limit: split filesystem", true).into(),
        );
    }
    let fs = Access::new(lease, cancel, page.version_salt)?;
    if let Some(snapshot) = lease.snapshot() {
        if lease.plan.shell().is_none() {
            fs.verify_snapshot(&snapshot.versions)?;
        }
        fs.check()?;
        return render::resume(snapshot, page, cap, lease.plan.shell().is_some());
    }
    if steps.is_empty() || lease.plan.shell().is_some() {
        return Err(Fault::Stale);
    }
    let mut exec = Execution::new(fs, limits, steps.len());
    let room = MAX_CAPTURE_BYTES / steps.len();
    let mut sections: Vec<_> = steps.iter().map(|_| Section::new(room)).collect();
    for (index, step) in steps.iter().enumerate() {
        exec.fs.check()?;
        if let Some(issue) = lease.plan.issue(index) {
            sections[index].status = Some(Status::Unavailable);
            sections[index].issue = Some(issue);
            continue;
        }
        match &step.op {
            FilesystemOp::Search { path, options } => {
                if sections[index].status.is_none() {
                    exec.search(
                        lease,
                        (&step.workspace, path),
                        options.include_ignored,
                        &mut sections,
                    )?;
                }
            }
            FilesystemOp::Context { search, .. } if !exec.has_results(*search) => {
                sections[index].status = Some(Status::Skipped);
            }
            op => {
                let section = &mut sections[index];
                let result = exec.step(index, op, section);
                section.finish(result)?;
            }
        }
    }
    let (outcome, tail, snapshot_sections) = render(steps, sections, cap)?;
    exec.fs.check()?;
    if !tail.is_empty() {
        page.remainder
            .set(FilesystemSnapshot {
                text: tail.into(),
                offset: 0,
                sections: snapshot_sections.into(),
                versions: Arc::new(exec.fs.into_versions()),
            })
            .map_err(|_| Fault::Stale)?;
    }
    Ok(outcome)
}
