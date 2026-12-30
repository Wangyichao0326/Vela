//! Locating `old_text` inside a body: exact and whitespace-tolerant matching, occurrence
//! selection, and the diagnostics that explain a miss.

use super::text::{MAX_HINT_LOCATIONS, line_starts, line_text, without_line_ending};
use std::ops::Range;
/// Keep only the locations that can appear in a diagnostic. Line numbers are computed
/// for these or for the selected match, independent of the total number of matches.
#[derive(Default)]
pub(super) struct Matches {
    count: usize,
    hints: Vec<Range<usize>>,
    selected: Option<Range<usize>>,
}

impl Matches {
    pub(super) fn collect(
        spans: impl Iterator<Item = Range<usize>>,
        occurrence: Option<usize>,
    ) -> Self {
        let mut matches = Self::default();
        let mut previous_end = 0;
        for span in spans {
            // Match the non-overlapping occurrence numbering of str::match_indices.
            if span.start < previous_end {
                continue;
            }
            previous_end = span.end;
            matches.count += 1;
            if occurrence == Some(matches.count) {
                matches.selected = Some(span);
                break;
            }
            if matches.hints.len() < MAX_HINT_LOCATIONS {
                matches.hints.push(span);
            }
        }
        matches
    }

    pub(super) fn resolve(
        mut self,
        body: &str,
        needle: &str,
        occurrence: Option<usize>,
    ) -> Result<Range<usize>, String> {
        if let Some(span) = self.selected {
            return Ok(span);
        }
        if self.count == 0 {
            return Err(diagnose_miss(body, needle));
        }
        if occurrence.is_some() {
            return Err(format!("occurrence_out_of_range count={}", self.count));
        }
        if self.count > 1 {
            let lines = self
                .hints
                .iter()
                .map(|s| {
                    (memchr::memchr_iter(b'\n', &body.as_bytes()[..s.start]).count() + 1)
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join(",");
            return Err(format!("ambiguous_snippet lines={lines} use occurrence"));
        }
        self.hints.pop().ok_or_else(|| diagnose_miss(body, needle))
    }
}

/// Explain a miss when the block is present but not as written, so the model can repair the
/// call without scanning the whole file again.
fn diagnose_miss(body: &str, needle: &str) -> String {
    if let Some(line) = whitespace_only_line(body, needle) {
        return format!("snippet_not_found (whitespace differs at line {line})");
    }
    if let Some(line) = first_line(body, needle) {
        return format!("snippet_not_found (first line at {line}, rest differs)");
    }
    "snippet_not_found".to_owned()
}

/// 1-based start line of a block that matches once leading and trailing whitespace per line
/// is ignored. Whitespace-only snippets stay literal elsewhere and are not diagnosed here.
fn whitespace_only_line(body: &str, needle: &str) -> Option<usize> {
    if needle.trim().is_empty() {
        return None;
    }
    let mut expected: Vec<&str> = needle.split('\n').map(str::trim).collect();
    // A final newline in the snippet ends the last line; it is not an extra empty line.
    if expected.len() > 1 && expected.last() == Some(&"") {
        expected.pop();
    }
    let starts = line_starts(body);
    let lines: Vec<&str> = (0..starts.len())
        .map(|index| without_line_ending(line_text(body, &starts, index)).trim())
        .collect();
    lines
        .windows(expected.len())
        .position(|window| window == expected.as_slice())
        .map(|index| index + 1)
}

/// 1-based line where the snippet's first non-empty line appears verbatim.
fn first_line(body: &str, needle: &str) -> Option<usize> {
    let first = needle
        .split('\n')
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let starts = line_starts(body);
    (0..starts.len())
        .find(|&index| without_line_ending(line_text(body, &starts, index)).trim() == first)
        .map(|index| index + 1)
}

pub(super) fn tolerant_matches(body: &str, old_text: &str, occurrence: Option<usize>) -> Matches {
    let mut lines = old_text.split('\n');
    let first = lines.next().unwrap_or_default();
    let Some(last) = lines.next_back() else {
        let mut offset = 0;
        let spans = body.split_inclusive('\n').flat_map(|line| {
            let start = offset;
            offset += line.len();
            inline_matches(line, old_text).map(move |span| start + span.start..start + span.end)
        });
        return Matches::collect(spans, occurrence);
    };

    let starts = line_starts(body);
    let middle: Vec<_> = lines.map(str::trim_end).collect();
    let spans = starts.iter().enumerate().filter_map(|(index, &offset)| {
        let first_line = line_text(body, &starts, index);
        let content = without_line_ending(first_line);
        if !first_line.ends_with('\n') {
            return None;
        }
        let first = first.strip_suffix('\r').unwrap_or(first);
        let prefix = content
            .strip_suffix(first)
            .or_else(|| content.trim_end().strip_suffix(first.trim_end()))?;
        for (n, &expected) in middle.iter().enumerate() {
            let line = line_text(body, &starts, index + n + 1);
            if !line.ends_with('\n') || line.trim_end() != expected {
                return None;
            }
        }
        let last_index = index + middle.len() + 1;
        let last_start = starts.get(last_index).copied().unwrap_or(body.len());
        let final_line = line_text(body, &starts, last_index);
        let final_content = without_line_ending(final_line);
        let matched = if final_line.starts_with(last) {
            last.len()
        } else if !final_content.is_empty() && final_content.trim_end() == last.trim_end() {
            final_content.len()
        } else {
            return None;
        };
        Some(offset + prefix.len()..last_start + matched)
    });
    Matches::collect(spans, occurrence)
}

/// Alongside exact inline matches, accept a differing amount of explicitly requested
/// whitespace at the end of the line. A whitespace-only snippet remains literal.
fn inline_matches<'a>(line: &'a str, needle: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    let literal = line
        .match_indices(needle)
        .map(|(start, text)| start..start + text.len());
    let content = without_line_ending(line);
    let trimmed = needle.trim_end();
    let suffix = if trimmed.is_empty() || trimmed.len() == needle.len() {
        None
    } else {
        content.trim_end().strip_suffix(trimmed).and_then(|prefix| {
            let start = prefix.len();
            (!line[start..].starts_with(needle)).then_some(start..content.len())
        })
    };
    literal.chain(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal_matches(body: &str, needle: &str, occurrence: Option<usize>) -> Matches {
        Matches::collect(
            body.match_indices(needle)
                .map(|(start, text)| start..start + text.len()),
            occurrence,
        )
    }

    #[test]
    fn snippet_misses_name_the_line_worth_looking_at() {
        let body = "line one\n    indented line\ntail\n";
        // Leading whitespace differs, so exact and tolerant matching both fail.
        assert_eq!(
            diagnose_miss(body, "      indented line"),
            "snippet_not_found (whitespace differs at line 2)"
        );
        // The block's first line is present; later lines drifted beyond whitespace.
        assert_eq!(
            diagnose_miss(body, "line one\nwrong tail"),
            "snippet_not_found (first line at 1, rest differs)"
        );
        // Nothing to point at stays a bare miss.
        assert_eq!(diagnose_miss(body, "nowhere"), "snippet_not_found");
        // Whitespace-only snippets stay literal and get no whitespace diagnosis.
        assert_eq!(diagnose_miss(body, "   "), "snippet_not_found");
    }

    #[test]
    fn exact_matches_number_like_match_indices() {
        let matches = literal_matches("a\na\na\na", "a\na", None);
        assert_eq!(matches.count, 2);
        assert_eq!(matches.hints, vec![0..3, 4..7]);
        assert_eq!(matches.selected, None);
    }

    #[test]
    fn selection_stops_at_the_requested_occurrence() {
        let matches = literal_matches("x x x", "x", Some(2));
        assert_eq!(matches.count, 2);
        assert_eq!(matches.selected, Some(2..3));
        assert_eq!(matches.hints, vec![0..1]);
    }

    #[test]
    fn hints_are_capped_but_the_count_is_not() {
        let total = MAX_HINT_LOCATIONS + 7;
        let body = "x ".repeat(total);
        let matches = literal_matches(&body, "x", None);
        assert_eq!(matches.count, total);
        assert_eq!(matches.hints.len(), MAX_HINT_LOCATIONS);
    }

    #[test]
    fn an_occurrence_past_the_end_selects_nothing() {
        let matches = literal_matches("x x", "x", Some(5));
        assert_eq!(matches.count, 2);
        assert_eq!(matches.selected, None);
    }

    #[test]
    fn tolerant_matching_ignores_trailing_whitespace() {
        let matches = tolerant_matches("beta   \ngamma\n", "beta", None);
        assert_eq!(matches.count, 1);
        assert_eq!(matches.hints, vec![0..4]);

        // The span swallows the drifted padding plus the line break it covers.
        let matches = tolerant_matches("beta   \ngamma\n", "beta\ngamma", None);
        assert_eq!(matches.count, 1);
        assert_eq!(matches.hints, vec![0..13]);
    }

    #[test]
    fn tolerant_matching_keeps_whitespace_only_needles_literal() {
        let matches = tolerant_matches("a b", " ", None);
        assert_eq!(matches.count, 1);
        assert_eq!(matches.hints, vec![1..2]);
        assert_eq!(tolerant_matches("ab", " ", None).count, 0);
    }

    #[test]
    fn tolerant_matching_bridges_crlf_and_lf() {
        let matches = tolerant_matches("a1\r\na2\r\na3\r\n", "a1\na2", None);
        assert_eq!(matches.count, 1);
        assert_eq!(matches.hints, vec![0..6]);
    }

    #[test]
    fn tolerant_matching_reads_a_file_without_a_trailing_newline() {
        let matches = tolerant_matches("x\ny", "y", None);
        assert_eq!(matches.count, 1);
        assert_eq!(matches.hints, vec![2..3]);
        assert_eq!(tolerant_matches("x\ny", "x\ny\nz", None).count, 0);
    }
}
