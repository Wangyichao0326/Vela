//! Shared workspace traversal for `@` completion and timeline file links.

use std::path::Path;

use ignore::{DirEntry, WalkBuilder};

use crate::state::events::WorkingDirectoryFileEntry;

/// Maximum number of candidates rendered in the `@` completion popup.
pub const MAX_WORKING_DIRECTORY_FILE_RESULTS: usize = 32;

/// Maximum number of entries retained in the cached working-directory file index.
///
/// The walk stops early once the cap is reached, so an enormous tree degrades into a truncated
/// index instead of unbounded scan time and memory.
pub const MAX_WORKING_DIRECTORY_FILE_INDEX: usize = 10_000;

/// Walk the same workspace entries for completion and filename lookup.
pub(crate) fn working_directory_walk(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| !is_git_internal_dir(entry))
        .build()
}

/// Scans `working_directory` while respecting `.gitignore` and skipping `.git` metadata.
///
/// Returns up to `limit` entries in walk order; callers own ranking, so no prefix filtering or
/// sorting happens here. Intended to run once per working directory rather than per keystroke.
#[must_use]
pub fn scan_working_directory_files_sync(
    working_directory: &Path,
    limit: usize,
) -> Vec<WorkingDirectoryFileEntry> {
    if limit == 0 || !working_directory.exists() {
        return Vec::new();
    }

    let mut entries = Vec::new();
    for dent in working_directory_walk(working_directory) {
        let Ok(entry) = dent else {
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        let Ok(rel_path) = entry.path().strip_prefix(working_directory) else {
            continue;
        };
        let normalized = normalize_rel_path(rel_path);
        if normalized.is_empty() {
            continue;
        }
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        entries.push(WorkingDirectoryFileEntry {
            relative_path: normalized,
            is_dir,
        });
        if entries.len() >= limit {
            break;
        }
    }
    entries
}

fn is_git_internal_dir(entry: &DirEntry) -> bool {
    entry.file_type().is_some_and(|ft| ft.is_dir()) && entry.file_name() == ".git"
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|comp| match comp {
            std::path::Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}
