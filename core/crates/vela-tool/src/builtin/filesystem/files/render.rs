//! Reserve space for every diagnostic before spending bytes on file text.

use super::{MAX_CAPTURE_BYTES, ReadHint};
use crate::builtin::filesystem::access::{Fault, Result};
use std::fmt::Write as _;
use vela_protocol::contracts::filesystem::{
    FilesystemOp, FilesystemPage, FilesystemSnapshot, FilesystemStep, RESUME_FOOTER, SearchOutput,
    SnapshotSection,
};
use vela_protocol::{
    FilesystemReport, FilesystemResult, FilesystemStats, FilesystemStatus as Status,
};
use vela_protocol::{ModelFacingError, ToolOutcome};

pub(super) const DIAGNOSTIC_BYTES: usize = 160;

fn status_text(status: Status, output: &Section) -> &'static str {
    match status {
        Status::Ok => "ok",
        Status::Skipped => "skipped dependency_failed: retry the search first",
        // When both limits apply, reserve diagnostic space for the capture hint.
        Status::Incomplete if output.truncated => "incomplete scan_limit",
        Status::Incomplete => "incomplete scan_limit: narrow scope or ranges",
        Status::NonText => "failed non_text: select a UTF-8 text file",
        Status::Unavailable => match output.fault {
            Some(Fault::Missing) => "failed missing: check the path or list its parent",
            Some(Fault::Filtered) => {
                "failed filtered: choose a visible path with a supported file type"
            }
            _ => "failed unavailable: check permissions or retry later",
        },
    }
}

#[derive(Default)]
pub(super) struct Section {
    pub lines: usize,
    pub files: usize,
    pub hits: usize,
    pub entries: usize,
    pub status: Option<Status>,
    fault: Option<Fault>,
    pub issue: Option<&'static str>,
    body: String,
    room: usize,
    pub truncated: bool,
    pub read_hint: Option<ReadHint>,
}

impl Section {
    pub fn new(room: usize) -> Self {
        Self {
            room,
            ..Self::default()
        }
    }

    pub fn finish(&mut self, result: Result<()>) -> Result<()> {
        self.fault = result.as_ref().err().copied();
        self.status = Some(match result {
            Ok(()) => Status::Ok,
            Err(Fault::Limit) => Status::Incomplete,
            Err(err @ (Fault::Stale | Fault::Cancelled)) => return Err(err),
            Err(error) => {
                self.body.clear();
                self.truncated = false;
                if error == Fault::Binary {
                    Status::NonText
                } else {
                    Status::Unavailable
                }
            }
        });
        Ok(())
    }

    // The count remains useful when per-file rows exhaust the capture budget.
    pub fn total(&mut self, count: usize) {
        let total = format!("total: {count}\n");
        if self.truncated || self.room < total.len() {
            self.truncated = true;
            self.body.truncate(
                self.body
                    .floor_char_boundary(self.body.len().saturating_sub(total.len() + 4)),
            );
            self.body.push_str("…\n");
        }
        self.body.push_str(&total);
    }

    pub fn cap(&mut self, bytes: usize) {
        self.room = self.room.min(bytes);
    }

    // Return the full byte cost even when the version header or the line was clipped.
    pub fn line(&mut self, prefix: &str, text: &str) -> usize {
        let bytes = prefix.len() + text.len() + 1;
        if self.truncated {
            return bytes;
        }
        if bytes <= self.room {
            self.body.push_str(prefix);
            self.body.push_str(text);
            self.body.push('\n');
            self.room -= bytes;
        } else {
            self.truncated = true;
            if let Some(room) = self.room.checked_sub(prefix.len() + "…\n".len()) {
                self.body.push_str(prefix);
                self.body
                    .push_str(&text[..text.floor_char_boundary(room.min(text.len()))]);
                self.body.push_str("…\n");
            }
        }
        bytes
    }
}

// Redistribute unused shares of short/failed sections before splitting long ones.
fn fair_share(sections: &[Section], mut available: usize) -> usize {
    let mut sizes: Vec<_> = sections.iter().map(|s| s.body.len()).collect();
    sizes.sort_unstable();
    for (index, size) in sizes.into_iter().enumerate() {
        let share = available / (sections.len() - index);
        if size >= share {
            return share;
        }
        available -= size;
    }
    usize::MAX
}

fn cut_body(text: &str, max_bytes: usize) -> usize {
    if text.len() <= max_bytes {
        return text.len();
    }
    let end = text.floor_char_boundary(max_bytes);
    if let Some(nl) = text[..end].rfind('\n')
        && nl >= max_bytes / 2
    {
        return nl + 1;
    }
    end
}

struct RenderCtx<'a> {
    room: usize,
    any_more: bool,
    content: &'a mut String,
    tail: &'a mut String,
    snapshot_sections: &'a mut Vec<SnapshotSection>,
}

impl RenderCtx<'_> {
    fn capture_limit(&mut self, output: &Section, op: &FilesystemOp) {
        let text = &mut *self.content;
        let is_read = matches!(op, FilesystemOp::Read { .. });
        text.push_str(" capture_limit");
        match output.read_hint {
            Some(ReadHint::NextLine(next)) if output.status == Some(Status::Incomplete) => {
                let _ = write!(text, " start_line={next}");
            }
            Some(ReadHint::NextLine(next)) => {
                let _ = write!(text, " continue read with start_line={next}");
                if !self.any_more {
                    text.push_str(". Do not use resume for this limit");
                }
            }
            Some(ReadHint::FirstLineTooLong { line, bytes }) if is_read => {
                let _ = write!(text, " line {line}");
                if bytes > MAX_CAPTURE_BYTES {
                    let kib = MAX_CAPTURE_BYTES / 1024;
                    let _ = write!(text, " exceeds the {kib} KiB limit");
                } else {
                    let _ = write!(text, ": retry alone, max_bytes={bytes}");
                }
            }
            _ => text.push_str(": narrow scope"),
        }
    }
}

fn render_step(
    index: usize,
    step: &FilesystemStep,
    output: &Section,
    ctx: &mut RenderCtx<'_>,
) -> Result<(Status, bool)> {
    let status = output.status.ok_or(Fault::Stale)?;
    let end = cut_body(&output.body, ctx.room);
    let more = end < output.body.len();
    let rem = output.body.len() - end;
    let start = ctx.content.len();
    let _ = write!(ctx.content, "[ops[{index}] {}] ", step.id);
    if let Some(issue) = output.issue {
        let _ = write!(ctx.content, "failed {issue}");
    } else {
        ctx.content.push_str(status_text(status, output));
    }
    // Keep the body parseable as paths or lines, even when there are no results.
    if status == Status::Ok
        && output.files == 0
        && !output.truncated
        && let FilesystemOp::Search { options, .. } = &step.op
    {
        ctx.content.push_str(match options.output {
            SearchOutput::Files if options.query.is_some() => " (0 files with matching content)",
            SearchOutput::Files => " (0 files)",
            SearchOutput::Matches => " (0 matches)",
            SearchOutput::Count => "", // The body already shows the total.
        });
    }
    if more {
        let _ = write!(ctx.content, " truncated ({end}/{} B)", output.body.len());
    }
    if output.truncated {
        ctx.capture_limit(output, &step.op);
    }
    ctx.content.push('\n');
    let trailer = if more {
        let prefix = if output.body[..end].is_empty() || output.body[..end].ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{prefix}… [{rem} B in resume]\n")
    } else {
        String::new()
    };
    if ctx.content.len() - start + trailer.len() > DIAGNOSTIC_BYTES {
        return Err(Fault::Limit);
    }
    ctx.content.push_str(&output.body[..end]);
    if more {
        ctx.content.push_str(&trailer);
        let sec_start = ctx.tail.len();
        let _ = writeln!(ctx.tail, "[ops[{index}] {}] continued ({rem} B)", step.id);
        ctx.tail.push_str(&output.body[end..]);
        if !ctx.tail.ends_with('\n') {
            ctx.tail.push('\n');
        }
        ctx.snapshot_sections.push(SnapshotSection {
            id: step.id.clone(),
            start: sec_start,
            end: ctx.tail.len(),
        });
    }
    Ok((status, more))
}

pub(super) fn render(
    steps: &[FilesystemStep],
    sections: Vec<Section>,
    cap: usize,
) -> Result<(ToolOutcome, String, Vec<SnapshotSection>)> {
    let mut content = String::new();
    let mut tail = String::new();
    let mut snapshot_sections = Vec::new();
    let mut statuses = Vec::new();
    let mut any_completed = false;
    let room = fair_share(
        &sections,
        cap - RESUME_FOOTER - DIAGNOSTIC_BYTES * steps.len(),
    );
    let mut ctx = RenderCtx {
        room,
        any_more: sections.iter().any(|output| output.body.len() > room),
        content: &mut content,
        tail: &mut tail,
        snapshot_sections: &mut snapshot_sections,
    };
    for (index, (step, output)) in steps.iter().zip(sections).enumerate() {
        let (status, more) = render_step(index, step, &output, &mut ctx)?;
        any_completed |= matches!(status, Status::Ok | Status::Incomplete);
        statuses.push(output.receipt(&step.op, status, more)?);
    }
    let report = FilesystemReport::Operations { ops: statuses };
    let outcome = if any_completed {
        ToolOutcome::Success {
            content,
            metadata: None,
            report: None,
        }
    } else {
        ModelFacingError::tool_exec_failed(content, true).into()
    };
    Ok((outcome.with_report(report), tail, snapshot_sections))
}

impl Section {
    fn receipt(
        &self,
        op: &FilesystemOp,
        status: Status,
        continued: bool,
    ) -> Result<FilesystemResult> {
        let (path, counts) = match op {
            FilesystemOp::Read { path, .. } => (
                Some(path.clone()),
                FilesystemStats::Read { lines: self.lines },
            ),
            FilesystemOp::List { path, .. } => (
                Some(path.clone()),
                FilesystemStats::List {
                    entries: self.entries,
                },
            ),
            FilesystemOp::Search { path, options } => (
                Some(path.clone()),
                FilesystemStats::Search {
                    files: self.files,
                    hits: options.query.as_ref().map(|_| self.hits),
                    preview: None,
                },
            ),
            FilesystemOp::Context { search, .. } => (
                None,
                FilesystemStats::Context {
                    search: *search,
                    lines: self.lines,
                },
            ),
            FilesystemOp::Replace(_) | FilesystemOp::WorkspaceAdd { .. } => {
                return Err(Fault::Stale);
            }
        };
        Ok(FilesystemResult {
            path,
            stats: counts,
            status,
            continued,
            capture_limit: self.truncated,
            next_start_line: match self.read_hint {
                Some(ReadHint::NextLine(n)) => Some(n),
                _ => None,
            },
        })
    }
}

pub(super) fn resume(
    snapshot: &FilesystemSnapshot,
    page: &FilesystemPage,
    cap: usize,
    shell: bool,
) -> Result<ToolOutcome> {
    let remaining = snapshot.text.get(snapshot.offset..).ok_or(Fault::Stale)?;
    let source = if shell { "shell capture" } else { "files" };
    let mut content = format!("[{source} continued at byte {}]\n", snapshot.offset);
    let pending = snapshot.active_sections();
    if pending.len() > 1 {
        let summary: Vec<_> = pending
            .iter()
            .take(6)
            .map(|(id, bytes)| format!("{id} ({bytes} B)"))
            .collect();
        let extra = if pending.len() > 6 {
            format!(", +{} more", pending.len() - 6)
        } else {
            String::new()
        };
        let hint = format!(
            "[pending ops: {}{extra}; pass {{\"resume\":\"<handle>\",\"op\":\"<id>\"}} to jump]\n",
            summary.join(", ")
        );
        if content.len() + hint.len() + RESUME_FOOTER + 64 <= cap {
            content.push_str(&hint);
        }
    }
    let room = cap.checked_sub(content.len()).ok_or(Fault::Limit)?;
    let more = remaining.len() > room;
    if more {
        let target = room.checked_sub(RESUME_FOOTER).ok_or(Fault::Limit)?;
        let end = cut_body(remaining, target);
        if end == 0 {
            return Err(Fault::Limit);
        }
        content.push_str(&remaining[..end]);
        let mut next = snapshot.clone();
        next.offset += end;
        page.remainder.set(next).map_err(|_| Fault::Stale)?;
    } else {
        content.push_str(remaining);
    }
    Ok(ToolOutcome::Success {
        report: Some(
            FilesystemReport::Resume {
                shell,
                bytes: page
                    .remainder
                    .get()
                    .map_or(remaining.len(), |next| next.offset - snapshot.offset),
                truncated: more,
            }
            .into(),
        ),
        content,
        metadata: None,
    })
}
