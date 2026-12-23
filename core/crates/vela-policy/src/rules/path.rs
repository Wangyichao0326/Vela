//! Workspace boundary normalization, symlink resolution, and protected-path guards.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use vela_protocol::JsonValue;
use vela_protocol::contracts::filesystem::filesystem_path_key;

const BUILTIN_PROTECTED_ABS_PATHS: &[&str] = &[
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/etc/sudoers.d",
    "/proc/kcore",
];

const BUILTIN_PROTECTED_SUFFIXES: &[&[&str]] = &[
    &[".ssh", "id_rsa"],
    &[".ssh", "id_ed25519"],
    &[".ssh", "id_ecdsa"],
    &[".ssh", "authorized_keys"],
    &[".aws", "credentials"],
    &[".kube", "config"],
    &[".git", "config"],
    &[".git", "hooks"],
];

const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "file_path",
    "target_path",
    "working_dir",
    "cwd",
    "root",
    "dir",
    "directory",
];

/// Normalizes `.` and `..` lexically without querying the filesystem.
#[must_use]
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    stack.push(Component::ParentDir);
                }
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return PathBuf::from(".");
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    out
}

/// Canonicalizes `path` if it exists, or canonicalizes the deepest existing ancestor and
/// re-attaches the remaining normalized components.
#[must_use]
pub(crate) fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let lexical = normalize_lexical(path);

    let mut tail: Vec<OsString> = Vec::new();
    let mut cursor = path;
    while let Some(component) = cursor.components().next_back() {
        match component {
            Component::Normal(name) => tail.push(name.to_os_string()),
            Component::ParentDir => tail.push(OsString::from("..")),
            _ => break,
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(real_parent) = std::fs::canonicalize(parent) {
            let mut out = real_parent;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return normalize_lexical(&out);
        }
        cursor = parent;
    }
    lexical
}

/// Resolves a raw path string relative to `base_dir` and canonicalizes symlinks/ancestors.
#[must_use]
pub(crate) fn resolve_and_canonicalize(base_dir: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let candidate = if let Some(expanded) = expand_tilde(trimmed) {
        expanded
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    canonicalize_best_effort(&candidate)
}

fn expand_tilde(raw: &str) -> Option<PathBuf> {
    if raw == "~" {
        return home_dir();
    }
    let rest = raw.strip_prefix("~/")?;
    Some(home_dir()?.join(rest))
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return std::env::home_dir();
    #[cfg(not(windows))]
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Returns `true` when canonical `target` is inside canonical `working_directory`.
#[must_use]
pub(crate) fn is_within_workspace(canonical_workspace: &Path, canonical_target: &Path) -> bool {
    canonical_target.starts_with(canonical_workspace)
}

/// Extracts and resolves all path-like arguments from a tool call's JSON arguments.
#[must_use]
pub(crate) fn extract_tool_paths(
    _tool_name: &str,
    args: &JsonValue,
    working_directory: &Path,
) -> Vec<PathBuf> {
    let Some(obj) = args.as_object() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for key in PATH_ARG_KEYS {
        if let Some(raw) = obj.get(*key).and_then(JsonValue::as_str)
            && !raw.trim().is_empty()
        {
            paths.push(resolve_and_canonicalize(working_directory, raw));
        }
    }
    paths
}

/// Checks whether `canonical_target` hits a built-in sensitive path or configured `protected_paths`.
#[must_use]
pub(crate) fn match_protected_path(
    canonical_target: &Path,
    canonical_workspace: &Path,
    configured_protected: &[PathBuf],
) -> Option<String> {
    for raw_protected in configured_protected {
        let resolved = if raw_protected.is_absolute() {
            canonicalize_best_effort(raw_protected)
        } else {
            canonicalize_best_effort(&canonical_workspace.join(raw_protected))
        };
        if filesystem_path_key(canonical_target).starts_with(filesystem_path_key(&resolved)) {
            return Some(format!(
                "path `{}` is protected by policy.protected_paths",
                raw_protected.display()
            ));
        }
    }

    for builtin_abs in BUILTIN_PROTECTED_ABS_PATHS {
        let protected = canonicalize_best_effort(Path::new(builtin_abs));
        if canonical_target.starts_with(&protected) {
            return Some(format!("path `{builtin_abs}` is protected"));
        }
    }

    if let Some(home) = home_dir() {
        let ssh_dir = canonicalize_best_effort(&home.join(".ssh"));
        if filesystem_path_key(canonical_target).starts_with(filesystem_path_key(&ssh_dir)) {
            return Some("path inside `~/.ssh` is protected".to_owned());
        }
    }

    for suffix in BUILTIN_PROTECTED_SUFFIXES {
        if path_contains_consecutive_suffix(canonical_target, suffix) {
            return Some(format!(
                "sensitive path `{}` is protected",
                suffix.join("/")
            ));
        }
    }
    None
}

/// Freeze both configured spellings and resolved prefixes so later renames cannot
/// change which resources a running filesystem is allowed to visit.
pub(super) fn filesystem_filter(
    workspace: &Path,
    denied: Vec<PathBuf>,
) -> impl Fn(&Path) -> bool + Send + Sync + use<> {
    let mut roots = Vec::new();
    for raw in denied
        .into_iter()
        .map(|p| workspace.join(p))
        .chain(BUILTIN_PROTECTED_ABS_PATHS.iter().map(PathBuf::from))
        .chain(home_dir().map(|p| p.join(".ssh")))
    {
        roots.push(filesystem_path_key(&normalize_lexical(&raw)).into_owned());
        roots.push(filesystem_path_key(&canonicalize_best_effort(&raw)).into_owned());
    }
    move |path| {
        let key = filesystem_path_key(path);
        !roots.iter().any(|root| key.starts_with(root))
            && !BUILTIN_PROTECTED_SUFFIXES
                .iter()
                .any(|suffix| path_contains_consecutive_suffix(path, suffix))
    }
}

fn path_contains_consecutive_suffix(path: &Path, segments: &[&str]) -> bool {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    if parts.len() < segments.len() {
        return false;
    }
    parts.windows(segments.len()).any(|win| {
        win.iter().zip(segments).all(|(a, b)| {
            if cfg!(any(windows, target_os = "macos")) {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
    })
}

/// Only canonical targets under specific SDK/source trees qualify for automatic reads.
pub(super) fn trusted_read(path: &Path) -> bool {
    #[cfg(unix)]
    if [
        "/usr/include",
        "/usr/local/include",
        "/opt/homebrew/include",
        "/usr/lib/rustlib/src",
        "/Library/Developer/CommandLineTools/SDKs",
    ]
    .iter()
    .any(|root| path.starts_with(root))
    {
        return true;
    }
    if let Some(home) = home_dir() {
        if [".cargo/registry/src", ".cargo/git/checkouts", "go/pkg/mod"]
            .iter()
            .any(|root| path.starts_with(home.join(root)))
        {
            return true;
        }
        if let Ok(relative) = path.strip_prefix(home.join(".rustup/toolchains"))
            && let Some(toolchain) = relative.components().next()
            && relative
                .strip_prefix(toolchain)
                .is_ok_and(|tail| tail.starts_with("lib/rustlib/src"))
        {
            return true;
        }
    }
    // Shell capture files are named by this process and stream, never trust all of /tmp.
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let prefix = format!("vela-shell-{}-", std::process::id());
    name.strip_prefix(&prefix)
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(seq, stream)| {
            seq.parse::<u64>().is_ok() && matches!(stream, "stdout.log" | "stderr.log")
        })
        && path.parent() == Some(canonicalize_best_effort(&std::env::temp_dir()).as_path())
        && path.is_file()
}

/// Require evidence of a generated tree, not just a familiar directory name.
pub(super) fn build_output(path: &Path, workspace: &Path) -> bool {
    if path == workspace || !path.starts_with(workspace) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    match path.file_name().and_then(|n| n.to_str()) {
        Some("target") => {
            parent.join("Cargo.toml").is_file()
                && (path.join("CACHEDIR.TAG").is_file() || path.join(".rustc_info.json").is_file())
        }
        Some("node_modules") => {
            parent.join("package.json").is_file()
                && (path.join(".bin").is_dir() || path.join(".package-lock.json").is_file())
        }
        Some("build" | "cmake-build-debug" | "cmake-build-release") => {
            path.join("CMakeCache.txt").is_file()
        }
        Some(".pytest_cache" | ".cache") => path.join("CACHEDIR.TAG").is_file(),
        Some("__pycache__") => std::fs::read_dir(path).is_ok_and(|mut entries| {
            entries.all(|entry| {
                entry.is_ok_and(|file| file.path().extension().is_some_and(|ext| ext == "pyc"))
            })
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn lexical_normalization_resolves_parent_and_current_dirs() {
        let norm = normalize_lexical(Path::new("/a/b/../c/./d"));
        assert_eq!(norm, PathBuf::from("/a/c/d"));
    }

    #[test]
    fn resolves_non_existent_child_inside_canonical_workspace() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let ws = canonicalize_best_effort(dir.path());
        let resolved = resolve_and_canonicalize(&ws, "sub/../nested/new_file.txt");
        assert!(is_within_workspace(&ws, &resolved));
        assert!(resolved.ends_with("nested/new_file.txt"));
    }

    #[test]
    fn blocks_escape_via_parent_segments() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let ws = canonicalize_best_effort(dir.path());
        let resolved = resolve_and_canonicalize(&ws, "../outside.txt");
        assert!(!is_within_workspace(&ws, &resolved));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn filesystem_denials_cover_alternate_case_and_unicode() -> std::io::Result<()> {
        let dir = tempdir()?;
        let root = dir.path().canonicalize()?;
        let allowed = filesystem_filter(&root, vec!["Sensitive/É".into()]);
        assert!(!allowed(&root.join("sensitive/e\u{301}/data")));
        assert!(!allowed(&root.join(".GIT/Config")));
        assert!(!allowed(&root.join(".AWS/CREDENTIALS")));
        assert!(allowed(&root.join("Sensitive/École/data")));
        Ok(())
    }

    #[test]
    fn detects_configured_and_builtin_protected_paths() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let ws = canonicalize_best_effort(dir.path());
        let env_file = resolve_and_canonicalize(&ws, ".env");
        let configured = vec![PathBuf::from(".env")];
        assert!(match_protected_path(&env_file, &ws, &configured).is_some());

        let shadow = canonicalize_best_effort(Path::new("/etc/shadow"));
        assert!(match_protected_path(&shadow, &ws, &[]).is_some());
    }
}
