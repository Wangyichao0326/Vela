//! Finds the current shell word without interpreting or executing the command.

use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Target {
    Command,
    Argument,
    Path,
    Directory,
}

pub(super) struct CompletionWord<'a> {
    pub(super) range: Range<usize>,
    pub(super) prefix: String,
    pub(super) raw_prefix: &'a str,
    pub(super) fallback: Target,
    #[cfg(unix)]
    pub(super) target: Target,
    #[cfg(unix)]
    pub(super) line: &'a str,
    #[cfg(unix)]
    pub(super) words: Vec<&'a str>,
}

impl<'a> CompletionWord<'a> {
    pub(super) fn at_cursor(draft: &'a str, cursor: usize) -> Option<Self> {
        let body = draft.strip_prefix('!')?;
        let cursor = cursor.checked_sub(1)?;
        if !body.is_char_boundary(cursor) {
            return None;
        }
        let mut start = 0;
        let mut words = Vec::new();
        let mut redirection = false;
        while start < cursor {
            let rest = &body[start..];
            if rest.starts_with('#') {
                let end = rest.find('\n')? + start;
                if cursor <= end {
                    return None;
                }
                start = end;
                continue;
            }
            if rest.starts_with("&>") && start + 1 < cursor {
                start += 2;
                redirection = true;
                continue;
            }
            if let Some(ch) = rest.chars().next().filter(|&ch| is_separator(ch)) {
                start += ch.len_utf8();
                if "|&;\n()".contains(ch) {
                    words.clear();
                    redirection = false;
                } else if "<>".contains(ch) {
                    redirection = true;
                }
                continue;
            }
            let (len, _) = read_word(rest);
            let end = start + len;
            if cursor <= end {
                return Some(Self::new(body, start..end, cursor, &words, redirection));
            }
            let redirect_fd = body[end..].starts_with(['<', '>'])
                && rest[..len].bytes().all(|ch| ch.is_ascii_digit());
            if !(redirection || redirect_fd) {
                words.push((start, &body[start..end]));
            }
            redirection = false;
            start = end;
        }
        let (len, _) = read_word(&body[cursor..]);
        Some(Self::new(
            body,
            cursor..cursor + len,
            cursor,
            &words,
            redirection,
        ))
    }

    fn new(
        body: &'a str,
        token: Range<usize>,
        cursor: usize,
        words: &[(usize, &'a str)],
        redirection: bool,
    ) -> Self {
        let raw_prefix = &body[token.start..cursor];
        let (_, prefix) = read_word(raw_prefix);
        let command_index = words
            .iter()
            .position(|(_, word)| !command_prefix(word))
            .unwrap_or(words.len());
        let words = &words[command_index..];
        let target = if redirection {
            Target::Path
        } else {
            match words.first().map(|(_, word)| read_word(word).1).as_deref() {
                None => Target::Command,
                Some("cd") if !prefix.starts_with('-') => Target::Directory,
                _ => Target::Argument,
            }
        };
        let fallback = if target == Target::Argument
            && words.len() == 1
            && words
                .first()
                .is_some_and(|(_, command)| matches!(*command, "sudo" | "doas"))
            && !prefix.starts_with('-')
        {
            Target::Command
        } else {
            target
        };
        #[cfg(unix)]
        let (line, words) = {
            let line_start = words.first().map_or(token.start, |(start, _)| *start);
            let line = &body[line_start..cursor];
            let mut words: Vec<_> = words.iter().map(|(_, word)| *word).collect();
            words.push(raw_prefix);
            (line, words)
        };
        Self {
            range: token.start + 1..token.end + 1,
            prefix,
            raw_prefix,
            fallback,
            #[cfg(unix)]
            target,
            #[cfg(unix)]
            line,
            #[cfg(unix)]
            words,
        }
    }
}

fn command_prefix(word: &str) -> bool {
    if matches!(word, "command" | "exec" | "env" | "time" | "!") {
        return true;
    }
    word.split_once('=').is_some_and(|(name, _)| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|ch| ch == b'_' || ch.is_ascii_alphabetic())
            && bytes.all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
    })
}

fn is_separator(ch: char) -> bool {
    ch.is_whitespace() || "|&;()<>".contains(ch)
}

pub(in crate::state::local_exec) fn read_word(text: &str) -> (usize, String) {
    read_word_with_escape(text, super::super::shell::Shell::detect().word_escape())
}

pub(in crate::state::local_exec) fn read_word_with_escape(
    text: &str,
    escape: Option<char>,
) -> (usize, String) {
    let mut value = String::new();
    let mut quote = None;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if quote.is_none() && is_separator(ch) {
            return (idx, value);
        }
        if Some(ch) == quote {
            if ch == '\''
                && escape == Some('`')
                && chars.next_if(|&(_, next)| next == '\'').is_some()
            {
                value.push(ch);
            } else {
                quote = None;
            }
        } else if quote.is_none() && (ch == '"' || (escape.is_some() && ch == '\'')) {
            quote = Some(ch);
        } else if Some(ch) == escape && quote != Some('\'') {
            if let Some((_, next)) = chars.next() {
                if ch == '\\' && quote == Some('"') && !"$`\"\\\n".contains(next) {
                    value.push(ch);
                }
                if next != '\n' {
                    value.push(next);
                }
            }
        } else {
            value.push(ch);
        }
    }
    (text.len(), value)
}
