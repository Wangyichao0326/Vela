//! Command, argument, and path completion for the inline shell.

#[cfg(unix)]
mod bash;
mod word;

pub(in crate::state::local_exec) use word::read_word;
pub(super) use word::read_word_with_escape;
use word::{CompletionWord, Target};

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tokio::sync::mpsc;

use crate::state::events::{LocalExecEvent, ShellCompletion, StateEvent};
use crate::state::store::{CompletionItem, TextBuffer};

const MAX_RESULTS: usize = 128;

#[cfg(not(windows))]
const BUILTINS: &[&str] = &[
    "alias", "cd", "command", "echo", "eval", "exec", "exit", "export", "false", "getopts", "hash",
    "jobs", "kill", "printf", "pwd", "read", "readonly", "set", "shift", "test", "times", "trap",
    "true", "type", "ulimit", "umask", "unalias", "unset", "wait",
];
#[cfg(windows)]
const BUILTINS: &[&str] = &[
    "cd", "copy", "dir", "echo", "exit", "md", "move", "ren", "set", "type", "ver",
];
#[cfg(windows)]
const POWERSHELL_BUILTINS: &[&str] = &[
    "Get-ChildItem",
    "Get-Content",
    "Get-Location",
    "Select-Object",
    "Set-Location",
    "Write-Output",
    "cat",
    "cd",
    "clear",
    "cls",
    "copy",
    "cp",
    "dir",
    "echo",
    "exit",
    "gc",
    "gci",
    "ls",
    "mkdir",
    "move",
    "mv",
    "pwd",
    "remove-item",
    "rm",
    "select",
    "type",
];

pub(crate) fn spawn_scan(cwd: PathBuf, draft: TextBuffer, tx: mpsc::UnboundedSender<StateEvent>) {
    tokio::spawn(async move {
        if let Some(completion) = scan(&cwd, &draft).await {
            let _ = tx.send(StateEvent::LocalExec(
                LocalExecEvent::ShellCompletionsScanned {
                    cwd,
                    draft,
                    completion,
                },
            ));
        }
    });
}

async fn scan(cwd: &Path, draft: &TextBuffer) -> Option<ShellCompletion> {
    let word = CompletionWord::at_cursor(draft.as_str(), draft.cursor_byte())?;
    let prefix = word.prefix;
    #[cfg(unix)]
    let target = word.target;
    let fallback = word.fallback;
    let at_end = word.range.end == draft.cursor_byte();
    let finish = |(items, common_prefix): (_, Option<String>)| ShellCompletion {
        range: word.range,
        items,
        common_prefix: common_prefix.filter(|_| at_end),
    };

    if !cfg!(windows)
        && let Some((items, common_prefix)) = complete_variable(word.raw_prefix)
    {
        return Some(finish((items, common_prefix)));
    }
    #[cfg(unix)]
    if target == Target::Argument
        && let Some(matches) = bash::complete(cwd, word.line, &word.words).await
    {
        let (items, common_prefix) = candidates(matches, &prefix, quote_word);
        if !items.is_empty() {
            return Some(finish((items, common_prefix)));
        }
    }

    let root = cwd.to_path_buf();
    let (items, common_prefix) = tokio::task::spawn_blocking(move || {
        candidates(scan_paths(&root, &prefix, fallback), &prefix, quote_word)
    })
    .await
    .ok()?;
    Some(finish((items, common_prefix)))
}

fn candidates(
    matches: BTreeMap<String, bool>,
    prefix: &str,
    quote: impl Fn(&str) -> Option<String>,
) -> (Vec<CompletionItem>, Option<String>) {
    let mut common = matches.keys().next().map(String::as_str);
    for candidate in matches.keys().skip(1) {
        if let Some(prefix) = common {
            common = Some(shared_prefix(prefix, candidate));
        }
    }
    let common_prefix = common
        .filter(|shared| shared.len() > prefix.len() && shared.starts_with(prefix))
        .and_then(&quote);
    let items = matches
        .into_iter()
        .filter_map(|(word, append_space)| {
            Some(CompletionItem::ShellWord {
                replacement: quote(&word)?,
                word,
                append_space,
            })
        })
        .take(MAX_RESULTS)
        .collect();
    (items, common_prefix)
}

fn complete_variable(raw_prefix: &str) -> Option<(Vec<CompletionItem>, Option<String>)> {
    let (marker, name) = if let Some(name) = raw_prefix.strip_prefix("${") {
        ("${", name)
    } else {
        ("$", raw_prefix.strip_prefix('$')?)
    };
    if !name.is_empty() && !valid_variable_name(name) {
        return None;
    }
    let matches = std::env::vars_os()
        .filter_map(|(key, _)| {
            let key = key.to_str()?;
            (key.starts_with(name) && valid_variable_name(key)).then(|| {
                (
                    format!("{marker}{key}{}", if marker == "${" { "}" } else { "" }),
                    true,
                )
            })
        })
        .collect();
    Some(candidates(matches, raw_prefix, |word| {
        Some(word.to_owned())
    }))
}

fn valid_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|ch| ch == b'_' || ch.is_ascii_alphabetic())
        && bytes.all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
}

fn shared_prefix<'a>(left: &'a str, right: &str) -> &'a str {
    let length = left
        .chars()
        .zip(right.chars())
        .take_while(|(left, right)| left == right)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    &left[..length]
}

fn scan_paths(cwd: &Path, prefix: &str, target: Target) -> BTreeMap<String, bool> {
    let mut matches = BTreeMap::new();
    let (option, path) = if target == Target::Argument && prefix.starts_with("--") {
        prefix
            .split_once('=')
            .map_or(("", prefix), |(option, path)| {
                (&prefix[..=option.len()], path)
            })
    } else {
        ("", prefix)
    };
    if !cfg!(windows) && path == "~" && std::env::home_dir().is_some() {
        matches.insert(format!("{option}~/"), false);
        return matches;
    }
    let separator = path.rfind(|ch| ch == '/' || (cfg!(windows) && ch == '\\'));
    if target == Target::Command && separator.is_none() {
        #[cfg(windows)]
        let builtins = match super::shell::Shell::detect() {
            super::shell::Shell::PowerShell(_) => POWERSHELL_BUILTINS,
            super::shell::Shell::Cmd => BUILTINS,
        };
        #[cfg(not(windows))]
        let builtins = BUILTINS;
        for name in builtins
            .iter()
            .copied()
            .filter(|name| name.starts_with(path))
        {
            matches.insert(name.to_owned(), true);
        }
        if let Some(path_dirs) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_dirs) {
                collect_matches(&cwd.join(dir), "", path, Target::Command, &mut matches);
            }
        }
    } else {
        let (dir, name) = path.split_at(separator.map_or(0, |byte| byte + 1));
        let directory = if !cfg!(windows)
            && let Some(rest) = dir.strip_prefix("~/")
            && let Some(home) = std::env::home_dir()
        {
            home.join(rest)
        } else {
            cwd.join(dir)
        };
        collect_matches(
            &directory,
            &format!("{option}{dir}"),
            name,
            target,
            &mut matches,
        );
    }
    matches
}

fn collect_matches(
    dir: &Path,
    prefix: &str,
    name_prefix: &str,
    target: Target,
    matches: &mut BTreeMap<String, bool>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(name_prefix)
            || (name.starts_with('.') && !name_prefix.starts_with('.'))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata().and_then(|metadata| {
            if metadata.is_symlink() {
                fs::metadata(entry.path())
            } else {
                Ok(metadata)
            }
        }) else {
            continue;
        };
        let is_dir = metadata.is_dir();
        if (target == Target::Directory && !is_dir)
            || (target == Target::Command
                && (!is_dir || prefix.is_empty())
                && !is_executable(&name, &metadata))
        {
            continue;
        }
        let suffix = if is_dir { "/" } else { "" };
        matches.insert(format!("{prefix}{name}{suffix}"), !is_dir);
    }
}

#[cfg(unix)]
fn is_executable(_name: &str, metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

#[cfg(windows)]
fn is_executable(name: &str, metadata: &fs::Metadata) -> bool {
    metadata.is_file()
        && name.rsplit_once('.').is_some_and(|(_, ext)| {
            ["exe", "com", "bat", "cmd"]
                .iter()
                .any(|kind| ext.eq_ignore_ascii_case(kind))
        })
}

fn quote_word(word: &str) -> Option<String> {
    if word.chars().any(char::is_control) {
        return None;
    }
    if cfg!(windows) {
        #[cfg(windows)]
        if matches!(
            super::shell::Shell::detect(),
            super::shell::Shell::PowerShell(_)
        ) {
            if word
                .chars()
                .all(|ch| ch.is_alphanumeric() || "_./\\-:".contains(ch))
            {
                return Some(word.to_owned());
            }
            return Some(format!("'{}'", word.replace('\'', "''")));
        }
        if word.contains(['%', '!', '"']) {
            return None;
        }
        if word.contains(|ch: char| ch.is_whitespace() || "&|<>()^".contains(ch)) {
            return Some(format!("\"{word}\""));
        }
        return Some(word.to_owned());
    }
    let (home, rest) = word
        .strip_prefix("~/")
        .map_or(("", word), |rest| ("~/", rest));
    let safe = if word.starts_with('-') {
        "_./-=:+"
    } else {
        "_./-:+"
    };
    let mut quoted = home.to_owned();
    for ch in rest.chars() {
        if !ch.is_alphanumeric() && !safe.contains(ch) {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    Some(quoted)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn powershell_completions_preserve_literal_paths_and_include_aliases() {
        if !matches!(
            super::super::shell::Shell::detect(),
            super::super::shell::Shell::PowerShell(_)
        ) {
            return;
        }
        for path in [
            "child workspace/",
            "$literal's [folder]/",
            "中文目录/",
            r"C:\work\",
        ] {
            let quoted = quote_word(path);
            assert_eq!(
                quoted.as_deref().map(read_word).map(|(_, value)| value),
                Some(path.to_owned())
            );
        }
        assert!(scan_paths(Path::new("."), "ls", Target::Command).contains_key("ls"));
    }
}
