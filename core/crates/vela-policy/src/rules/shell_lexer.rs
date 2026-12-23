//! Quote-aware shell lexer and structural segment splitter.

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellSegment {
    pub(crate) tokens: Vec<String>,
    pub(crate) redirect_paths: Vec<String>,
    pub(crate) writes_output: bool,
    // True when expressions or dialect-specific syntax make literal argument analysis unreliable.
    pub(crate) has_ambiguous_syntax: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LexItem {
    Word(String),
    Sep,
    AmbiguousSyntax,
    SafeMerge,
    RedirectPath(String),
    RedirectOperand { output: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    Unquoted,
    Single,
    Double,
}

/// Decomposes a raw command string into pipeline/list segments while rejecting escapes/redirections.
pub(crate) fn decompose_shell_command(command: &str) -> Result<Vec<ShellSegment>, String> {
    decompose(command, false)
}

/// Extracts available arguments from scripts, including file redirections.
pub(crate) fn decompose_workspace_shell(command: &str) -> Result<Vec<ShellSegment>, String> {
    decompose(command, true)
}

fn decompose(command: &str, workspace_scan: bool) -> Result<Vec<ShellSegment>, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("empty shell command".to_owned());
    }
    let raw_items = ShellLexer::new(trimmed, workspace_scan).run()?;
    split_into_segments(&raw_items, workspace_scan)
}

struct ShellLexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    idx: usize,
    cur: String,
    has_word: bool,
    quote: QuoteState,
    items: Vec<LexItem>,
    workspace_scan: bool,
}

impl<'a> ShellLexer<'a> {
    fn new(input: &'a str, workspace_scan: bool) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            idx: 0,
            cur: String::new(),
            has_word: false,
            quote: QuoteState::Unquoted,
            items: Vec::new(),
            workspace_scan,
        }
    }

    fn run(mut self) -> Result<Vec<LexItem>, String> {
        while self.idx < self.bytes.len() {
            match self.quote {
                QuoteState::Single => self.step_single()?,
                QuoteState::Double => self.step_double()?,
                QuoteState::Unquoted => self.step_unquoted()?,
            }
        }
        if self.quote != QuoteState::Unquoted {
            if !self.workspace_scan {
                return Err("unclosed quote in shell command".to_owned());
            }
            self.items.push(LexItem::AmbiguousSyntax);
        }
        self.flush_word();
        Ok(self.items)
    }

    fn step_single(&mut self) -> Result<(), String> {
        if self.bytes[self.idx] == b'\'' {
            self.quote = QuoteState::Unquoted;
            self.idx += 1;
        } else {
            let ch = self.next_char()?;
            self.cur.push(ch);
        }
        Ok(())
    }

    fn step_double(&mut self) -> Result<(), String> {
        match self.bytes[self.idx] {
            b'"' => {
                self.quote = QuoteState::Unquoted;
                self.idx += 1;
            }
            b'\\' if !cfg!(windows) && self.idx + 1 < self.bytes.len() => {
                self.idx += 1;
                let ch = self.next_char()?;
                self.cur.push(ch);
            }
            b'`' | b'$' if !self.workspace_scan => {
                return Err("shell variable or command substitution requires approval".to_owned());
            }
            b'$' | b'`' => {
                self.items.push(LexItem::AmbiguousSyntax);
                let ch = self.next_char()?;
                self.cur.push(ch);
            }
            _ => {
                let ch = self.next_char()?;
                self.cur.push(ch);
            }
        }
        Ok(())
    }

    fn step_unquoted(&mut self) -> Result<(), String> {
        let rest = &self.input[self.idx..];
        match self.bytes[self.idx] {
            b'\n' | b'\r' if !self.workspace_scan => {
                return Err("multi-line shell scripts require approval".to_owned());
            }
            b'`' | b'$' if !self.workspace_scan => {
                return Err("shell expansion or substitution requires approval".to_owned());
            }
            b'\'' => {
                self.quote = QuoteState::Single;
                self.has_word = true;
                self.idx += 1;
            }
            b'"' => {
                self.quote = QuoteState::Double;
                self.has_word = true;
                self.idx += 1;
            }
            b'\\' if !cfg!(windows) && self.idx + 1 < self.bytes.len() => {
                self.idx += 1;
                let ch = self.next_char()?;
                self.cur.push(ch);
                self.has_word = true;
            }
            b' ' | b'\t' => {
                self.flush_word();
                self.idx += 1;
            }
            b'&' if rest.starts_with("&&") => {
                self.flush_word();
                self.items.push(LexItem::Sep);
                self.idx += 2;
            }
            b'&' if !self.workspace_scan => {
                return Err("background or `&` redirection requires approval".to_owned());
            }
            b';' | b'\n' | b'\r' | b'&' => {
                self.flush_word();
                self.items.push(LexItem::Sep);
                self.idx += 1;
            }
            b'|' => {
                self.flush_word();
                self.items.push(LexItem::Sep);
                self.idx += if rest.starts_with("||") { 2 } else { 1 };
            }
            b'<' | b'>' if self.workspace_scan => {
                self.lex_workspace_redirect(0);
            }
            b'>' => {
                let step = self.lex_output_redirect(rest)?;
                self.idx += step;
            }
            b'<' => self.lex_input_redirect()?,
            b'0'..=b'9' | b'*'
                if self.workspace_scan
                    && !self.has_word
                    && rest.as_bytes().get(1) == Some(&b'>') =>
            {
                self.lex_workspace_redirect(1);
            }
            b'1' | b'2' if !self.has_word && (rest.starts_with("1>") || rest.starts_with("2>")) => {
                let step = lex_fd_output_redirect(rest, &mut self.items)?;
                self.idx += step;
            }
            _ => {
                let ch = self.next_char()?;
                if matches!(ch, '(' | ')' | '{' | '}' | '$' | '`')
                    || (cfg!(windows) && matches!(ch, '@' | ',' | '#' | '[' | ']'))
                {
                    self.items.push(LexItem::AmbiguousSyntax);
                }
                self.cur.push(ch);
                self.has_word = true;
            }
        }
        Ok(())
    }

    fn lex_workspace_redirect(&mut self, fd_len: usize) {
        self.flush_word();
        let rest = &self.input[self.idx + fd_len..];
        if let Some(len) = match_null_redirect(rest) {
            self.idx += fd_len + len;
            return;
        }
        if let Some(target) = rest.strip_prefix(">&").or_else(|| rest.strip_prefix("<&")) {
            let len = target
                .bytes()
                .take_while(|byte| byte.is_ascii_digit() || *byte == b'-')
                .count();
            if len == 0 {
                self.items.push(LexItem::RedirectOperand { output: true });
            }
            self.idx += fd_len + 2 + len;
            return;
        }
        let operator = self.bytes[self.idx + fd_len];
        self.idx += fd_len + rest.bytes().take_while(|byte| *byte == operator).count();
        self.items.push(LexItem::RedirectOperand {
            output: operator == b'>',
        });
    }

    fn lex_output_redirect(&mut self, rest: &str) -> Result<usize, String> {
        if rest.starts_with(">(") {
            return Err("process substitution `>(...)` requires approval".to_owned());
        }
        if let Some(len) = match_null_redirect(rest) {
            self.flush_word();
            self.items.push(LexItem::SafeMerge);
            return Ok(len);
        }
        Err("shell output redirection requires approval".to_owned())
    }

    fn lex_input_redirect(&mut self) -> Result<(), String> {
        let rest = &self.input[self.idx..];
        if rest.starts_with("<(") || rest.starts_with("<<") || rest.starts_with("<>") {
            return Err("shell input substitution/heredoc requires approval".to_owned());
        }
        self.flush_word();
        self.idx += 1;
        while self.idx < self.bytes.len() && matches!(self.bytes[self.idx], b' ' | b'\t') {
            self.idx += 1;
        }
        let mut path_word = String::new();
        while self.idx < self.bytes.len()
            && !matches!(
                self.bytes[self.idx],
                b' ' | b'\t' | b';' | b'|' | b'&' | b'>' | b'<'
            )
        {
            let ch = self.next_char()?;
            path_word.push(ch);
        }
        if path_word.is_empty() {
            return Err("incomplete input redirection".to_owned());
        }
        self.items.push(LexItem::RedirectPath(path_word));
        Ok(())
    }

    fn flush_word(&mut self) {
        if self.has_word {
            self.items
                .push(LexItem::Word(std::mem::take(&mut self.cur)));
            self.has_word = false;
        }
    }

    fn next_char(&mut self) -> Result<char, String> {
        let Some(ch) = self.input[self.idx..].chars().next() else {
            return Err("unexpected end of shell command".to_owned());
        };
        if cfg!(windows)
            && (matches!(
                ch,
                '\u{2018}'..='\u{201f}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            ) || (ch.is_whitespace() && !matches!(ch, ' ' | '\t' | '\r' | '\n')))
        {
            self.items.push(LexItem::AmbiguousSyntax);
        }
        self.idx += ch.len_utf8();
        Ok(ch)
    }
}

fn lex_fd_output_redirect(rest: &str, items: &mut Vec<LexItem>) -> Result<usize, String> {
    if rest.starts_with("2>&1") || rest.starts_with("1>&2") {
        items.push(LexItem::SafeMerge);
        return Ok(4);
    }
    if let Some(len) = match_null_redirect(&rest[1..]) {
        items.push(LexItem::SafeMerge);
        return Ok(1 + len);
    }
    Err("shell output redirection requires approval".to_owned())
}

fn match_null_redirect(rest: &str) -> Option<usize> {
    let operand = rest.strip_prefix(">>").or_else(|| rest.strip_prefix('>'))?;
    let trimmed = operand.trim_start_matches([' ', '\t']);
    let target = if cfg!(windows) { "$null" } else { "/dev/null" };
    let prefix = trimmed.get(..target.len())?;
    if !(prefix == target || (cfg!(windows) && prefix.eq_ignore_ascii_case(target))) {
        return None;
    }
    let len = rest.len() - trimmed.len() + target.len();
    let next = rest.as_bytes().get(len).copied();
    let is_delim = next.is_none_or(|b| matches!(b, b' ' | b'\t' | b';' | b'|' | b'&'));
    is_delim.then_some(len)
}

fn split_into_segments(
    items: &[LexItem],
    workspace_scan: bool,
) -> Result<Vec<ShellSegment>, String> {
    let mut segments = Vec::new();
    let mut tokens = Vec::new();
    let mut redirect_paths = Vec::new();
    let mut redirect_operand = false;
    let mut writes_output = false;
    let mut has_ambiguous_syntax = false;

    for item in items {
        match item {
            LexItem::Word(w) if redirect_operand => {
                redirect_paths.push(w.clone());
                redirect_operand = false;
            }
            LexItem::Word(w) => tokens.push(w.clone()),
            LexItem::SafeMerge => {}
            LexItem::AmbiguousSyntax => has_ambiguous_syntax = true,
            LexItem::RedirectPath(p) => redirect_paths.push(p.clone()),
            LexItem::RedirectOperand { output } => {
                writes_output |= output;
                redirect_operand = true;
            }
            LexItem::Sep => {
                if !workspace_scan && tokens.is_empty() {
                    return Err("empty command segment in shell list".to_owned());
                }
                if !tokens.is_empty() || !redirect_paths.is_empty() {
                    segments.push(ShellSegment {
                        tokens: std::mem::take(&mut tokens),
                        redirect_paths: std::mem::take(&mut redirect_paths),
                        writes_output,
                        has_ambiguous_syntax: has_ambiguous_syntax || redirect_operand,
                    });
                }
                redirect_operand = false;
                writes_output = false;
                has_ambiguous_syntax = false;
            }
        }
    }

    if !workspace_scan && tokens.is_empty() {
        return Err("trailing operator or empty shell command".to_owned());
    }
    if !tokens.is_empty() || !redirect_paths.is_empty() {
        segments.push(ShellSegment {
            tokens,
            redirect_paths,
            writes_output,
            has_ambiguous_syntax: has_ambiguous_syntax || redirect_operand,
        });
    }
    Ok(segments)
}
