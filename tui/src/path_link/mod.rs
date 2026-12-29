//! Local file and directory targets shared by the renderer and the host.

mod extensions;
mod extensions_a_l;
mod extensions_m_z;
mod open;

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use extensions::{is_known_filename, is_whitelisted_extension};
pub use open::PathOpenError;
pub(crate) use open::{is_ssh, open};

/// Only explicit Markdown destinations are URL-decoded. A literal % in a tool
/// report or a code span is part of the file name.
pub(crate) fn markdown(dest: &str) -> Option<Arc<Path>> {
    if dest
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
    {
        let url = url::Url::parse(dest).ok()?;
        if url.host().is_some() || url.query().is_some() {
            return None;
        }
        let path = url.to_file_path().ok()?;
        return literal(path.to_str()?);
    }
    let raw = dest.split(['#', '?']).next()?;
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    literal(without_location(&decoded))
}

/// Keep ordinary inline code (commands, identifiers and expressions) inert.
pub(crate) fn inline(code: &str) -> Option<Arc<Path>> {
    let name = without_location(code);
    if name.starts_with('-')
        || name.contains(['*', '?', '|', '<', '>', '"', '=', ';', '$'])
        || name.contains(" / ")
        || name.contains("::")
        || name.split_once(' ').is_some_and(|(word, rest)| {
            !word.contains(['/', '\\']) && (rest.contains(['/', '\\']) || rest.starts_with('-'))
        })
    {
        return None;
    }
    looks_like_inline_path(name)
        .then(|| literal(name))
        .flatten()
}

/// One linkable target inside an inline code span, with its byte range in the span.
pub(crate) struct InlinePath {
    pub(crate) bytes: Range<usize>,
    pub(crate) target: Arc<Path>,
}

/// Every linkable target in an inline code span.
///
/// A span may list several paths (`a.sh、b.md、c.md`). Separators are never
/// enumerated: any character a path cannot contain ends a token, so punctuation,
/// spaces, arrows and pipes all behave alike. Either every token is a path on its
/// own, or the whole span is a single path, or nothing is linked — a mixed span
/// such as `cargo run -p x` stays inert.
pub(crate) fn inline_links(code: &str) -> Vec<InlinePath> {
    let tokens = token_ranges(code);
    if tokens.len() > 1 {
        let links: Option<Vec<_>> = tokens
            .into_iter()
            .map(|bytes| {
                let target = inline(&code[bytes.clone()])?;
                Some(InlinePath { bytes, target })
            })
            .collect();
        if let Some(links) = links {
            return links;
        }
    }
    inline(code)
        .map(|target| InlinePath {
            bytes: 0..code.len(),
            target,
        })
        .into_iter()
        .collect()
}

/// Characters that can appear inside a path token; anything else separates tokens.
fn is_token_char(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(
            ch,
            '.' | '_' | '-' | '+' | '/' | '\\' | '~' | '@' | ':' | '#'
        )
}

fn token_ranges(code: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (index, ch) in code.char_indices() {
        if is_token_char(ch) {
            start.get_or_insert(index);
        } else if let Some(from) = start.take() {
            ranges.push(from..index);
        }
    }
    if let Some(from) = start {
        ranges.push(from..code.len());
    }
    ranges
}

fn looks_like_inline_path(name: &str) -> bool {
    let directory = name.ends_with('/') || name.ends_with('\\');
    let explicit_relative = name == "."
        || name == ".."
        || name.starts_with("./")
        || name.starts_with("../")
        || name.starts_with(".\\")
        || name.starts_with("..\\");
    if directory || explicit_relative {
        return true;
    }

    let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let valid_start = basename
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.'));
    if !valid_start {
        return false;
    }

    let known_file = is_known_filename(basename);
    let has_extension = basename
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && is_whitelisted_extension(ext));
    known_file || has_extension
}

fn without_location(mut path: &str) -> &str {
    path = path.trim_end_matches(|ch| {
        matches!(
            ch,
            ',' | '，' | '、' | '。' | ';' | '；' | ')' | '）' | ']' | '】' | '}'
        )
    });
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let location = |s: &str| {
        digits(s)
            || s.split_once('-')
                .is_some_and(|(start, end)| digits(start) && digits(end))
    };
    if let Some((base, line)) = path.rsplit_once("#L")
        && digits(line)
    {
        return base;
    }
    for _ in 0..2 {
        if let Some((base, n)) = path.rsplit_once(':')
            && location(n)
        {
            path = base;
        } else {
            break;
        }
    }
    path
}

/// Never interpret URI schemes, network shares or device paths as local files.
pub(crate) fn literal(name: &str) -> Option<Arc<Path>> {
    let path = Path::new(name);
    let drive = cfg!(windows) && path.is_absolute() && name.as_bytes().get(1) == Some(&b':');
    if name.is_empty()
        || name.trim() != name
        || name.chars().any(char::is_control)
        || name.starts_with("//")
        || name.starts_with("/\\")
        || name.starts_with('\\')
        || (path.has_root() && !path.is_absolute())
        || name[if drive { 2 } else { 0 }..].contains(':')
        || name.starts_with("~/")
    {
        return None;
    }
    Some(Arc::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_destinations_are_local_and_code_paths_are_literal() {
        for target in [
            "https://example.org/src/lib.rs",
            "javascript:alert(1)",
            "ssh:user@example.org",
            "file://server/share/report.pdf",
            "//server/share",
            r"\\server\share",
            r"\\?\C:\tmp",
            "file%3Aevil",
            "%2F%2Fserver/share",
            "name%00.txt",
            "#anchor",
            "",
        ] {
            assert_eq!(markdown(target), None, "{target}");
        }
        for code in [
            "x + y",
            "cargo test",
            "foo::bar",
            "git diff src/lib.rs",
            "1.23",
            "https://example.org",
        ] {
            assert_eq!(inline(code), None, "{code}");
        }
        assert_eq!(
            markdown("docs/%E6%96%87%20a.pdf#page=2").as_deref(),
            Some(Path::new("docs/文 a.pdf"))
        );
        for (code, expected) in [
            ("docs/", "docs/"),
            ("src/main.rs:12:7", "src/main.rs"),
            ("src/lib.rs#L15", "src/lib.rs"),
            ("README.md", "README.md"),
            ("a%20b.md", "a%20b.md"),
            ("docs/文 件.md", "docs/文 件.md"),
        ] {
            assert_eq!(inline(code).as_deref(), Some(Path::new(expected)));
        }
    }

    #[test]
    fn inline_paths_reject_status_slugs_and_accept_explicit_shapes() {
        for code in [
            "reject/send_fail/timeout/mismatch/cycle_timeout/worker_fail",
            "a/b/c",
            "worker_fail",
            "!pulse.within_budget",
            "signal.timing.utc",
            "signal.timing.tick_10ms",
            "self.config.timeout",
            "foo.bar.baz",
            ".rs",
            ".json",
        ] {
            assert_eq!(inline(code), None, "{code}");
        }

        for code in [
            "src/Makefile",
            "src/worker.rs",
            "./worker",
            "../worker",
            "docs/",
            r"src\worker.rs",
            "clock/src/service.cpp:461-489、",
            ".gitignore",
            "README.MD",
            "design.kicad_pcb",
            "model.safetensors",
            "shader.wgsl",
            "infra.tf",
            "archive.tar.gz",
            "report.pdf",
            "image.PNG",
        ] {
            assert!(inline(code).is_some(), "{code}");
        }

        assert_eq!(
            inline("clock/src/service.cpp:461-489、").as_deref(),
            Some(Path::new("clock/src/service.cpp"))
        );
    }

    fn inline_targets(code: &str) -> Vec<(&str, String)> {
        inline_links(code)
            .into_iter()
            .map(|link| {
                (
                    &code[link.bytes],
                    link.target.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn inline_code_lists_link_each_path() {
        assert_eq!(
            inline_targets("scripts/install.sh、README.md、README.zh.md"),
            [
                ("scripts/install.sh", "scripts/install.sh".to_owned()),
                ("README.md", "README.md".to_owned()),
                ("README.zh.md", "README.zh.md".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("scripts/install.sh README.md"),
            [
                ("scripts/install.sh", "scripts/install.sh".to_owned()),
                ("README.md", "README.md".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("a/b.md|c/d.rs → e/f.toml"),
            [
                ("a/b.md", "a/b.md".to_owned()),
                ("c/d.rs", "c/d.rs".to_owned()),
                ("e/f.toml", "e/f.toml".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("src/main.rs:12, src/lib.rs:3-5"),
            [
                ("src/main.rs:12", "src/main.rs".to_owned()),
                ("src/lib.rs:3-5", "src/lib.rs".to_owned()),
            ]
        );
    }

    #[test]
    fn inline_code_links_a_whole_path_or_nothing() {
        for code in [
            "cargo run -p vela-tui",
            "a/b.md --verbose",
            "scripts/install.sh、待办",
            "foo=bar baz.md",
            "!pulse.md",
            "worker_fail",
        ] {
            assert!(inline_links(code).is_empty(), "{code}");
        }
        // 文件名里带空格或尾部标点时，整段仍是单个路径。
        assert_eq!(
            inline_targets("docs/文 件.md"),
            [("docs/文 件.md", "docs/文 件.md".to_owned())]
        );
        assert_eq!(
            inline_targets("clock/src/service.cpp:461-489、"),
            [(
                "clock/src/service.cpp:461-489、",
                "clock/src/service.cpp".to_owned()
            )]
        );
    }
}
