//! Share a scan across queries for the same root. Match sets live for one call.

use super::ReadHint;
use super::render::Section;
use super::search::{Hits, Query, Scan};
use super::walk::{Budget, walk};
use crate::builtin::filesystem::access::{Access, Fault, Node, Result};
use crate::builtin::filesystem::limits::{MAX_FILE_BYTES, MAX_SCAN_BYTES};
use crate::config::ToolLimits;
use vela_protocol::contracts::filesystem::{FilesystemLease, FilesystemOp};

fn read_ranges(
    fs: &Access<'_>,
    node: &Node,
    (ranges, tail_lines, mut lines): (&[[usize; 2]], Option<usize>, usize),
    budget: &mut Budget,
    output: &mut Section,
) -> Result<()> {
    let text = fs.text(node, &mut budget.bytes, MAX_FILE_BYTES)?;
    let name = fs.relative(&node.path)?;
    let header_bytes = if fs.editable() {
        output.line(&format!("[version={}] ", fs.version(node, &text)), &name)
    } else {
        output.line("", &name)
    };
    if text.is_empty() {
        output.line(&name, ": empty file");
        return Ok(());
    }
    let tail_range;
    let active_ranges = if let Some(tail) = tail_lines {
        let total = text.lines().count();
        let start = total.saturating_sub(tail) + 1;
        tail_range = [[start, total]];
        &tail_range[..]
    } else {
        ranges
    };
    let mut pending = active_ranges.iter().peekable();
    let mut seen = 0;
    for (i, line) in text.lines().enumerate() {
        if i % 256 == 0 {
            fs.check()?;
        }
        let number = i + 1;
        seen = number;
        while pending.peek().is_some_and(|range| range[1] < number) {
            pending.next();
        }
        let Some(range) = pending.peek() else {
            break;
        };
        if number >= range[0] {
            if lines == 0 || budget.lines == 0 {
                output.truncated = true;
                output.read_hint = (output.lines > 0).then_some(ReadHint::NextLine(number));
                if budget.lines == 0 {
                    return Err(Fault::Limit);
                }
                break;
            }
            // A partial preview still consumes a shared line, but a clipped header does not.
            if !output.truncated {
                budget.lines -= 1;
            }
            let bytes = output.line(&format!("{number}: "), line);
            if output.truncated {
                // Retrying the same starting line with the same budget cannot make progress.
                output.read_hint = Some(if output.lines == 0 {
                    ReadHint::FirstLineTooLong {
                        line: number,
                        bytes: header_bytes + bytes,
                    }
                } else {
                    ReadHint::NextLine(number)
                });
                break;
            }
            lines -= 1;
            output.lines += 1;
        }
    }
    if !output.truncated && active_ranges.last().is_some_and(|r| r[0] > seen) {
        output.line(
            &name,
            &format!(": warning: requested range extends past EOF ({seen} lines)"),
        );
    }
    Ok(())
}

pub(super) struct Execution<'a> {
    pub(super) fs: Access<'a>,
    budget: Budget,
    searches: Vec<Option<Vec<Hits>>>,
}

impl<'a> Execution<'a> {
    pub(super) fn new(fs: Access<'a>, limits: ToolLimits, steps: usize) -> Self {
        Self {
            fs,
            budget: Budget {
                bytes: MAX_SCAN_BYTES,
                entries: 8192,
                hits: limits.search_max_matches.min(8192),
                lines: limits.read_max_lines.min(16384),
                tree: limits.list_dir_max_entries.min(8192),
                subtree: limits.list_dir_subtree_max_entries,
            },
            searches: (0..steps).map(|_| None).collect(),
        }
    }

    pub(super) fn has_results(&self, index: usize) -> bool {
        self.searches[index].is_some()
    }

    // All queries have already passed Policy. Group by exact root and ignore setting,
    // retaining a separate typed hit set and a bounded output section for each declared id.
    pub(super) fn search(
        &mut self,
        lease: &FilesystemLease,
        (workspace, path): (&str, &str),
        include_ignored: bool,
        sections: &mut [Section],
    ) -> Result<()> {
        let mut queries = Vec::new();
        for (index, step) in lease.plan.steps().iter().enumerate() {
            if let FilesystemOp::Search {
                path: root,
                options,
            } = &step.op
                && step.workspace == workspace
                && path == root
                && options.include_ignored == include_ignored
            {
                queries.push(Query::new(index, options, path)?);
            }
        }
        let mut scan = Scan {
            queries,
            output: sections,
        };
        let result = self.scan(&mut scan);
        for query in scan.queries {
            query.finish(&mut scan.output[query.index], result)?;

            if matches!(scan.output[query.index].status, Some(super::Status::Ok)) {
                self.searches[query.index] = Some(query.hits);
            }
        }
        Ok(())
    }

    fn scan(&mut self, scan: &mut Scan<'_>) -> Result<()> {
        let target = self.fs.target(scan.queries[0].index)?;
        for query in &scan.queries[1..] {
            self.fs.target(query.index)?.verify(&target.stamp)?;
        }
        walk(&self.fs, &target, &mut self.budget, scan)?;
        target.verify(&target.stamp)
    }

    pub(super) fn step(
        &mut self,
        index: usize,
        op: &FilesystemOp,
        output: &mut Section,
    ) -> Result<()> {
        let target = self.fs.target(index)?;
        match op {
            FilesystemOp::Replace(_) | FilesystemOp::WorkspaceAdd { .. } => {
                return Err(Fault::Stale);
            }
            FilesystemOp::Read {
                ranges,
                tail_lines,
                max_lines,
                max_bytes,
                ..
            } => {
                output.cap(*max_bytes);
                read_ranges(
                    &self.fs,
                    &target,
                    (ranges, *tail_lines, *max_lines),
                    &mut self.budget,
                    output,
                )?;
            }
            FilesystemOp::List { options, .. } if target.meta.is_dir() => {
                super::list::list(&self.fs, &target, options, &mut self.budget, output)?;
            }
            FilesystemOp::List { .. } => return Err(Fault::Filtered),
            FilesystemOp::Search { .. } => return Err(Fault::Unavailable),
            FilesystemOp::Context { search, context } => {
                let context = usize::from(*context);
                for hit in self.searches[*search].as_ref().ok_or(Fault::Stale)? {
                    let node = if hit.path == target.path {
                        &target
                    } else {
                        &self.fs.pin(&target, &hit.path).map_err(|_| Fault::Stale)?
                    };
                    node.verify(&hit.version)?;
                    let ranges: Vec<_> = hit
                        .lines
                        .iter()
                        .map(|[first, last]| [first.saturating_sub(context).max(1), last + context])
                        .collect();
                    read_ranges(
                        &self.fs,
                        node,
                        (&ranges, None, usize::MAX),
                        &mut self.budget,
                        output,
                    )?;
                    if output.truncated {
                        break;
                    }
                }
            }
        }
        target.verify(&target.stamp)
    }
}
