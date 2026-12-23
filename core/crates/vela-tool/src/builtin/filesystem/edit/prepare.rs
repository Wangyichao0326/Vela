//! Validate every target and apply replacements in memory before staging any file.

use std::fmt::Write as _;
use std::ops::Range;

use vela_protocol::contracts::filesystem::{
    Change, EditOp, FilesystemLease, FilesystemOp, Replacement,
};

use super::matching::{Matches, tolerant_matches};
use super::{Failure, Prepared, Result, reason};
use crate::builtin::filesystem::access::Access;
use crate::builtin::filesystem::limits::{MAX_FILE_BYTES, MAX_SCAN_BYTES};
use crate::builtin::filesystem::line_endings::{
    adopt_existing_line_endings, match_text, normalize_replacement, replace_span,
};

pub(super) fn prepare<'a>(
    fs: &Access<'_>,
    lease: &'a FilesystemLease,
) -> Result<Vec<Prepared<'a>>> {
    let mut groups: Vec<Vec<(usize, &Replacement)>> = Vec::new();
    for (index, step) in lease.plan.steps().iter().enumerate() {
        let FilesystemOp::Replace(edit) = &step.op else {
            return Err((index, "invalid_edit").into());
        };
        if let Some(group) = groups.iter_mut().find(|g| g[0].1.path == edit.path) {
            group.push((index, edit));
        } else {
            groups.push(vec![(index, edit)]);
        }
    }
    let mut remaining = MAX_SCAN_BYTES;
    groups
        .into_iter()
        .map(|group| {
            let (first, edit) = group[0];
            let fail = |fault| (first, reason(fault));
            if edit.version.is_none() {
                return create(fs, first, edit);
            }
            let file = fs.target(first).map_err(fail)?;
            // Policy captured a separate identity for each declared target.
            for &(index, _) in &group[1..] {
                fs.target(index)
                    .and_then(|node| node.verify(&file.stamp))
                    .map_err(|e| (index, reason(e)))?;
            }
            if !file.writable() {
                return Err((first, "unavailable").into());
            }
            let original = fs
                .text(&file, &mut remaining, MAX_FILE_BYTES)
                .map_err(fail)?;
            let current_version = fs.version(&file, &original);
            let Some(sent_version) = edit.version.as_deref() else {
                return Err((first, "missing_version").into());
            };
            if current_version != sent_version {
                return Err(Failure::stale_version(
                    first,
                    sent_version,
                    &current_version,
                ));
            }
            let (body, details) = transform(fs, &original, &group)?;
            let parent = fs
                .pin(
                    fs.root_for(first).map_err(|_| (first, "unavailable"))?,
                    file.path.parent().ok_or((first, "unavailable"))?,
                )
                .map_err(fail)?;
            Ok(Prepared {
                temp: None,
                parent,
                report: format!("\nops[{first}] wrote {} bytes{details}", body.len()),
                change: diff(first, &edit.path, &original, &body),
                path: file.path.clone(),
                file: Some(file),
                body,
                version: edit.version.as_deref(),
                indices: group.iter().map(|(i, _)| *i).collect(),
            })
        })
        .collect()
}

fn transform(
    fs: &Access<'_>,
    original: &str,
    group: &[(usize, &Replacement)],
) -> Result<(String, String)> {
    let (first, edit) = group[0];
    let fail = |fault| (first, reason(fault));
    let mut details = String::new();
    let body = match &edit.change {
        Change::Content(body) => {
            details.push_str(" overwrite");
            adopt_existing_line_endings(Some(original.as_bytes()), body.clone())
        }
        Change::Anchor { .. } => {
            for &(i, replacement) in group {
                if let Change::Anchor { line, old_text, .. } = &replacement.change {
                    let end = line + old_text.lines().count().saturating_sub(1);
                    let _ = write!(details, " ops[{i}] lines {line}-{end}");
                }
            }
            trial(original, group)?
        }
        Change::Sequence(parts) => {
            let mut body = original.to_owned();
            for (j, part) in parts.iter().enumerate() {
                fs.check().map_err(fail)?;
                let span = apply(&mut body, part).map_err(|reason| {
                    if parts.len() > 1 {
                        Failure(first, format!("edits[{j}] {reason}"))
                    } else {
                        Failure(first, reason)
                    }
                })?;
                details.push_str(&span);
                if body.len() > MAX_FILE_BYTES {
                    return Err((first, "file_limit").into());
                }
            }
            body
        }
    };
    if body.len() > MAX_FILE_BYTES {
        return Err((first, "file_limit").into());
    }
    Ok((body, details))
}

fn create<'a>(fs: &Access<'_>, first: usize, edit: &'a Replacement) -> Result<Prepared<'a>> {
    let Change::Content(body) = &edit.change else {
        return Err((first, "missing_version").into());
    };
    let path = fs
        .root_for(first)
        .map_err(|_| (first, "unavailable"))?
        .path
        .join(&edit.path);
    let parent = fs
        .creation_base(first, &path)
        .map_err(|e| (first, reason(e)))?;
    Ok(Prepared {
        temp: None,
        parent,
        file: None,
        version: None,
        indices: vec![first],
        body: body.clone(),
        path,
        report: format!("\nops[{first}] created {} bytes", body.len()),
        change: diff(first, &edit.path, "", body),
    })
}

fn span(original: &str, line_number: usize, column: usize, old_text: &str) -> Option<Range<usize>> {
    let start = if line_number == 1 {
        0
    } else {
        original
            .match_indices('\n')
            .nth(line_number.checked_sub(2)?)?
            .0
            + 1
    };
    let rest = &original[start..];
    let line = rest.split_once('\n').map_or(rest, |(s, _)| s);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let offset = line
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(line.len()))
        .nth(column.checked_sub(1)?)?;
    let pos = start + offset;
    let old_text = match_text(original, old_text);
    original[pos..]
        .starts_with(old_text.as_ref())
        .then_some(pos..pos + old_text.len())
}

fn trial(original: &str, group: &[(usize, &Replacement)]) -> Result<String> {
    let mut spans = Vec::new();
    for &(index, edit) in group {
        let Change::Anchor {
            line,
            column,
            old_text,
            new_text,
        } = &edit.change
        else {
            return Err((index, "invalid_anchor").into());
        };
        let range = span(original, *line, *column, old_text).ok_or((index, "anchor_mismatch"))?;
        if spans.iter().any(|(other, _): &(Range<usize>, &str)| {
            range.start < other.end && other.start < range.end
        }) {
            return Err((index, "overlap").into());
        }
        spans.push((range, new_text.as_str()));
    }
    spans.sort_unstable_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut body = original.to_owned();
    for (range, text) in spans {
        replace_span(&mut body, original, range, text);
    }
    Ok(body)
}

fn apply(body: &mut String, part: &EditOp) -> std::result::Result<String, String> {
    match part {
        EditOp::Patch(p) => {
            let matches = if p.ignore_trailing_whitespace {
                tolerant_matches(body, &p.old_text, p.occurrence)
            } else {
                let old_text = match_text(body, &p.old_text);
                Matches::collect(
                    body.match_indices(old_text.as_ref())
                        .map(|(i, t)| i..i + t.len()),
                    p.occurrence,
                )
            };
            let span = matches.resolve(body, p.occurrence)?;
            let start = memchr::memchr_iter(b'\n', &body.as_bytes()[..span.start]).count() + 1;
            let end = start + body[span.clone()].lines().count().saturating_sub(1);
            let text = normalize_replacement(body, &p.new_text).into_owned();
            body.replace_range(span, &text);
            Ok(format!(" lines {start}-{end}"))
        }
        EditOp::Range { start, end, text } => {
            let mut offset = 0;
            let mut lines = body.split_inclusive('\n').map(|line| {
                let i = offset;
                offset += line.len();
                i..offset
            });
            let first = lines.nth(start - 1).ok_or("range_past_eof")?;
            let last = if start == end {
                first.end
            } else {
                lines.nth(end - start - 1).ok_or("range_past_eof")?.end
            };
            let mut replacement = normalize_replacement(body, text).into_owned();
            let added_newline = !replacement.is_empty()
                && !replacement.ends_with('\n')
                && body[..last].ends_with('\n');
            if added_newline {
                replacement.push_str(if body[..last].ends_with("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                });
            }
            body.replace_range(first.start..last, &replacement);
            let note = if added_newline {
                " (added a trailing newline)"
            } else {
                ""
            };
            Ok(format!(" lines {start}-{end}{note}"))
        }
    }
}

fn diff(first_op: usize, path: &str, old: &str, new: &str) -> vela_protocol::FileChange {
    let mut file = vela_protocol::FileChange {
        first_op,
        bytes: new.len(),
        lines: None,
        diff: None,
        truncated: true,
    };
    if old.len() + new.len() > 1024 * 1024 {
        return file;
    }
    let changes = similar::TextDiff::configure()
        .timeout(std::time::Duration::from_millis(50))
        .diff_lines(old, new);
    let mut lines = vela_protocol::LineChanges::default();
    for change in changes.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => lines.added += 1,
            similar::ChangeTag::Delete => lines.removed += 1,
            similar::ChangeTag::Equal => (),
        }
    }
    file.lines = Some(lines);
    let mut result = changes.unified_diff().header(path, path).to_string();
    file.truncated = result.len() > 32768;
    if file.truncated {
        result.truncate(result.floor_char_boundary(32768));
    }
    file.diff = Some(result);
    file
}
