//! Preserve newline conventions when editing existing files.

use std::borrow::Cow;

/// Bytes sampled from an existing file when sniffing its line-ending convention.
const LINE_ENDING_SNIFF_BYTES: usize = 8 * 1024;

/// Line-ending convention an existing file already uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
}

/// The convention `body` mostly uses, or `None` when it holds no line break at all.
fn dominant_line_ending(body: &str) -> Option<LineEnding> {
    let bytes = body.as_bytes();
    let mut crlf = 0_usize;
    let mut lf = 0_usize;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'\n' {
            continue;
        }
        if index > 0 && bytes[index - 1] == b'\r' {
            crlf += 1;
        } else {
            lf += 1;
        }
    }
    match (crlf, lf) {
        (0, 0) => None,
        (crlf, lf) if crlf > lf => Some(LineEnding::Crlf),
        _ => Some(LineEnding::Lf),
    }
}

/// Rewrite `text` so every line break matches `ending`, borrowing when it already does.
fn normalize_line_endings(text: &str, ending: LineEnding) -> Cow<'_, str> {
    match ending {
        LineEnding::Lf => {
            if text.contains("\r\n") {
                Cow::Owned(text.replace("\r\n", "\n"))
            } else {
                Cow::Borrowed(text)
            }
        }
        LineEnding::Crlf => {
            if has_bare_lf(text) {
                Cow::Owned(with_crlf(text))
            } else {
                Cow::Borrowed(text)
            }
        }
    }
}

fn has_bare_lf(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(index, &byte)| byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r'))
}

fn with_crlf(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    for (index, ch) in text.char_indices() {
        if ch == '\n' && (index == 0 || bytes[index - 1] != b'\r') {
            out.push('\r');
        }
        out.push(ch);
    }
    out
}

/// Make a full-file rewrite speak the same line ending as the file it replaces.
pub(super) fn adopt_existing_line_endings(original: Option<&[u8]>, body: String) -> String {
    let ending = original.and_then(|bytes| {
        let sample = &bytes[..bytes.len().min(LINE_ENDING_SNIFF_BYTES)];
        dominant_line_ending(&String::from_utf8_lossy(sample))
    });
    match ending.map(|ending| normalize_line_endings(&body, ending)) {
        Some(Cow::Owned(normalized)) => normalized,
        _ => body,
    }
}

/// Reads render text with LF separators. Reconstruct a literal multiline match only
/// when the underlying file consistently uses CRLF. Mixed endings stay byte-exact.
pub(super) fn match_text<'a>(original: &str, snippet: &'a str) -> Cow<'a, str> {
    if has_bare_lf(snippet) && original.contains("\r\n") && !has_bare_lf(original) {
        Cow::Owned(with_crlf(snippet))
    } else {
        Cow::Borrowed(snippet)
    }
}

pub(super) fn normalize_replacement<'a>(original: &str, replacement: &'a str) -> Cow<'a, str> {
    match dominant_line_ending(original) {
        Some(ending) => normalize_line_endings(replacement, ending),
        None => Cow::Borrowed(replacement),
    }
}

/// The caller validates byte offsets against the original text before replacing a span.
pub(super) fn replace_span(
    body: &mut String,
    original: &str,
    span: std::ops::Range<usize>,
    new_text: &str,
) {
    body.replace_range(span, &normalize_replacement(original, new_text));
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn exact_matches_keep_mixed_endings_literal() {
        assert_eq!(match_text("a\r\nb\nc", "a\nb"), "a\nb");
        assert_eq!(match_text("a\r\nb\r\nc", "a\nb"), "a\r\nb");
        assert_eq!(match_text("a\r\nb\r\nc", "a\r\nb"), "a\r\nb");
    }

    #[test]
    fn full_and_partial_edits_preserve_existing_crlf() {
        let original = "one\r\ntwo\r\n";
        let rewritten =
            adopt_existing_line_endings(Some(original.as_bytes()), "a\nb\ntwo\n".into());
        let mut edited = original.to_owned();
        replace_span(&mut edited, original, 0..3, "a\nb");
        assert_eq!(rewritten, "a\r\nb\r\ntwo\r\n");
        assert_eq!(edited, rewritten);
    }

    #[test]
    fn dominant_line_ending_follows_the_majority() {
        assert_eq!(dominant_line_ending(""), None);
        assert_eq!(dominant_line_ending("no breaks"), None);
        assert_eq!(dominant_line_ending("a\nb\n"), Some(LineEnding::Lf));
        assert_eq!(dominant_line_ending("a\r\nb\r\n"), Some(LineEnding::Crlf));
        // Mixed files follow the majority, and a tie falls back to LF.
        assert_eq!(
            dominant_line_ending("a\r\nb\nc\r\n"),
            Some(LineEnding::Crlf)
        );
        assert_eq!(dominant_line_ending("a\nb\nc\r\n"), Some(LineEnding::Lf));
        assert_eq!(dominant_line_ending("a\r\nb\n"), Some(LineEnding::Lf));
    }

    #[test]
    fn normalize_line_endings_borrows_when_nothing_changes() {
        assert!(matches!(
            normalize_line_endings("a\nb", LineEnding::Lf),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            normalize_line_endings("a\r\nb", LineEnding::Crlf),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            normalize_line_endings("a\r\nb", LineEnding::Lf).as_ref(),
            "a\nb"
        );
        assert_eq!(
            normalize_line_endings("a\nb", LineEnding::Crlf).as_ref(),
            "a\r\nb"
        );
        // A lone CRLF inside an LF body is still normalised away.
        assert_eq!(
            normalize_line_endings("a\nb\r\nc", LineEnding::Lf).as_ref(),
            "a\nb\nc"
        );
    }

    #[test]
    fn bare_lf_detection_ignores_crlf() {
        assert!(!has_bare_lf("a\r\nb"));
        assert!(has_bare_lf("a\nb"));
        assert!(has_bare_lf("\n"));
        assert!(!has_bare_lf("ab"));
        assert!(has_bare_lf("\r\n\n"));
    }

    #[test]
    fn with_crlf_converts_only_bare_lf() {
        assert_eq!(with_crlf("\n"), "\r\n");
        assert_eq!(with_crlf("a\r\nb\n"), "a\r\nb\r\n");
        assert_eq!(with_crlf("a"), "a");
        assert_eq!(with_crlf("你\n它"), "你\r\n它");
    }
}
