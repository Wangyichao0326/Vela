//! Lightweight pre-flight guard steering plain workspace read/search/list `shell` calls to `files`.
//!
//! The guard never blocks a call: plain workspace inspection, including commands in pipelines
//! and command chains, still runs and carries a [`super::Advisory`] asking for `files` next
//! time. Ambiguous shell syntax is left to the shell untouched.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use ignore::gitignore::Gitignore;
use vela_protocol::contracts::filesystem::filesystem_enabled;
use vela_protocol::{ToolAdvisory, ToolFilter};

use super::Advisory;

const MAX_TARGETS: usize = 16;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Returns an advisory when a simple `shell` command duplicates `files` or a redundant `cd`.
pub(super) fn check_advisory(
    command: &str,
    cwd: &Path,
    working_directory: &Path,
    allowlist: &ToolFilter,
) -> Option<Advisory> {
    if !filesystem_enabled(allowlist) {
        return None;
    }
    let ws = std::fs::canonicalize(working_directory).ok()?;
    let cwd_rel = plain_workspace_rel(&ws, working_directory, cwd)?;
    let segments = split_command_segments(command)?;
    if let Some(first) = segments.first()
        && first.first().is_some_and(|token| token == "cd")
        && first
            .get(1)
            .is_some_and(|target| is_workspace_root(target, &ws))
        && segments.len() > 1
    {
        return Some(redundant_cd_advisory());
    }
    for segment in &segments {
        if let Some((cmd, args)) = unwrap_command(segment)
            && let Some(error) = check_inspection(cmd, &ws, &cwd_rel, args)
        {
            return Some(error);
        }
    }
    let tokens = split_simple_tokens(command)?;
    let (cmd, args) = tokens.split_first()?;
    if cmd.contains('/') || cmd.contains('=') {
        return None;
    }

    check_inspection(cmd, &ws, &cwd_rel, args)
}

fn check_inspection(cmd: &str, ws: &Path, cwd_rel: &Path, args: &[String]) -> Option<Advisory> {
    match cmd {
        "ls" => check_ls(ws, cwd_rel, args),
        "cat" => check_read_cmd(ws, cwd_rel, args, ReadFlavor::Cat),
        "head" => check_read_cmd(ws, cwd_rel, args, ReadFlavor::Head),
        "tail" => check_read_cmd(ws, cwd_rel, args, ReadFlavor::Tail),
        "grep" => check_search_cmd(ws, cwd_rel, args, false),
        "rg" => check_search_cmd(ws, cwd_rel, args, true),
        _ => None,
    }
}

fn is_workspace_root(target: &str, ws: &Path) -> bool {
    if target == "." || target == "$PWD" || target == "${PWD}" {
        return true;
    }
    Path::new(target).is_absolute() && std::fs::canonicalize(target).is_ok_and(|path| path == ws)
}

/// Returns whether a character inside a double-quoted word makes the command ambiguous.
fn unsafe_in_double_quote(ch: char) -> bool {
    matches!(ch, '`' | '\\' | '\n' | '\r')
}

/// Returns whether a character outside quotes must remain with the shell.
fn unsupported_unquoted(ch: char) -> bool {
    matches!(ch, '>' | '<' | '(' | ')' | '`' | '\\' | '\n' | '\r')
}

/// Accumulates quoted words for one command segment.
#[derive(Default)]
struct SegmentScanner {
    segments: Vec<Vec<String>>,
    words: Vec<String>,
    word: String,
    quote: Option<char>,
    has_word: bool,
}

impl SegmentScanner {
    fn flush_word(&mut self) {
        if self.has_word {
            self.words.push(std::mem::take(&mut self.word));
            self.has_word = false;
        }
    }

    fn scan(mut self, input: &str) -> Option<Vec<Vec<String>>> {
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            self.consume(ch, &mut chars)?;
        }
        if self.quote.is_some() {
            return None;
        }
        self.flush_word();
        if !self.words.is_empty() {
            self.segments.push(std::mem::take(&mut self.words));
        }
        (!self.segments.is_empty()).then_some(self.segments)
    }

    fn consume(
        &mut self,
        ch: char,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ) -> Option<()> {
        match self.quote {
            Some(q) if ch == q => self.quote = None,
            None if matches!(ch, '\'' | '"') => {
                self.quote = Some(ch);
                self.has_word = true;
            }
            None if ch.is_whitespace() => self.flush_word(),
            None if matches!(ch, '|' | '&' | ';') => {
                self.flush_word();
                if matches!(chars.peek(), Some(next) if *next == ch) {
                    chars.next();
                }
                if !self.words.is_empty() {
                    self.segments.push(std::mem::take(&mut self.words));
                }
            }
            None if unsupported_unquoted(ch) => return None,
            Some('"') if unsafe_in_double_quote(ch) => return None,
            _ => {
                self.word.push(ch);
                self.has_word = true;
            }
        }
        Some(())
    }
}

/// Splits a shell command at top-level pipelines and command-list operators while preserving
/// quoted words. Unsupported expansion and redirection syntax returns `None`.
fn split_command_segments(input: &str) -> Option<Vec<Vec<String>>> {
    SegmentScanner::default().scan(input)
}

/// Recognizes common command wrappers without interpreting arbitrary shell programs.
fn unwrap_command(tokens: &[String]) -> Option<(&str, &[String])> {
    let mut index = 0;
    loop {
        match tokens.get(index)?.as_str() {
            "env" | "command" | "nice" => index += 1,
            "timeout" | "time" => {
                index += 1;
                while tokens.get(index).is_some_and(|arg| arg.starts_with('-')) {
                    index += 1;
                }
                if tokens
                    .get(index)
                    .is_some_and(|arg| arg.parse::<u64>().is_ok())
                {
                    index += 1;
                }
            }
            _ => break,
        }
    }
    let cmd = tokens.get(index)?.as_str();
    if cmd.contains('/') || cmd.contains('=') {
        return None;
    }
    Some((cmd, &tokens[index + 1..]))
}

fn split_simple_tokens(input: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut has_word = false;
    let mut quote: Option<char> = None;

    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some('"') if matches!(ch, '$' | '`' | '\\' | '\n' | '\r') => return None,
            Some(_) => cur.push(ch),
            None if matches!(ch, '\'' | '"') => {
                quote = Some(ch);
                has_word = true;
            }
            None if matches!(ch, ' ' | '\t') => {
                if has_word {
                    tokens.push(std::mem::take(&mut cur));
                    has_word = false;
                }
            }
            None if ch == '#' && !has_word => return None,
            None if matches!(
                ch,
                '\n' | '\r'
                    | ';'
                    | '&'
                    | '|'
                    | '>'
                    | '<'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '$'
                    | '`'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
                    | '\\'
            ) =>
            {
                return None;
            }
            None => {
                cur.push(ch);
                has_word = true;
            }
        }
    }

    if quote.is_some() {
        return None;
    }
    if has_word {
        tokens.push(cur);
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn check_ls(ws: &Path, cwd_rel: &Path, args: &[String]) -> Option<Advisory> {
    let targets = parse_plain_targets(args, |arg, _| (arg == "-1").then_some(1))?;
    if targets.len() > MAX_TARGETS {
        return None;
    }
    let (gi, _) = Gitignore::new(ws.join(".gitignore"));
    let check = |raw| {
        let (rel, meta) = resolve_plain_target(ws, cwd_rel, raw)?;
        (meta.is_dir() && !is_ignored(&gi, ws, &rel, true)).then_some(())
    };
    if targets.is_empty() {
        check(".")?;
    } else {
        for raw in targets {
            check(raw)?;
        }
    }
    Some(prefer_files_advisory(
        "working directory listing",
        r#"{"ops":[{"id":"list","op":"list","path":"."}]}"#,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadFlavor {
    Cat,
    Head,
    Tail,
}

fn parse_line_count_flag(arg: &str, next: Option<&str>) -> Option<usize> {
    if arg == "-n" {
        let raw = next?;
        return (raw.bytes().all(|b| b.is_ascii_digit()) && raw.parse::<usize>().ok()? >= 1)
            .then_some(2);
    }
    let count = arg.strip_prefix("-n").or_else(|| arg.strip_prefix('-'))?;
    (count.bytes().all(|b| b.is_ascii_digit()) && count.parse::<usize>().ok()? >= 1).then_some(1)
}

fn check_read_cmd(
    ws: &Path,
    cwd_rel: &Path,
    args: &[String],
    flavor: ReadFlavor,
) -> Option<Advisory> {
    let targets = parse_plain_targets(args, |arg, next| match flavor {
        ReadFlavor::Cat => (arg == "-n").then_some(1),
        ReadFlavor::Head | ReadFlavor::Tail => parse_line_count_flag(arg, next),
    })?;
    if targets.is_empty() || targets.len() > MAX_TARGETS {
        return None;
    }
    for raw in targets {
        let (rel, meta) = resolve_plain_target(ws, cwd_rel, raw)?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES || has_nul_prefix(&ws.join(rel))? {
            return None;
        }
    }
    let example = if flavor == ReadFlavor::Tail {
        r#"{"ops":[{"id":"read","op":"read","path":"path/to/file","tail_lines":50}]}"#
    } else {
        r#"{"ops":[{"id":"read","op":"read","path":"path/to/file"}]}"#
    };
    Some(prefer_files_advisory(
        "working-directory file reads",
        example,
    ))
}

fn check_search_cmd(ws: &Path, cwd_rel: &Path, args: &[String], is_rg: bool) -> Option<Advisory> {
    let mut recursive = is_rg;
    let positionals = parse_plain_targets(args, |arg, _| {
        let flags = arg
            .strip_prefix('-')
            .filter(|f| !f.is_empty() && !f.starts_with('-'))?;
        for ch in flags.chars() {
            match ch {
                'n' | 'i' | 'l' | 'c' | 'I' | 'H' => {}
                'r' if !is_rg => recursive = true,
                's' | 'S' if is_rg => {}
                _ => return None,
            }
        }
        Some(1)
    })?;

    let (query, targets) = positionals.split_first()?;
    if query.is_empty()
        || query.len() > 4096
        || query.contains(['\0', '\n', '\r'])
        || (!is_rg && query.contains('\\'))
        || regex::Regex::new(query).is_err()
        || targets.len() > MAX_TARGETS
        || (targets.is_empty() && !recursive)
    {
        return None;
    }

    let (gi, _) = Gitignore::new(ws.join(".gitignore"));
    let check_target = |raw| {
        let (rel, meta) = resolve_plain_target(ws, cwd_rel, raw)?;
        let is_dir = meta.is_dir();
        let valid_kind = if is_dir {
            recursive
        } else {
            meta.is_file() && meta.len() <= MAX_FILE_BYTES
        };
        (valid_kind && !is_ignored(&gi, ws, &rel, is_dir)).then_some(())
    };
    if targets.is_empty() {
        check_target(".")?;
    } else {
        for raw in targets {
            check_target(raw)?;
        }
    }
    Some(prefer_files_advisory(
        "workspace text search",
        r#"{"ops":[{"id":"find","op":"search","path":".","query":"pattern"}]}"#,
    ))
}

fn parse_plain_targets(
    args: &[String],
    mut match_flag: impl FnMut(&str, Option<&str>) -> Option<usize>,
) -> Option<Vec<&str>> {
    let mut after_dash = false;
    let mut out = Vec::new();
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if !after_dash && arg == "--" {
            after_dash = true;
            idx += 1;
        } else if !after_dash && arg.starts_with('-') && arg != "-" {
            idx += match_flag(arg, args.get(idx + 1).map(String::as_str))?;
        } else {
            out.push(arg.as_str());
            idx += 1;
        }
    }
    Some(out)
}

fn plain_workspace_rel(ws: &Path, configured_ws: &Path, dir: &Path) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(dir).ok()?;
    let rel = canon.strip_prefix(ws).ok()?.to_path_buf();
    for base in [configured_ws, ws] {
        if let Ok(raw_rel) = dir.strip_prefix(base) {
            walk_plain_components(ws, raw_rel)?;
        }
    }
    walk_plain_components(ws, &rel)?;
    Some(rel)
}

fn walk_plain_components(base: &Path, rel: &Path) -> Option<std::fs::Metadata> {
    let mut cursor = base.to_path_buf();
    let mut meta = std::fs::symlink_metadata(&cursor).ok()?;
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                if seg.to_str().is_some_and(|s| SKIPPED_DIRS.contains(&s)) {
                    return None;
                }
                cursor.push(seg);
                meta = std::fs::symlink_metadata(&cursor).ok()?;
                if meta.file_type().is_symlink() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(meta)
}

fn resolve_plain_target(
    ws: &Path,
    cwd_rel: &Path,
    raw: &str,
) -> Option<(PathBuf, std::fs::Metadata)> {
    if raw.is_empty() || raw.contains('\0') || raw.starts_with('~') {
        return None;
    }
    let mut rel = cwd_rel.to_path_buf();
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => rel.push(seg),
            _ => return None,
        }
    }
    let meta = walk_plain_components(ws, &rel)?;
    Some((rel, meta))
}

fn is_ignored(gi: &Gitignore, ws: &Path, rel: &Path, target_is_dir: bool) -> bool {
    let mut cursor = ws.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(seg) = comp else {
            continue;
        };
        cursor.push(seg);
        let is_dir = idx + 1 < comps.len() || target_is_dir;
        if gi.matched(&cursor, is_dir).is_ignore() {
            return true;
        }
    }
    false
}

fn has_nul_prefix(path: &Path) -> Option<bool> {
    let mut buf = [0_u8; 4096];
    let n = File::open(path).ok()?.read(&mut buf).ok()?;
    Some(buf[..n].contains(&0))
}

fn prefer_files_advisory(kind: &str, example: &str) -> Advisory {
    Advisory {
        kind: ToolAdvisory::PreferFiles,
        note: format!(
            "[note: prefer_files: use `files` instead of `shell` for {kind} (e.g., {example}). \
             Reserve `shell` for builds, tests, git, pipelines, symlinks, ignored targets, or paths outside the workspace.]"
        ),
    }
}

fn redundant_cd_advisory() -> Advisory {
    Advisory {
        kind: ToolAdvisory::RedundantCd,
        note: "[note: redundant_cd: shell already runs in the workspace working directory. \
               Drop the leading `cd <workspace> &&` and run the command directly; set \
               `working_dir` only to run in a different directory.]"
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn setup_workspace() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join("dist"))?;
        fs::create_dir_all(root.join("target/debug"))?;
        fs::create_dir_all(root.join(".git"))?;
        fs::write(root.join(".gitignore"), "dist/\n")?;
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;
        fs::write(root.join("src/lib.rs"), "pub fn needle() {}\n")?;
        fs::write(root.join("dist/out.txt"), "needle\n")?;
        fs::write(root.join("target/debug/out.txt"), "needle\n")?;
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(root.join("blob.bin"), [0_u8, 1, 2, 3])?;
        symlink(root.join("src/lib.rs"), root.join("link.rs"))?;
        symlink(root.join("src"), root.join("link_dir"))?;
        Ok(dir)
    }

    #[test]
    fn redirects_plain_workspace_reads_listings_and_searches()
    -> Result<(), Box<dyn std::error::Error>> {
        let ws = setup_workspace()?;
        let root = ws.path();
        for cmd in [
            "ls",
            "ls src",
            "ls -1 src",
            "cat Cargo.toml",
            "cat -n src/lib.rs",
            "head src/lib.rs",
            "head -n 10 src/lib.rs",
            "head -10 src/lib.rs",
            "tail src/lib.rs",
            "tail -n 5 src/lib.rs",
            "tail -5 src/lib.rs",
            "grep -rn \"needle\" src",
            "grep -n needle src/lib.rs",
            "grep -rn \"needle\" src | head -20",
            "env grep -rn needle src",
            "timeout 30 rg needle src | head",
            "git status && grep needle src/lib.rs",
            "rg \"needle\"",
            "rg -ni needle src",
        ] {
            assert!(
                check_advisory(cmd, root, root, &ToolFilter::All).is_some(),
                "expected `{cmd}` to carry a prefer_files advisory"
            );
        }
        assert!(check_advisory("cat lib.rs", &root.join("src"), root, &ToolFilter::All).is_some());
        assert!(check_advisory("rg needle .", &root.join("src"), root, &ToolFilter::All).is_some());
        Ok(())
    }

    #[test]
    fn allows_pipelines_unsupported_flags_ignored_symlinks_and_external_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let ws = setup_workspace()?;
        let outside = tempdir()?;
        let outside_file = outside.path().join("outside.txt");
        fs::write(&outside_file, "outside\n")?;
        let root = ws.path();

        for cmd in [
            "echo $(cat Cargo.toml)",
            "cat Cargo.toml > copy.txt",
            "cat src/*.rs",
            "ls -la",
            "ls src/lib.rs",
            "tail -f src/lib.rs",
            "tail -n +2 src/lib.rs",
            "tail -c 4 src/lib.rs",
            "grep -v needle src/lib.rs",
            "rg --no-ignore needle dist",
            "rg needle dist",
            "ls dist",
            "ls target",
            "cat .git/HEAD",
            "cat target/debug/out.txt",
            "cat link.rs",
            "ls link_dir",
            "cat blob.bin",
            "cat ../outside.txt",
            "git grep needle",
            "LANG=C grep -rn needle src",
        ] {
            assert!(
                check_advisory(cmd, root, root, &ToolFilter::All).is_none(),
                "expected `{cmd}` to pass through"
            );
        }

        for cmd in [
            format!("cd {} && cargo test", root.display()),
            format!("cd {} && grep needle src/lib.rs", root.display()),
            "cd . && cargo test".to_owned(),
            "cd \"$PWD\" && cargo test".to_owned(),
        ] {
            assert!(
                check_advisory(&cmd, root, root, &ToolFilter::All).is_some(),
                "expected `{cmd}` to carry a redundant_cd advisory"
            );
        }

        let abs_outside = format!("cat {}", outside_file.display());
        assert!(check_advisory(&abs_outside, root, root, &ToolFilter::All).is_none());
        assert!(check_advisory("ls", outside.path(), root, &ToolFilter::All).is_none());
        assert!(
            check_advisory("cat lib.rs", &root.join("link_dir"), root, &ToolFilter::All).is_none()
        );
        Ok(())
    }

    #[test]
    fn respects_files_tool_filter() -> Result<(), Box<dyn std::error::Error>> {
        let ws = setup_workspace()?;
        let root = ws.path();
        assert!(
            check_advisory(
                "cat Cargo.toml",
                root,
                root,
                &ToolFilter::Deny(vec!["files".into()])
            )
            .is_none()
        );
        let files_and_shell = ToolFilter::Allow(vec!["files".into(), "shell".into()]);
        assert!(check_advisory("cat Cargo.toml", root, root, &files_and_shell).is_some());
        assert!(check_advisory("ls src", root, root, &files_and_shell).is_some());
        assert!(check_advisory("rg needle src", root, root, &files_and_shell).is_some());
        Ok(())
    }
}
