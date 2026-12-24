//! Validate and normalize read instructions before authorization.
use super::super::{pattern, ranges::normalize_ranges};
use super::{Reason, checked_path, parse_error};
use serde::Deserialize;
use vela_protocol::JsonValue;
use vela_protocol::contracts::filesystem::{
    FilesystemOp, FilesystemStep, ListOptions, SearchOptions, SearchOutput,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    List {
        id: String,
        path: Option<String>,
        max_depth: Option<usize>,
        #[serde(default)]
        include_ignored: bool,
        #[serde(default)]
        subtree_counts: bool,
    },
    Search {
        id: String,
        path: Option<String>,
        query: Option<String>,
        glob: Option<String>,
        #[serde(default)]
        regex: bool,
        case_sensitive: Option<bool>,
        #[serde(default)]
        multiline: bool,
        #[serde(default)]
        include_ignored: bool,
        output: Option<SearchOutput>,
        max_matches: Option<usize>,
        #[serde(default)]
        context_before: usize,
        #[serde(default)]
        context_after: usize,
    },
    Read {
        id: String,
        path: String,
        ranges: Option<Vec<[usize; 2]>>,
        start_line: Option<usize>,
        end_line: Option<usize>,
        tail_lines: Option<usize>,
        max_lines: Option<usize>,
        max_bytes: Option<usize>,
    },
    Context {
        id: String,
        from: String,
        #[serde(default)]
        context: u8,
    },
}

fn validate(options: &SearchOptions) -> Result<(), Reason> {
    if let Some(q) = &options.query {
        if q.is_empty()
            || q.len() > 4096
            || q.contains('\0')
            || (!options.multiline && q.contains(['\n', '\r']))
        {
            return Err(
                "invalid_query: use 1 to 4096 bytes and enable multiline for line breaks".into(),
            );
        }
    } else {
        match options.output {
            SearchOutput::Count => {
                return Err(
                    "missing_query: output=count requires query to count content matches".into(),
                );
            }
            SearchOutput::Matches => {
                return Err("missing_query: output=matches requires query".into());
            }
            SearchOutput::Files if options.regex || options.multiline => {
                return Err("missing_query: regex and multiline apply only to query".into());
            }
            SearchOutput::Files => {}
        }
    }
    let context = options.context_before.max(options.context_after);
    if context > 0 && options.output != SearchOutput::Matches {
        return Err(
            "conflicting_context: context_before/context_after require output=matches".into(),
        );
    }
    if context > 100 {
        return Err("invalid_limit: use 0 to 100 lines for context_before/context_after".into());
    }
    if options.max_matches == 0 {
        return Err("invalid_limit: max_matches must be positive".into());
    }
    pattern::parse_glob(options)?;
    pattern::compile_text(options)?;
    Ok(())
}

pub(super) fn compile_step(
    raw: JsonValue,
    prior: &[FilesystemStep],
    remaining: &mut usize,
) -> Result<(String, FilesystemOp), Reason> {
    let input: Input = serde_json::from_value(raw).map_err(|error| {
        parse_error(
            &error,
            "invalid_operation: check operation name, fields and types",
        )
    })?;
    let root = |path: Option<String>| checked_path(path.unwrap_or_else(|| ".".into()));
    Ok(match input {
        Input::List {
            id,
            path,
            max_depth,
            include_ignored,
            subtree_counts,
        } => {
            let max_depth = max_depth.unwrap_or(2);
            if !(1..=48).contains(&max_depth) {
                return Err("invalid_depth: use 1 to 48".into());
            }
            (
                id,
                FilesystemOp::List {
                    path: root(path)?,
                    options: ListOptions {
                        max_depth,
                        include_ignored,
                        subtree_counts,
                    },
                },
            )
        }
        search @ Input::Search { .. } => return compile_search(search),
        read @ Input::Read { .. } => return compile_read(read, remaining),
        Input::Context { id, from, context } => {
            let search = prior
                .iter()
                .position(|s| s.id == from)
                .ok_or("invalid_reference: reference an earlier search")?;
            if !matches!(&prior[search].op,FilesystemOp::Search{options,..} if options.query.is_some())
            {
                return Err("wrong_reference_type: reference a text search".into());
            }
            if context > 20 {
                return Err("invalid_context: use 0 to 20 lines".into());
            }
            (id, FilesystemOp::Context { search, context })
        }
    })
}

fn compile_read(input: Input, remaining: &mut usize) -> Result<(String, FilesystemOp), Reason> {
    let Input::Read {
        id,
        path,
        ranges,
        start_line,
        end_line,
        tail_lines,
        max_lines,
        max_bytes,
    } = input
    else {
        return Err("invalid_read".into());
    };
    if tail_lines.is_some() && (ranges.is_some() || start_line.is_some() || end_line.is_some()) {
        return Err("conflicting_ranges: use tail_lines, ranges, or start_line/end_line".into());
    }
    if ranges.is_some() && (start_line.is_some() || end_line.is_some()) {
        return Err("conflicting_ranges: use ranges or start_line/end_line".into());
    }
    if max_lines == Some(0) || max_bytes == Some(0) || tail_lines == Some(0) {
        return Err("invalid_limit: use positive tail_lines, max_lines and max_bytes".into());
    }
    let ranges = if tail_lines.is_some() {
        *remaining = remaining
            .checked_sub(1)
            .ok_or("too_many_ranges: split plans at 64 ranges")?;
        Vec::new()
    } else {
        let raw = ranges
            .unwrap_or_else(|| vec![[start_line.unwrap_or(1), end_line.unwrap_or(usize::MAX)]]);
        *remaining = remaining
            .checked_sub(raw.len())
            .ok_or("too_many_ranges: split plans at 64 ranges")?;
        normalize_ranges(&raw)
            .map_err(|_| "invalid_ranges: provide nonempty pairs with 1 <= start <= end")?
    };
    Ok((
        id,
        FilesystemOp::Read {
            path: checked_path(path)?,
            ranges,
            tail_lines,
            max_lines: max_lines.unwrap_or(usize::MAX),
            max_bytes: max_bytes.unwrap_or(usize::MAX),
        },
    ))
}

fn compile_search(input: Input) -> Result<(String, FilesystemOp), Reason> {
    let Input::Search {
        id,
        path,
        query,
        glob,
        regex,
        case_sensitive,
        multiline,
        include_ignored,
        output,
        max_matches,
        context_before,
        context_after,
    } = input
    else {
        return Err("invalid_search".into());
    };
    let output = output.unwrap_or(if query.is_some() {
        SearchOutput::Matches
    } else {
        SearchOutput::Files
    });
    let case_sensitive = case_sensitive.unwrap_or_else(|| {
        query
            .as_ref()
            .is_some_and(|q| q.contains(char::is_uppercase))
    });
    let options = SearchOptions {
        query,
        glob,
        regex,
        case_sensitive,
        multiline,
        include_ignored,
        output,
        max_matches: max_matches.unwrap_or(usize::MAX),
        context_before,
        context_after,
    };
    validate(&options)?;
    Ok((
        id,
        FilesystemOp::Search {
            path: checked_path(path.unwrap_or_else(|| ".".into()))?,
            options,
        },
    ))
}
