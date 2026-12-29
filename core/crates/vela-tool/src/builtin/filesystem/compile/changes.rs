//! Compile mutually exclusive edit modes. Only creation may omit a version.
use super::{Reason, checked_path, parse_error};
use serde::Deserialize;
use vela_protocol::JsonValue;
use vela_protocol::contracts::filesystem::{
    Change, EditOp, FilesystemOp, FilesystemStep, PatchRequest, Replacement, filesystem_path_key,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    id: Option<String>,
    path: String,
    version: Option<String>,
    content: Option<String>,
    edits: Option<Vec<Part>>,
    line: Option<usize>,
    column: Option<usize>,
    old_text: Option<String>,
    new_text: Option<String>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    occurrence: Option<usize>,
    ignore_trailing_whitespace: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    old_text: Option<String>,
    new_text: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    occurrence: Option<usize>,
    ignore_trailing_whitespace: Option<bool>,
}

const INVALID: &str = "invalid_edit: choose exactly one of content, edits, old_text/new_text, or start_line/end_line with new_text";

impl Part {
    fn compile(self) -> Result<EditOp, Reason> {
        let Self {
            old_text,
            new_text,
            start_line,
            end_line,
            occurrence,
            ignore_trailing_whitespace,
        } = self;
        if new_text.contains('\0') {
            return Err("invalid_text: NUL is forbidden".into());
        }
        match (old_text, start_line) {
            (Some(old_text), None)
                if end_line.is_none()
                    && occurrence != Some(0)
                    && !old_text.is_empty()
                    && !old_text.contains('\0') =>
            {
                Ok(EditOp::Patch(PatchRequest {
                    old_text,
                    new_text,
                    occurrence,
                    ignore_trailing_whitespace: ignore_trailing_whitespace.unwrap_or(false),
                }))
            }
            (None, Some(start))
                if start > 0
                    && end_line.is_none_or(|end| end >= start)
                    && occurrence.is_none()
                    && ignore_trailing_whitespace.is_none() =>
            {
                Ok(EditOp::Range {
                    start,
                    end: end_line.unwrap_or(start),
                    text: new_text,
                })
            }
            _ => Err(INVALID.into()),
        }
    }
}

fn change(input: Input) -> Result<Change, Reason> {
    let Input {
        line,
        column,
        content,
        edits,
        old_text,
        new_text,
        start_line,
        end_line,
        occurrence,
        ignore_trailing_whitespace,
        ..
    } = input;
    if content.is_some() || edits.is_some() {
        if line.is_some()
            || column.is_some()
            || old_text.is_some()
            || new_text.is_some()
            || start_line.is_some()
            || end_line.is_some()
            || occurrence.is_some()
            || ignore_trailing_whitespace.is_some()
        {
            return Err(INVALID.into());
        }
        return match (content, edits) {
            (Some(text), None) if !text.contains('\0') => Ok(Change::Content(text)),
            (None, Some(parts)) if (1..=64).contains(&parts.len()) => Ok(Change::Sequence(
                parts
                    .into_iter()
                    .map(Part::compile)
                    .collect::<Result<_, _>>()?,
            )),
            _ => Err(INVALID.into()),
        };
    }
    let single = Part {
        old_text,
        new_text: new_text.ok_or(INVALID)?,
        start_line,
        end_line,
        occurrence,
        ignore_trailing_whitespace,
    }
    .compile()?;
    if line.is_none() && column.is_none() {
        return Ok(Change::Sequence(vec![single]));
    }
    let EditOp::Patch(patch) = single else {
        return Err(INVALID.into());
    };
    let line = line.unwrap_or(0);
    let column = column.unwrap_or(1);
    if line == 0 || column == 0 || occurrence.is_some() || ignore_trailing_whitespace.is_some() {
        return Err("invalid_anchor: use positive coordinates and exact old_text".into());
    }
    Ok(Change::Anchor {
        line,
        column,
        old_text: patch.old_text,
        new_text: patch.new_text,
    })
}

pub(super) fn compile_replacement(
    raw: JsonValue,
    prior: &[FilesystemStep],
) -> Result<(String, FilesystemOp), Reason> {
    let mut input: Input = serde_json::from_value(raw)
        .map_err(|error| parse_error(&error, "invalid_edit: check fields and types"))?;
    let path = checked_path(std::mem::take(&mut input.path))?;
    if path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err("invalid_path: use a normalized working-directory-relative filename".into());
    }
    let id = std::mem::take(&mut input.id).unwrap_or_else(|| {
        let mut suffix = prior.len() + 1;
        loop {
            let candidate = format!("edit_{suffix}");
            if !prior.iter().any(|step| step.id == candidate) {
                break candidate;
            }
            suffix += 1;
        }
    });
    let has_content = input.content.is_some();
    let version = input.version.take();
    let change = change(input)?;
    if version.as_ref().is_none_or(|v| {
        v.len() != 32
            || !v
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) && (version.is_some() || !has_content)
    {
        return Err(
            "invalid_version: field 'version' must be the 32-character lowercase hex tag from files. Omit only to create".into(),
        );
    }
    let key = filesystem_path_key(std::path::Path::new(&path));
    for step in prior {
        let FilesystemOp::Replace(r) = &step.op else {
            return Err(INVALID.into());
        };
        let prior_key = filesystem_path_key(std::path::Path::new(&r.path));
        if r.path != path && (key.starts_with(&prior_key) || prior_key.starts_with(&key)) {
            return Err("conflicting_paths: avoid aliases and file/directory conflicts".into());
        }
        if r.path == path {
            if r.version != version {
                return Err("mixed_versions: files again and use one version per file".into());
            }
            if !matches!(r.change, Change::Anchor { .. })
                || !matches!(change, Change::Anchor { .. })
            {
                return Err(
                    "duplicate_path: use edits for ordered changes or only original anchors".into(),
                );
            }
        }
    }
    Ok((
        id,
        FilesystemOp::Replace(Replacement {
            path,
            version,
            change,
        }),
    ))
}
