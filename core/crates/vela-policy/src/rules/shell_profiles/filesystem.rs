//! Deletion scope and cleanup of recognized build outputs.
use super::{Risk, short_flag};
use crate::rules::path::{build_output, resolve_and_canonicalize};
use std::path::Path;

/// A small explicit list is a routine edit. Patterns and larger sets require review.
const MAX_ORDINARY_FILES: usize = 8;

pub(super) fn deletion(command: &str, args: &[String], cwd: &Path, workspace: &Path) -> Risk {
    let recursive = args.iter().any(|a| {
        a == "--recursive"
            || a.eq_ignore_ascii_case("-recurse")
            || short_flag(a, 'r')
            || short_flag(a, 'R')
    });
    let mut risk = Risk::EDIT;
    let mut count = 0;
    for arg in args.iter().filter(|s| !s.starts_with('-')) {
        count += 1;
        let path = resolve_and_canonicalize(cwd, arg);
        if path == workspace
            || workspace.starts_with(&path)
            || matches!(arg.as_str(), "*" | "./*" | ".*" | "**" | "./**")
        {
            return Risk::BULK;
        }
        if (recursive
            || command == "rmdir"
            || arg.contains(['*', '?', '['])
            || path.is_dir()
            || count > MAX_ORDINARY_FILES)
            && !build_output(&path, workspace)
        {
            risk.include(Risk::DISCARD);
        }
    }
    risk
}

pub(super) fn find(args: &[String], cwd: &Path, workspace: &Path) -> Risk {
    if args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0" | "-fprintf" | "-fls"
        )
    }) {
        return Risk::DYNAMIC;
    }
    if !args.iter().any(|a| a == "-delete") {
        return Risk::READ;
    }
    let roots: Vec<_> = args.iter().take_while(|s| !s.starts_with('-')).collect();
    if !roots.is_empty()
        && roots
            .iter()
            .all(|root| build_output(&resolve_and_canonicalize(cwd, root), workspace))
    {
        Risk::EDIT
    } else {
        Risk::DISCARD
    }
}
