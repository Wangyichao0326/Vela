//! Virtual `cd` tracking, path boundary checks, and mode-independent shell evaluation.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::risk::Risk;
use super::shell_profiles::{classify, is_interpreter};
use super::static_rules::dangerous_segment;
use crate::rules::path::{
    is_within_workspace, match_protected_path, resolve_and_canonicalize, trusted_read,
};
pub(crate) use crate::rules::shell_lexer::decompose_shell_command;
pub(crate) use crate::rules::shell_lexer::decompose_workspace_shell;
use vela_protocol::JsonValue;

static PATH_ARGUMENT: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
            (?P<drive>\b[a-z]:[\\/][^\s"'|;&<>]+)
            |(?P<unc>\\\\[^\\/\s]+[\\/][^\s"'|;&<>]+)
            |(?P<posix>(?:^|[\s"'=])/[a-z0-9_.-]+(?:/[a-z0-9_.-]+)*)
            |(?P<relative>(?:^|[\s"'=])(?:\.\.?|~)?[\\/][^\s"'|;&<>]+)
            |(?P<joined>(?:^|[\s"'=])[a-z0-9_.-]+(?:[\\/][a-z0-9_.-]+)+)
        "#,
    )
});

/// Parses a single simple command into tokens (stripping leading `KEY=VAL` env assignments).
/// Returns `None` if compound operators, unexempted redirections, or substitutions are present.
#[must_use]
pub(crate) fn parse_single_simple_command_tokens(command: &str) -> Option<Vec<String>> {
    let segments = decompose_shell_command(command).ok()?;
    if segments.len() != 1
        || segments[0].has_ambiguous_syntax
        || !segments[0].redirect_paths.is_empty()
    {
        return None;
    }
    let stripped = strip_leading_env_assignments(&segments[0].tokens);
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_vec())
}

/// Returns `true` if a token contains shell meta-syntax disallowed in `CommandPrefix`.
#[must_use]
pub(crate) fn has_forbidden_command_prefix_syntax(token: &str) -> bool {
    const META: &[&str] = &[";", "&&", "||", "|", ">", ">>", "<", "$(", "`", "\n", "\r"];
    META.iter().any(|m| token.contains(m))
}

pub(super) fn analyze_shell(
    args: &JsonValue,
    workspace: &Path,
    protected: &[PathBuf],
) -> Result<Risk, String> {
    let command = args
        .get("command")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if command.contains(":(){") {
        return Err("fork bomb syntax is prohibited".into());
    }
    let mut cwd = args
        .get("working_dir")
        .and_then(JsonValue::as_str)
        .map_or_else(
            || workspace.to_owned(),
            |dir| resolve_and_canonicalize(workspace, dir),
        );
    let mut risk = if is_within_workspace(workspace, &cwd) {
        Risk::READ
    } else {
        Risk::OUTSIDE
    };
    let Ok(segments) = decompose_workspace_shell(command) else {
        return Ok(Risk::DYNAMIC);
    };
    if segments.is_empty() {
        return Ok(Risk::DYNAMIC);
    }
    for seg in segments {
        let tokens = strip_leading_env_assignments(&seg.tokens);
        if let Some(reason) = dangerous_segment(tokens) {
            return Err(reason);
        }
        let mut segment = classify(tokens, &cwd, workspace);
        if seg.has_ambiguous_syntax {
            segment.include(Risk::DYNAMIC);
        }
        if seg.writes_output {
            segment.include(Risk::EDIT);
        }
        let assignments = &seg.tokens[..seg.tokens.len() - tokens.len()];
        segment.include(check_assignments(assignments, workspace, &cwd, protected)?);
        let contains_script =
            seg.has_ambiguous_syntax || tokens.first().is_some_and(|cmd| is_interpreter(cmd));
        let mut paths = extract_shell_path_candidates(tokens, &cwd);
        if contains_script {
            paths.extend(regex_path_arguments(tokens));
        }
        paths.extend(seg.redirect_paths);
        let read_only = segment == Risk::READ;
        for path in paths {
            segment.include(check_shell_path(
                &path, workspace, &cwd, protected, read_only,
            )?);
        }
        if tokens.first().is_some_and(|cmd| changes_directory(cmd)) {
            if let Some(dest) = cd_destination(tokens) {
                segment.include(check_shell_path(dest, workspace, &cwd, protected, false)?);
                let resolved = resolve_and_canonicalize(&cwd, dest);
                if resolved.is_dir() {
                    cwd = resolved;
                }
            } else {
                segment.include(Risk::DYNAMIC);
            }
        }
        risk.include(segment);
    }
    Ok(risk)
}

fn check_assignments(
    assignments: &[String],
    workspace: &Path,
    cwd: &Path,
    protected: &[PathBuf],
) -> Result<Risk, String> {
    let mut risk = Risk::READ;
    for assignment in assignments {
        let Some((key, value)) = assignment.split_once('=') else {
            continue;
        };
        if !matches!(
            key,
            "RUST_LOG" | "RUST_BACKTRACE" | "CACHE_DIR" | "CI" | "LANG" | "LC_ALL" | "NO_COLOR"
        ) {
            risk.include(Risk::DYNAMIC);
        }
        if has_remote_target(value) {
            risk.include(Risk::REMOTE);
        } else if looks_like_path_arg(value) {
            risk.include(check_shell_path(value, workspace, cwd, protected, false)?);
        }
    }
    Ok(risk)
}

/// Strips leading pure-literal `KEY=VALUE` environment variable assignments.
#[must_use]
pub(crate) fn strip_leading_env_assignments(tokens: &[String]) -> &[String] {
    let mut idx = 0;
    while let Some(tok) = tokens.get(idx) {
        if is_env_assignment(tok) {
            idx += 1;
        } else {
            break;
        }
    }
    &tokens[idx..]
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _val)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn check_shell_path(
    path: &str,
    workspace: &Path,
    cwd: &Path,
    protected_paths: &[PathBuf],
    read_only: bool,
) -> Result<Risk, String> {
    if has_remote_target(path) || (cfg!(windows) && has_non_filesystem_provider(path)) {
        return Ok(Risk::REMOTE);
    }
    let resolved = resolve_and_canonicalize(cwd, path);
    if let Some(reason) = match_protected_path(&resolved, workspace, protected_paths) {
        return Err(reason);
    }
    if is_within_workspace(workspace, &resolved) || (read_only && trusted_read(&resolved)) {
        Ok(Risk::READ)
    } else {
        Ok(Risk::OUTSIDE)
    }
}

fn regex_path_arguments(tokens: &[String]) -> Vec<String> {
    let Ok(pattern) = &*PATH_ARGUMENT else {
        return tokens
            .iter()
            .filter(|token| looks_like_path_arg(token))
            .cloned()
            .collect();
    };
    let mut paths = Vec::new();
    for token in tokens {
        if is_cmd_option(tokens, token) || has_remote_target(token) {
            continue;
        }
        for captures in pattern.captures_iter(token) {
            for name in ["drive", "unc", "posix", "relative", "joined"] {
                if let Some(path) = captures.name(name) {
                    let path = path.as_str().trim_start_matches(|ch: char| {
                        ch.is_whitespace() || matches!(ch, '\'' | '"' | '=')
                    });
                    let path = path.trim_end_matches([',', ')', ']', '}']);
                    if !path.is_empty() && !has_remote_target(path) {
                        paths.push(path.to_owned());
                    }
                }
            }
        }
    }
    paths
}

fn changes_directory(command: &str) -> bool {
    command == "cd"
        || (cfg!(windows)
            && ["cd", "chdir", "sl", "set-location"]
                .iter()
                .any(|alias| command.eq_ignore_ascii_case(alias)))
}

fn cd_destination(tokens: &[String]) -> Option<&str> {
    let destination = match &tokens[1..] {
        [path] if !path.starts_with('-') => Some(path),
        [flag, path]
            if cfg!(windows)
                && (flag.eq_ignore_ascii_case("-Path")
                    || flag.eq_ignore_ascii_case("-LiteralPath")) =>
        {
            Some(path)
        }
        _ => None,
    };
    destination
        .map(String::as_str)
        .or_else(|| (tokens.len() == 1 && !cfg!(windows)).then_some("~"))
}

fn extract_shell_path_candidates(tokens: &[String], cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(executable) = tokens.first()
        && looks_like_path_arg(executable)
        && !has_remote_target(executable)
    {
        out.push(executable.clone());
    }
    let mut idx = 1;
    let mut base = cwd.to_owned();
    let git = tokens.first().is_some_and(|s| s == "git");
    while let Some(tok) = tokens.get(idx) {
        if git
            && tok == "-C"
            && let Some(next) = tokens.get(idx + 1)
        {
            base = resolve_and_canonicalize(&base, next);
            out.push(base.to_string_lossy().into_owned());
            idx += 2;
            continue;
        }
        if let Some(val) = tok
            .strip_prefix("--manifest-path=")
            .or_else(|| tok.strip_prefix("--git-dir="))
            .or_else(|| tok.strip_prefix("--work-tree="))
        {
            out.push(val.to_owned());
            idx += 1;
            continue;
        }
        if matches!(
            tok.as_str(),
            "-C" | "--manifest-path" | "--git-dir" | "--work-tree"
        ) && let Some(next) = tokens.get(idx + 1)
        {
            out.push(next.clone());
            idx += 2;
            continue;
        }
        let value = option_value(tok).or_else(|| (!tok.starts_with('-')).then_some(tok.as_str()));
        if let Some(value) = value
            && !value.is_empty()
            && !has_remote_target(value)
            && !is_cmd_option(tokens, value)
        {
            if base == cwd {
                out.push(value.to_owned());
            } else {
                out.push(
                    resolve_and_canonicalize(&base, value)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        idx += 1;
    }
    out
}

fn is_cmd_option(tokens: &[String], value: &str) -> bool {
    cfg!(windows)
        && matches!(
            value.to_ascii_lowercase().as_str(),
            "/c" | "/k" | "/s" | "/d" | "/q" | "/a" | "/u"
        )
        && tokens.first().is_some_and(|command| {
            command.eq_ignore_ascii_case("cmd") || command.eq_ignore_ascii_case("cmd.exe")
        })
}

fn option_value(token: &str) -> Option<&str> {
    if !token.starts_with('-') {
        return None;
    }
    let separator = |ch| ch == '=' || (cfg!(windows) && ch == ':');
    token.split_once(separator).map(|(_, value)| value)
}

pub(super) fn has_remote_target(token: &str) -> bool {
    let value = option_value(token).unwrap_or(token);
    if cfg!(windows) && value.starts_with(r"\\") {
        // The extended-length prefix also represents local paths.
        return !value.starts_with(r"\\?\")
            || value
                .get(4..8)
                .is_some_and(|part| part.eq_ignore_ascii_case("UNC\\"));
    }
    value.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    })
}

fn has_non_filesystem_provider(token: &str) -> bool {
    let value = option_value(token).unwrap_or(token);
    if value.contains("::") {
        return true;
    }
    value.split_once(':').is_some_and(|(prefix, _)| {
        [
            "alias", "cert", "env", "function", "hkcu", "hklm", "registry", "variable", "wsman",
        ]
        .iter()
        .any(|name| prefix.eq_ignore_ascii_case(name))
    })
}

fn looks_like_path_arg(tok: &str) -> bool {
    matches!(tok, ".." | "~")
        || tok.contains('/')
        || (cfg!(windows) && (tok.contains('\\') || tok.as_bytes().get(1) == Some(&b':')))
}
