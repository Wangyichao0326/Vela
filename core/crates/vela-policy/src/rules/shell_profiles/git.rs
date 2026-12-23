//! Git queries, local history changes, downloads and remote writes.
use super::{Risk, info_only, short_flag};
use crate::rules::path::resolve_and_canonicalize;
use std::path::Path;

pub(super) fn git(args: &[String], cwd: &Path) -> Risk {
    let mut repo = cwd.to_owned();
    let mut rest = args;
    let mut risk = Risk::READ;
    while let Some((opt, tail)) = rest.split_first() {
        match opt.as_str() {
            "-C" => {
                if let Some(dir) = tail.first() {
                    repo = resolve_and_canonicalize(&repo, dir);
                }
                rest = tail.get(1..).unwrap_or_default();
            }
            "--no-pager" | "--no-optional-locks" | "--literal-pathspecs" => rest = tail,
            "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                risk.include(Risk::DYNAMIC);
                rest = tail.get(1..).unwrap_or_default();
            }
            _ if opt.starts_with('-') => {
                if !info_only(rest) {
                    risk.include(Risk::DYNAMIC);
                }
                rest = tail;
            }
            _ => break,
        }
    }
    if let Some((sub, tail)) = rest.split_first() {
        if sub == "checkout" && tail.len() == 1 && repo.join(&tail[0]).exists() {
            risk.include(Risk::DISCARD);
        }
        risk.include(git_action(sub, tail));
    }
    risk
}

fn git_refs(args: &[String]) -> Risk {
    if args
        .iter()
        .any(|s| matches!(s.as_str(), "-D" | "-f" | "--force"))
    {
        return Risk::DISCARD;
    }
    if args.iter().all(|s| {
        matches!(
            s.as_str(),
            "--show-current"
                | "--list"
                | "-l"
                | "-a"
                | "--all"
                | "-v"
                | "-vv"
                | "--verbose"
                | "-r"
                | "--remotes"
        )
    }) {
        Risk::READ
    } else {
        Risk::EDIT
    }
}

fn git_push(args: &[String]) -> Risk {
    if args.iter().any(|a| {
        a.starts_with("--force")
            || a.starts_with(['+', ':'])
            || matches!(a.as_str(), "--mirror" | "--delete" | "-d")
            || short_flag(a, 'f')
    }) {
        Risk::PUBLISH
    } else {
        Risk::PUSH
    }
}

fn git_external_option(s: &str) -> bool {
    s.starts_with("--output=")
        || matches!(
            s,
            "--output" | "--ext-diff" | "--textconv" | "--open-files-in-pager"
        )
        || s.starts_with("--exec=")
}

fn git_action(sub: &str, args: &[String]) -> Risk {
    if sub == "push" {
        return git_push(args);
    }
    let has = |options: &[&str]| args.iter().any(|s| options.contains(&s.as_str()));
    let first = args.first().map_or("", String::as_str);
    if args.iter().any(|s| git_external_option(s)) {
        return Risk::DYNAMIC;
    }
    match sub {
        "status" | "diff" | "log" | "show" | "blame" | "ls-files" | "ls-tree" | "rev-parse"
        | "rev-list" | "describe" | "reflog"
            if !matches!(first, "delete" | "expire" | "drop" | "write") =>
        {
            Risk::READ
        }
        "remote" if matches!(first, "" | "-v" | "--verbose" | "get-url") => Risk::READ,
        "branch" | "tag" => git_refs(args),
        "rm" if has(&["-r", "-f", "-rf", "--force"]) => Risk::DISCARD,
        "fetch" | "clone" | "ls-remote" => Risk::DOWNLOAD,
        "pull" if has(&["--ff-only"]) => Risk::DOWNLOAD,
        "pull" | "rebase" | "restore" | "clean" | "filter-branch" => Risk::DISCARD,
        _ => git_local(sub, args),
    }
}

fn git_local(sub: &str, args: &[String]) -> Risk {
    let has = |options: &[&str]| args.iter().any(|s| options.contains(&s.as_str()));
    let first = args.first().map_or("", String::as_str);
    match sub {
        "reset" if has(&["--hard", "--merge", "--keep"]) => Risk::DISCARD,
        "checkout"
            if has(&["--", "-f", "--force", "-B", "."]) || args.len() > 1 && !has(&["-b"]) =>
        {
            Risk::DISCARD
        }
        "switch" if has(&["-f", "--force", "--discard-changes", "-C"]) => Risk::DISCARD,
        "stash" if matches!(first, "list" | "show") => Risk::READ,
        "stash" if matches!(first, "drop" | "clear") => Risk::DISCARD,
        "config" if has(&["--get", "--list", "-l", "--get-all"]) => Risk::READ,
        "config" if has(&["--global", "--system"]) => Risk::GLOBAL,
        "commit" if has(&["--amend"]) => Risk::DISCARD,
        "add" | "commit" | "merge" | "switch" | "checkout" | "stash" | "reset" | "init" | "mv"
        | "rm" => Risk::EDIT,
        _ => Risk::DYNAMIC,
    }
}
