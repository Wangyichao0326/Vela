//! Escaping and token scanning used for workspace file references.

use std::ops::Range;

pub(crate) fn decode_file_prefix(raw: &str) -> String {
    let mut prefix = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().copied().is_some_and(file_reference_escape) {
            prefix.extend(chars.next());
        } else {
            prefix.push(ch);
        }
    }
    prefix
}

pub(crate) fn escaped_reference(path: &str) -> String {
    let mut reference = String::from("@");
    for ch in path.chars() {
        if file_reference_escape(ch) {
            reference.push('\\');
        }
        reference.push(ch);
    }
    reference
}

pub(crate) fn file_reference_escape(ch: char) -> bool {
    ch == '\\' || (ch.is_whitespace() && !ch.is_control())
}

pub(crate) fn file_reference_ranges(
    text: &str,
    mut offset: usize,
) -> impl Iterator<Item = Range<usize>> + '_ {
    std::iter::from_fn(move || {
        while offset < text.len() {
            let remaining = &text[offset..];
            let start = offset + remaining.len() - remaining.trim_start().len();
            if start == text.len() {
                return None;
            }
            let token = &text[start..];
            let is_reference = token.starts_with('@');
            let len = if is_reference {
                file_reference_end(token)
            } else {
                token.find(char::is_whitespace).unwrap_or(token.len())
            };
            offset = start + len;
            if is_reference {
                return Some(start..offset);
            }
        }
        None
    })
}

pub(super) fn file_reference_end(token: &str) -> usize {
    let mut chars = token.char_indices().peekable();
    while let Some((byte, ch)) = chars.next() {
        if ch.is_whitespace() {
            return byte;
        }
        if ch == '\\'
            && chars
                .peek()
                .is_some_and(|&(_, next)| file_reference_escape(next))
        {
            chars.next();
        }
    }
    token.len()
}
