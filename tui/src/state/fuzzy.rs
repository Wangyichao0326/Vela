//! Path-aware fuzzy matching for `@` workspace file completion, backed by `nucleo-matcher`.
//!
//! Ranking is delegated to nucleo, which implements the fzf v2 model (Smith-Waterman alignment
//! with affine gaps over a character-class bonus matrix) instead of the hand-tuned constants this
//! module used to carry. Three configuration choices matter here:
//!
//! - [`Config::DEFAULT.match_paths`] treats `/` and `\` as word delimiters, so path segment starts
//!   earn the bonus users expect when typing a path.
//! - [`CaseMatching::Smart`] matches case-insensitively until the query itself contains an
//!   uppercase character.
//! - [`Normalization::Never`] leaves every character addressable rather than folding equivalents.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_segmentation::UnicodeSegmentation;

/// Reusable matcher for a single query.
///
/// A [`Matcher`] owns roughly 135 KiB of scratch space that nucleo reuses across calls, so one
/// instance serves a whole filter pass or popup frame instead of being rebuilt per candidate.
pub(crate) struct FileMatcher {
    query: String,
    matcher: Matcher,
    pattern: Pattern,
    buf: Vec<char>,
}

impl FileMatcher {
    /// Parses `query` for path-aware fuzzy matching, ignoring surrounding whitespace.
    pub(crate) fn new(query: &str) -> Self {
        let query = query.trim();
        Self {
            query: query.to_owned(),
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            pattern: Pattern::parse(query, CaseMatching::Smart, Normalization::Never),
            buf: Vec::new(),
        }
    }

    /// Scores `candidate`; `None` when the query does not match it at all.
    pub(crate) fn score(&mut self, candidate: &str) -> Option<u32> {
        let haystack = Utf32Str::new(candidate, &mut self.buf);
        self.pattern.score(haystack, &mut self.matcher)
    }

    /// Returns the matched grapheme ordinals of `candidate`, for highlighting.
    ///
    /// Empty when the query does not match, so callers paint the row plainly. This walks the
    /// candidate itself instead of reusing nucleo's indices: `nucleo-matcher` 0.3.1 reports byte
    /// offsets rather than grapheme ordinals when a non-ASCII candidate's graphemes all begin with
    /// an ASCII character, which is exactly how macOS stores decomposed accented filenames.
    /// Repainting on those indices would smear the highlight, so highlighting keeps its own
    /// score-free subsequence scan and only ranking is delegated.
    pub(crate) fn positions(&self, candidate: &str) -> Vec<u32> {
        let needle: Vec<char> = self.query.chars().map(to_lower).collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut positions = Vec::with_capacity(needle.len());
        let mut next = 0;
        for (idx, (_, grapheme)) in candidate.grapheme_indices(true).enumerate() {
            let Some(first) = grapheme.chars().next() else {
                continue;
            };
            if to_lower(first) == needle[next] {
                positions.push(u32::try_from(idx).unwrap_or(u32::MAX));
                next += 1;
                if next == needle.len() {
                    return positions;
                }
            }
        }
        Vec::new()
    }
}

fn to_lower(ch: char) -> char {
    ch.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Characters the renderer would paint as matched, walking graphemes like the popup does.
    fn painted(query: &str, text: &str) -> String {
        let positions = FileMatcher::new(query).positions(text);
        text.grapheme_indices(true)
            .enumerate()
            .filter(|(idx, _)| {
                positions
                    .binary_search(&u32::try_from(*idx).unwrap_or(u32::MAX))
                    .is_ok()
            })
            .map(|(_, (_, grapheme))| grapheme)
            .collect()
    }

    #[test]
    fn scores_subsequences_and_rejects_gaps() {
        assert!(FileMatcher::new("src/m").score("src/main.rs").is_some());
        assert!(FileMatcher::new("msr").score("src/main.rs").is_none());
        assert!(FileMatcher::new("src/x").score("src/main.rs").is_none());
    }

    #[test]
    fn prefers_basename_matches_over_scattered_ones() {
        let mut matcher = FileMatcher::new("main");
        let basename = matcher
            .score("core/crates/vela-model/src/main.rs")
            .unwrap_or_default();
        let scattered = matcher
            .score("src/marked_thing/index.rs")
            .unwrap_or_default();
        assert!(basename > scattered, "{basename} <= {scattered}");
    }

    #[test]
    fn smart_case_is_sensitive_only_for_uppercase_queries() {
        assert!(FileMatcher::new("main").score("MAIN.rs").is_some());
        assert!(FileMatcher::new("Main").score("main.rs").is_none());
    }

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(FileMatcher::new("").score("anything"), Some(0));
        assert_eq!(FileMatcher::new("").positions("anything").len(), 0);
    }

    #[test]
    fn paints_only_the_matched_units() {
        assert_eq!(painted("smr", "src/main.rs"), "smr");
        assert_eq!(painted("源码", "core/源码 文档.rs"), "源码");
        assert_eq!(painted("msr", "src/main.rs"), "");
    }

    #[test]
    fn paint_positions_line_up_across_multibyte_graphemes() {
        // A decomposed accent is one grapheme but two chars; painting must follow graphemes so the
        // combining mark travels with its base letter instead of splitting mid-cluster.
        let text = "cafe\u{301}/nai\u{308}ve.rs";
        assert_eq!(painted("caf", text), "caf");
        assert_eq!(painted("naive", text), "nai\u{308}ve");
    }
}
