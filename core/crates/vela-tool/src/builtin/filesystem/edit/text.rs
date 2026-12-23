//! Line offsets for tolerant literal edits.
pub(super) const MAX_HINT_LOCATIONS: usize = 5;
pub(super) fn without_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}

/// Returns the byte offset where each 1-based line starts, excluding the empty line that a
/// trailing newline would otherwise introduce.
pub(super) fn line_starts(body: &str) -> Vec<usize> {
    if body.is_empty() {
        return Vec::new();
    }
    let mut starts = Vec::with_capacity(body.len() / 32 + 1);
    starts.push(0);
    for (index, byte) in body.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    if body.ends_with('\n') {
        starts.pop();
    }
    starts
}

pub(super) fn line_text<'a>(body: &'a str, starts: &[usize], index: usize) -> &'a str {
    let start = starts.get(index).copied().unwrap_or(body.len());
    let end = starts.get(index + 1).copied().unwrap_or(body.len());
    body.get(start..end).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_starts_skip_the_empty_line_after_a_trailing_newline() {
        assert_eq!(line_starts(""), Vec::<usize>::new());
        assert_eq!(line_starts("a"), vec![0]);
        assert_eq!(line_starts("a\n"), vec![0]);
        assert_eq!(line_starts("a\nb"), vec![0, 2]);
        assert_eq!(line_starts("a\nb\n"), vec![0, 2]);
        assert_eq!(line_starts("a\r\nb\r\n"), vec![0, 3]);
        assert_eq!(line_starts("\n\n"), vec![0, 1]);
    }

    #[test]
    fn line_text_and_offsets_stay_inside_the_body() {
        let body = "aa\nbb\ncc";
        let starts = line_starts(body);
        assert_eq!(line_text(body, &starts, 0), "aa\n");
        assert_eq!(line_text(body, &starts, 2), "cc");
        assert_eq!(line_text(body, &starts, 3), "");
    }

    #[test]
    fn without_line_ending_strips_one_break() {
        assert_eq!(without_line_ending("a\r\n"), "a");
        assert_eq!(without_line_ending("a\n"), "a");
        assert_eq!(without_line_ending("a"), "a");
        assert_eq!(without_line_ending("a\n\n"), "a\n");
    }
}
