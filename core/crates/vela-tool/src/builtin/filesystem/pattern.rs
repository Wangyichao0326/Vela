//! Reject invalid or expensive patterns before opening files. Never echo patterns in errors.
use vela_protocol::contracts::filesystem::SearchOptions;

pub(super) fn parse_glob(options: &SearchOptions) -> Result<Option<globset::Glob>, &'static str> {
    let Some(glob) = &options.glob else {
        return Ok(None);
    };
    if glob.is_empty() || glob.len() > 4096 || glob.contains('\0') {
        return Err("invalid_glob: use a nonempty pattern up to 4096 bytes");
    }
    globset::Glob::new(glob)
        .map(Some)
        .map_err(|_| "invalid_glob: check pattern syntax")
}

pub(super) fn compile_text(options: &SearchOptions) -> Result<Option<regex::Regex>, &'static str> {
    let Some(query) = &options.query else {
        return Ok(None);
    };
    let escaped;
    let pattern = if options.regex {
        query
    } else {
        escaped = regex::escape(query);
        &escaped
    };
    regex::RegexBuilder::new(pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(options.multiline)
        .size_limit(2 << 20)
        .dfa_size_limit(1 << 20)
        .build()
        .map(Some)
        .map_err(|_| "invalid_regex: check or simplify pattern")
}
