//! Compiler for files and edit plans. It never touches the filesystem or invokes a tool.

use std::io::{self, Write};

use vela_protocol::contracts::filesystem::{
    CompileFilesystem, FilesystemOp, FilesystemPlan, FilesystemStep, ListOptions, SearchOptions,
    SearchOutput, edit_enabled, stale_filesystem,
};
use vela_protocol::{JsonValue, ModelFacingError, ToolArguments, TraceContext};

use super::limits::{MAX_PLAN_BYTES, MAX_PLAN_STEPS, MAX_RANGES};

mod changes;
mod reads;
use changes::compile_replacement;
use reads::compile_step;

/// Why a plan or operation was rejected, in model-facing text.
///
/// Hand-written checks borrow a static string; only a serde rejection owns its text.
pub(super) type Reason = std::borrow::Cow<'static, str>;

/// Turns a serde rejection into a correction the model can act on in one step.
///
/// serde lists the fields or values it accepts but also echoes the rejected one, and tool
/// errors never repeat caller-supplied text. Keep the accepted vocabulary and drop the echo.
fn parse_error(error: &serde_json::Error, context: &'static str) -> Reason {
    let message = error.to_string();
    if let Some(field) = message
        .strip_prefix("missing field `")
        .and_then(|message| message.strip_suffix('`'))
    {
        return match field {
            "id" => "missing_field: required field 'id'".into(),
            "op" => "missing_field: required field 'op'".into(),
            "path" => "missing_field: required field 'path'".into(),
            "from" => "missing_field: required field 'from'".into(),
            "new_text" => "missing_field: required field 'new_text'".into(),
            _ => context.into(),
        };
    }
    let tag = if message.starts_with("unknown field `") {
        "unknown_field"
    } else if message.starts_with("unknown variant `") {
        "invalid_value"
    } else if message.starts_with("invalid type: ") {
        "invalid_type"
    } else if message.starts_with("invalid value: ") || message.starts_with("invalid length ") {
        "invalid_value"
    } else {
        return context.into();
    };
    let Some((_, expected)) = message.rsplit_once(", expected ") else {
        return context.into();
    };
    format!("{tag}: expected {expected}").into()
}

// Stop size accounting at the ceiling, without creating another copy of the JSON.
struct Remaining(usize);
impl Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn compile_filesystem(
    trace: &TraceContext,
    mut req: CompileFilesystem,
) -> Result<FilesystemPlan, ModelFacingError> {
    if req.cancellation.is_cancelled() {
        return Err(ModelFacingError::tool_cancelled("filesystem cancelled"));
    }
    let edit = req.call.name == "edit";
    if !(req.call.name == "files" && req.scope.filter.allows("files")
        || edit && edit_enabled(&req.scope.filter))
    {
        return Err(ModelFacingError::policy_denied("filesystem unavailable"));
    }
    let ToolArguments::Valid(args) = &mut req.call.arguments else {
        return Err(invalid(
            "malformed_json: provide a valid JSON object with an 'ops' array or a workspace operation",
        ));
    };
    if serde_json::to_writer(Remaining(MAX_PLAN_BYTES), &args).is_err() {
        return Err(invalid(
            "plan_too_large: split into plans of at most 64 KiB",
        ));
    }
    let object = plan_object(args)?;
    if let Some(workspace) = object.remove("workspace") {
        return compile_workspace_add(trace, req, &workspace, edit);
    }
    let Some(JsonValue::Array(ops)) = object.remove("ops") else {
        return Err(invalid(
            "invalid_plan: supply only the ops array or workspace operation",
        ));
    };
    if ops.is_empty() {
        return Err(invalid(
            "invalid_count: ops is empty, supply at least one operation",
        ));
    }
    if let Some(excess) = ops.get(MAX_PLAN_STEPS) {
        return Err(invalid_op(
            MAX_PLAN_STEPS,
            op_id(excess),
            &format!(
                "invalid_count: got {} operations, maximum is {MAX_PLAN_STEPS} per batch",
                ops.len()
            ),
        ));
    }
    let mut steps = Vec::with_capacity(ops.len());
    let mut issues = Vec::with_capacity(ops.len());
    let mut remaining = MAX_RANGES;
    for (index, raw) in ops.into_iter().enumerate() {
        // Keep only a bounded, validated label when consuming the operation's JSON.
        let id = op_id(&raw).map(str::to_owned);
        let (step, issue) = compile_op(raw, edit, &steps, &mut remaining)
            .map_err(|reason| invalid_op(index, id.as_deref(), &reason))?;
        steps.push(step);
        issues.push(issue);
    }
    let plan = FilesystemPlan::compiled_with_issues(trace.clone(), req, steps, issues);
    if !plan.matches_trace(trace) {
        return Err(stale_filesystem());
    }
    check_relative_paths(&plan)?;
    Ok(plan)
}

/// A plan is one object holding exactly one top-level key: `ops` or `workspace`.
fn plan_object(
    args: &mut JsonValue,
) -> Result<&mut serde_json::Map<String, JsonValue>, ModelFacingError> {
    let Some(object) = args.as_object_mut() else {
        return Err(invalid(
            "invalid_plan: arguments must be a JSON object with an 'ops' array or a workspace operation",
        ));
    };
    if object.len() != 1 {
        let reason = if object.contains_key("ops") && object.contains_key("workspace") {
            "invalid_plan: 'ops' and 'workspace' are mutually exclusive"
        } else {
            "invalid_plan: supply only the ops array or workspace operation"
        };
        return Err(invalid(reason));
    }
    Ok(object)
}

fn check_relative_paths(plan: &FilesystemPlan) -> Result<(), ModelFacingError> {
    for index in 0..plan.steps().len() {
        if plan.issue(index).is_some() {
            continue;
        }
        let access = plan.access(index).ok_or_else(stale_filesystem)?;
        if invalid_relative_path(access.path) {
            return Err(invalid_op(
                index,
                Some(&plan.steps()[index].id),
                "invalid_path: use working-directory-relative paths without parent components",
            ));
        }
    }
    Ok(())
}

fn compile_workspace_add(
    trace: &TraceContext,
    req: CompileFilesystem,
    workspace: &JsonValue,
    edit: bool,
) -> Result<FilesystemPlan, ModelFacingError> {
    if edit {
        return Err(invalid(
            "invalid_plan: workspace operations are only supported by files",
        ));
    }
    let obj = workspace
        .as_object()
        .ok_or_else(|| invalid("invalid_workspace: supply an object"))?;
    if obj
        .keys()
        .any(|key| !matches!(key.as_str(), "action" | "id" | "path" | "description"))
    {
        return Err(invalid("invalid_workspace: unsupported field"));
    }
    if obj.get("action").and_then(JsonValue::as_str) != Some("add") {
        return Err(invalid("invalid_workspace: action must be 'add'"));
    }
    let id = obj
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| invalid("missing_field: required field 'id'"))?;
    if !valid_id(id) {
        return Err(invalid(
            "invalid_workspace: id must use 1 to 32 ASCII letters, digits or underscore",
        ));
    }
    let path = obj
        .get("path")
        .and_then(JsonValue::as_str)
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| invalid("missing_field: required field 'path'"))?;
    if path.len() > 4096 || path.chars().any(char::is_control) {
        return Err(invalid("invalid_workspace: path is invalid"));
    }
    let description = obj
        .get("description")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let step = FilesystemStep {
        id: id.to_owned(),
        workspace: "workspace".into(),
        op: FilesystemOp::WorkspaceAdd {
            id: id.to_owned(),
            path: path.to_owned(),
            description,
        },
    };
    let plan = FilesystemPlan::compiled(trace.clone(), req, vec![step]);
    if !plan.matches_trace(trace) {
        return Err(stale_filesystem());
    }
    Ok(plan)
}

/// Compile one operation, deferring an invalid path and reads of it to issues.
fn compile_op(
    mut raw: JsonValue,
    edit: bool,
    steps: &[FilesystemStep],
    remaining: &mut usize,
) -> Result<(FilesystemStep, Option<&'static str>), Reason> {
    if !raw.is_object() {
        return Err("invalid_operation: supply an object".into());
    }
    if has_null_field(&raw) {
        return Err("invalid_operation: omit unused fields instead of null".into());
    }
    if !edit
        && raw
            .get("path")
            .and_then(JsonValue::as_str)
            .is_some_and(invalid_relative_path)
    {
        let step = invalid_path_step(&raw, steps)?;
        return Ok((
            step,
            Some("invalid_path: use a working-directory-relative path without parent components"),
        ));
    }
    if !edit
        && raw.get("op").and_then(JsonValue::as_str) == Some("context")
        && let Some(search) = raw
            .get("from")
            .and_then(JsonValue::as_str)
            .and_then(|from| steps.iter().position(|step| step.id == from))
        && step_path(&steps[search].op).is_some_and(invalid_relative_path)
    {
        let id = raw
            .get("id")
            .and_then(JsonValue::as_str)
            .ok_or("missing_field: required field 'id'")?
            .to_owned();
        let step = checked_step(id, FilesystemOp::Context { search, context: 0 }, steps)?;
        return Ok((
            step,
            Some("invalid_reference: the referenced search path is invalid"),
        ));
    }
    let workspace_explicit = raw
        .get("workspace")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let workspace = workspace_explicit
        .as_deref()
        .unwrap_or("workspace")
        .to_owned();
    if !valid_id(&workspace) {
        return Err(
            "invalid_workspace: workspace must use 1 to 32 ASCII letters, digits or underscore"
                .into(),
        );
    }
    if let Some(obj) = raw.as_object_mut() {
        obj.remove("workspace");
    }
    let (id, op) = if edit {
        compile_replacement(raw, steps)
    } else {
        compile_step(raw, steps, remaining)
    }?;
    let mut step = checked_step(id, op, steps)?;
    if workspace_explicit.is_none()
        && let FilesystemOp::Context { search, .. } = &step.op
        && let Some(prior) = steps.get(*search)
    {
        step.workspace.clone_from(&prior.workspace);
    }
    if step.workspace == "workspace" || workspace_explicit.is_some() {
        step.workspace = workspace;
    }
    Ok((step, None))
}

/// Declared path of a step, absent for derived reads and edits.
fn step_path(op: &FilesystemOp) -> Option<&str> {
    match op {
        FilesystemOp::Read { path, .. }
        | FilesystemOp::List { path, .. }
        | FilesystemOp::Search { path, .. } => Some(path),
        _ => None,
    }
}

fn invalid_relative_path(path: &str) -> bool {
    #[cfg(windows)]
    if path.split(['/', '\\']).any(invalid_windows_name) {
        return true;
    }
    path.is_empty()
        || path.len() > 4096
        || path.trim() != path
        || path.starts_with('~')
        || path.chars().any(char::is_control)
        || std::path::Path::new(path).components().any(|part| {
            !matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

// Win32 interprets these names as devices, alternate streams, or normalized aliases.
// Validate before policy even when an extended-length workspace prefix is in use.
#[cfg(windows)]
pub(super) fn invalid_windows_name(name: &str) -> bool {
    if name.is_empty() || name == "." {
        return false;
    }
    if name.ends_with(['.', ' ']) || name.contains([':', '<', '>', '"', '|', '?', '*']) {
        return true;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn invalid_path_step(raw: &JsonValue, prior: &[FilesystemStep]) -> Result<FilesystemStep, Reason> {
    let id = raw
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or("missing_field: required field 'id'")?
        .to_owned();
    let path = raw
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or("missing_field: required field 'path'")?
        .to_owned();
    let op = match raw.get("op").and_then(JsonValue::as_str) {
        Some("read") => FilesystemOp::Read {
            path,
            ranges: vec![[1, usize::MAX]],
            tail_lines: None,
            max_lines: usize::MAX,
            max_bytes: usize::MAX,
        },
        Some("list") => FilesystemOp::List {
            path,
            options: ListOptions {
                max_depth: 2,
                include_ignored: false,
                subtree_counts: false,
            },
        },
        Some("search") => FilesystemOp::Search {
            path,
            options: SearchOptions {
                query: None,
                glob: None,
                regex: false,
                case_sensitive: false,
                multiline: false,
                include_ignored: false,
                output: SearchOutput::Files,
                max_matches: usize::MAX,
                context_before: 0,
                context_after: 0,
            },
        },
        _ => return Err("invalid_operation: expected read, list or search".into()),
    };
    checked_step(id, op, prior)
}

fn has_null_field(raw: &JsonValue) -> bool {
    let null_field =
        |obj: &serde_json::Map<String, JsonValue>| obj.values().any(JsonValue::is_null);
    raw.as_object().is_some_and(null_field)
        || raw
            .get("edits")
            .and_then(JsonValue::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .filter_map(JsonValue::as_object)
                    .any(null_field)
            })
}

fn invalid(reason: &str) -> ModelFacingError {
    ModelFacingError::invalid_tool_args(reason)
}

fn invalid_op(index: usize, id: Option<&str>, reason: &str) -> ModelFacingError {
    match id {
        Some(id) => invalid(&format!("ops[{index}] id={id} {reason}")),
        None => invalid(&format!("ops[{index}] {reason}")),
    }
}

fn op_id(raw: &JsonValue) -> Option<&str> {
    raw.get("id")
        .and_then(JsonValue::as_str)
        .filter(|id| valid_id(id))
}

fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn checked_step(
    id: String,
    op: FilesystemOp,
    prior: &[FilesystemStep],
) -> Result<FilesystemStep, Reason> {
    if !valid_id(&id) {
        return Err(
            "invalid_id: field 'id' must use 1 to 32 ASCII letters, digits or underscores".into(),
        );
    }
    if prior.iter().any(|step| step.id == id) {
        return Err("duplicate_id: field 'id' must be a unique label".into());
    }
    Ok(FilesystemStep {
        id,
        workspace: "workspace".into(),
        op,
    })
}

fn checked_path(path: String) -> Result<String, Reason> {
    if invalid_relative_path(&path) {
        return Err(
            "invalid_path: supply a literal working-directory-relative path without aliases".into(),
        );
    }
    #[cfg(windows)]
    if path.contains('\\') {
        return Ok(path.replace('\\', "/"));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vela_protocol::contracts::filesystem::FilesystemScope;
    use vela_protocol::{
        CancellationToken, ModelErrorCode, PolicyMode, RunId, SessionId, StepIndex, ToolCall,
        ToolCallId, ToolFilter,
    };

    fn check(args: JsonValue, filter: ToolFilter) -> Result<FilesystemPlan, ModelFacingError> {
        check_arguments("files", ToolArguments::Valid(args), filter)
    }

    fn check_arguments(
        name: &str,
        arguments: ToolArguments,
        filter: ToolFilter,
    ) -> Result<FilesystemPlan, ModelFacingError> {
        let trace = TraceContext::new()
            .with_run_id(RunId::new("r").unwrap_or_else(|_| unreachable!()))
            .with_session_id(SessionId::new("s").unwrap_or_else(|_| unreachable!()))
            .with_step_index(StepIndex::FIRST);
        let request = CompileFilesystem {
            call: ToolCall {
                name: name.into(),
                id: ToolCallId::new("c").unwrap_or_else(|_| unreachable!()),
                arguments,
            },
            scope: FilesystemScope {
                working_directory: "/ws".into(),
                workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                    "/ws".into(),
                ),
                filter,
                mode: PolicyMode::Interactive,
                expected_revision: 1,
            },
            cancellation: CancellationToken::new(),
        };
        compile_filesystem(&trace, request)
    }

    #[test]
    fn resolves_earlier_search_and_merges_ranges() -> Result<(), ModelFacingError> {
        let plan = check(
            json!({"ops":[
                {"id":"dirs","op":"list","path":"."},
                {"id":"q","op":"search","path":"src","query":"private"},
                {"id":"hits","op":"context","from":"q","context":3},
                {"id":"r","op":"read","path":"src/main.rs","ranges":[[5,6],[2,5]]}
            ]}),
            ToolFilter::All,
        )?;
        assert!(
            matches!(&plan.steps()[3].op, FilesystemOp::Read { ranges, .. } if ranges == &[[2,6]])
        );
        assert!(plan.access(2).is_some_and(|a| a.derived && a.path == "src"));
        assert!(!format!("{plan:?}").contains("private"));
        Ok(())
    }

    #[test]
    fn compiles_workspace_add_as_a_single_top_level_operation() -> Result<(), ModelFacingError> {
        let plan = check(
            json!({"workspace":{"action":"add","id":"frontend","path":"/tmp/frontend"}}),
            ToolFilter::All,
        )?;
        assert_eq!(
            plan.workspace_add(),
            Some(("frontend", "/tmp/frontend", None))
        );
        assert!(matches!(
            plan.steps()[0].op,
            FilesystemOp::WorkspaceAdd { .. }
        ));
        Ok(())
    }

    #[test]
    fn serde_rejections_name_the_accepted_values_without_echoing_input() {
        for (args, reason) in [
            (
                json!({"ops":[{"id":"a","op":"search","output":"private"}]}),
                "invalid_value: expected one of `matches`, `files`, `count`",
            ),
            (
                json!({"ops":[{"id":"a","op":"private"}]}),
                "invalid_value: expected one of `list`, `search`, `read`, `context`",
            ),
            (
                json!({"ops":[{"id":"a","op":"search","private":1}]}),
                "unknown_field: expected one of `id`, `path`, `query`",
            ),
            (
                json!({"ops":[{"id":"a","op":"list","private":1}]}),
                "unknown_field: expected one of `id`, `path`, `max_depth`",
            ),
            (
                json!({"ops":[{"id":"a","op":"list","max_depth":"private"}]}),
                "invalid_type: expected usize",
            ),
            (
                json!({"ops":[{"id":"a","op":"context","from":"a","context":300}]}),
                "invalid_value: expected u8",
            ),
        ] {
            let result = check(args, ToolFilter::All);
            assert!(
                matches!(result, Err(ref e) if e.code == ModelErrorCode::InvalidToolArgs &&
                    e.retryable && e.message.contains(reason) && !e.message.contains("private")),
                "{reason}: {result:?}"
            );
        }
    }

    #[test]
    fn edit_grammar_errors_name_real_fields_without_internal_labels() {
        for (args, expected) in [
            (
                json!({"ops":[{"id":"a","path":"a.rs","version":"0123456789abcdef0123456789abcdef","old_text":"x"}]}),
                "invalid_edit: choose exactly one of content, edits, old_text/new_text, or start_line/end_line with new_text",
            ),
            (
                json!({"ops":[{"id":"a","path":"a.rs","old_text":"x","start_line":1,"new_text":"y"}]}),
                "invalid_edit: choose exactly one of content, edits",
            ),
        ] {
            let result = check_arguments("edit", ToolArguments::Valid(args), ToolFilter::All);
            assert!(
                matches!(result, Err(ref e) if e.code == ModelErrorCode::InvalidToolArgs
                && e.retryable && e.message.contains(expected)
                && !e.message.contains("No files opened")
                && !e.message.contains("literal patch")),
                "{result:?}"
            );
        }
    }

    #[test]
    fn malformed_arguments_are_not_reported_as_a_wrong_plan_shape() {
        for (arguments, expected) in [
            (
                ToolArguments::Malformed {
                    raw: "PRIVATE".into(),
                    error: "PRIVATE".into(),
                },
                "malformed_json: provide a valid JSON object",
            ),
            (
                ToolArguments::Valid(json!(["ops"])),
                "invalid_plan: arguments must be a JSON object",
            ),
        ] {
            let result = check_arguments("files", arguments, ToolFilter::All);
            assert!(
                matches!(result, Err(ref e) if e.code == ModelErrorCode::InvalidToolArgs
                && e.retryable && e.message.contains(expected)
                && !e.message.contains("PRIVATE")),
                "{result:?}"
            );
        }
    }

    #[test]
    fn rejects_ops_and_workspace_together() {
        let result = check(
            json!({
                "ops":[{"id":"read","op":"read","path":"."}],
                "workspace":{"action":"add","id":"other","path":"/tmp/other"}
            }),
            ToolFilter::All,
        );
        assert!(matches!(result, Err(error) if error.message.contains("mutually exclusive")));
    }

    #[test]
    fn rejects_invalid_programs_without_echoing_inputs() {
        let tree = json!({"id":"a","op":"list","path":"private"});
        let reference = json!({"id":"b","op":"context","from":"a","context":1});
        for args in [
            json!({"ops":[]}),
            json!({"ops":[tree],"permit":"private"}),
            json!({"ops":[tree,tree]}),
            json!({"ops":[{"id":"a","op":"search","query":null}]}),
            json!({"ops":[{"id":"a","op":"search","glob":"private["}]}),
            json!({"ops":[{"id":"a","op":"search","query":"private[","regex":true}]}),
            json!({"ops":[reference,tree]}),
            json!({"ops":[tree,reference]}),
            json!({"ops":[{"id":"a","op":"context","from":"a","context":0}]}),
            json!({"ops":[tree,{"id":"b","op":"shell","command":"private"}]}),
            json!({"ops":[{"id":"a","op":"write","path":"private"}]}),
            json!({"ops":[{"id":"a","op":"list","path":"x","unknown":"private"}]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","ranges":[[2,1]]}]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","tail_lines":0}]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","tail_lines":5,"start_line":1}]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","tail_lines":5,"end_line":10}]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","tail_lines":5,"ranges":[[1,2]]}]}),
            json!({"ops":vec![tree;17]}),
            json!({"ops":[{"id":"a","op":"read","path":"private","ranges":vec![[1,2];64]},
                {"id":"b","op":"read","path":"private","ranges":[[1,2]]}]}),
            json!({"ops":[{"id":"a","op":"search","path":".","query":"private".repeat(MAX_PLAN_BYTES)}]}),
        ] {
            let result = check(args, ToolFilter::All);
            assert!(
                matches!(result, Err(ref e) if e.code == ModelErrorCode::InvalidToolArgs &&
                e.retryable && !e.message.contains("private")),
                "{result:?}"
            );
        }
    }

    #[test]
    fn defers_invalid_paths_to_a_per_op_issue() {
        let issue = check(
            json!({"ops":[{"id":"a","op":"list","path":"~/private"}]}),
            ToolFilter::All,
        )
        .unwrap_or_else(|error| unreachable!("expected a deferred issue, got {error:?}"))
        .issue(0)
        .unwrap_or_default();
        assert!(
            issue.starts_with("invalid_path") && !issue.contains("private"),
            "unexpected issue: {issue}"
        );
    }

    #[test]
    fn profile_checks_files_allowlist() {
        let ops = json!({"ops":[
            {"id":"q","op":"search","path":".","query":"x"},
            {"id":"r","op":"context","from":"q","context":0}
        ]});
        let denied = check(ops.clone(), ToolFilter::Deny(vec!["files".into()]));
        assert!(matches!(denied, Err(e) if e.code == ModelErrorCode::PolicyDenied));
        assert!(check(ops, ToolFilter::All).is_ok());
    }
}
