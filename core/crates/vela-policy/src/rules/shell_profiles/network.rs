//! Recognize simple reads only when the options and destination are understood.
use super::{Risk, has_remote_target, info_only};

pub(super) fn infrastructure(args: &[String]) -> Risk {
    if args.iter().any(|s| {
        matches!(
            s.as_str(),
            "apply" | "deploy" | "destroy" | "delete" | "push" | "upgrade"
        )
    }) {
        Risk::PUBLISH
    } else {
        Risk::REMOTE
    }
}

pub(super) fn download(command: &str, args: &[String]) -> Risk {
    if info_only(args) {
        return Risk::READ;
    }
    let mut docs_only = command == "curl";
    let mut url = false;
    let mut output = false;
    for arg in args {
        if output {
            if arg.starts_with('-') || has_remote_target(arg) {
                return Risk::REMOTE;
            }
            output = false;
            continue;
        }
        if matches!(arg.as_str(), "-o" | "--output" | "-O" | "-OutFile") {
            docs_only = false;
            output = true;
        } else if let Some(rest) = arg
            .strip_prefix("https://")
            .or_else(|| arg.strip_prefix("http://"))
        {
            if rest.contains(['@', '?', '#']) || rest.starts_with('/') || rest.is_empty() {
                return Risk::REMOTE;
            }
            let host = rest.split('/').next().unwrap_or_default();
            docs_only &= arg.starts_with("https://")
                && matches!(
                    host,
                    "docs.rs"
                        | "doc.rust-lang.org"
                        | "docs.python.org"
                        | "developer.mozilla.org"
                        | "pkg.go.dev"
                        | "docs.npmjs.com"
                );
            url = true;
        } else if !(matches!(
            arg.as_str(),
            "--silent" | "--show-error" | "--fail" | "--location" | "--head" | "-Uri"
        ) || arg.starts_with('-') && arg[1..].chars().all(|ch| "fsSLI".contains(ch)))
        {
            return Risk::REMOTE;
        }
    }
    if url && !output && docs_only {
        Risk::READ
    } else if url && !output {
        Risk::DOWNLOAD
    } else {
        Risk::REMOTE
    }
}
