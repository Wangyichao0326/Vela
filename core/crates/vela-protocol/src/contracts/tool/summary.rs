//! Shared call summaries for live tool events and replay from saved arguments.

use crate::{
    CommitState, FilesystemReport, FilesystemStats, FilesystemStatus, JsonValue, ToolOutcome,
};
use std::sync::Arc;

/// Never include model text, path names, or model-supplied labels in event summaries.
pub(super) fn filesystem_result(name: &str, outcome: &ToolOutcome) -> Option<String> {
    if !matches!(name, "files" | "edit") {
        return None;
    }
    let mut parts = Vec::new();
    let mut add = |n: usize, label: &str| {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    };
    match outcome.report().map(AsRef::as_ref) {
        Some(FilesystemReport::WorkspaceAdded) => return Some("Workspace root added".into()),
        Some(FilesystemReport::Operations { ops }) => {
            for (status, label) in [
                (FilesystemStatus::Ok, "ok"),
                (FilesystemStatus::Incomplete, "incomplete"),
                (FilesystemStatus::Skipped, "skipped"),
            ] {
                add(ops.iter().filter(|o| o.status == status).count(), label);
            }
            add(
                ops.iter()
                    .filter(|o| {
                        matches!(
                            o.status,
                            FilesystemStatus::NonText | FilesystemStatus::Unavailable
                        )
                    })
                    .count(),
                "failed",
            );
            add(
                ops.iter()
                    .filter(|o| o.continued || o.capture_limit)
                    .count(),
                "truncated",
            );
        }
        Some(FilesystemReport::Edit { ops, .. }) => {
            for (status, label) in [
                (CommitState::Committed, "committed"),
                (CommitState::Unknown, "unknown"),
                (CommitState::Uncommitted, "uncommitted"),
            ] {
                add(ops.iter().filter(|o| o.status == status).count(), label);
            }
        }
        Some(FilesystemReport::Resume { truncated, .. }) => {
            return Some(
                if *truncated {
                    "Page · truncated"
                } else {
                    "Page"
                }
                .into(),
            );
        }
        Some(FilesystemReport::Unknown) => return Some("All unknown · files before retry".into()),
        _ => {
            return Some(
                if name == "files" {
                    "Filesystem failed"
                } else {
                    "Edit failed"
                }
                .into(),
            );
        }
    }
    Some(parts.join(" · "))
}

/// Returns the submitted shell command, including whitespace and continuation lines.
#[must_use]
pub fn shell_command<'a>(tool_name: &str, args: &'a JsonValue) -> Option<&'a str> {
    if tool_name == "shell" {
        args["command"].as_str()
    } else {
        None
    }
}

/// Returns the full submitted task for a delegation call (`worker` or `delegate_task`).
///
/// Preserves the original text verbatim, including line breaks and visible whitespace,
/// and returns `None` when the task is missing or blank.
#[must_use]
pub fn delegation_task<'a>(tool_name: &str, args: &'a JsonValue) -> Option<&'a str> {
    if !super::is_delegate_tool(tool_name) {
        return None;
    }
    let task = args["task"].as_str()?;
    (!task.trim().is_empty()).then_some(task)
}

/// Extracts the arguments that identify a tool call in the timeline.
///
/// Extension tools fall back to a few short, non-sensitive scalar parameters.
#[must_use]
pub fn summarize_tool_arguments(tool_name: &str, args: &JsonValue) -> String {
    match tool_name {
        "edit" => "file edit".into(),
        "files" => "read-only filesystem".into(),
        "shell" => shell_summary(args),
        "discover_tools" | "web_search" => {
            join([text(args, "query", 64).map(|query| format!("“{query}”"))])
        }
        "delegate_task" => first_line(args, "task").unwrap_or_default(),
        "worker" => worker_summary(args),
        _ => extension_summary(args),
    }
}

/// Reports retain the original operation order, including failures and skipped steps.
pub(super) fn attach_search_previews(report: &mut Arc<FilesystemReport>, args: &JsonValue) {
    let Some(requests) = args["ops"].as_array() else {
        return;
    };
    if !requests.iter().any(|op| op["op"] == "search") {
        return;
    }
    if let FilesystemReport::Operations { ops } = Arc::make_mut(report)
        && ops.len() == requests.len()
    {
        for (op, request) in ops.iter_mut().zip(requests) {
            if let FilesystemStats::Search { preview, .. } = &mut op.stats
                && request["op"] == "search"
            {
                *preview = search_preview(request);
            }
        }
    }
}

fn search_preview(op: &JsonValue) -> Option<String> {
    let quoted = |s: &str| format!("“{}”", single_line(s, 64));
    let preview = join([
        op["query"].as_str().map(quoted),
        op["glob"]
            .as_str()
            .map(|glob| format!("glob {}", quoted(glob))),
    ]);
    (!preview.is_empty()).then_some(preview)
}

fn shell_summary(args: &JsonValue) -> String {
    if matches!(args["action"].as_str(), Some("wait" | "interrupt")) {
        let action = args["action"].as_str().unwrap_or("shell");
        let execution_id = args["execution_id"].as_str().map(|id| single_line(id, 8));
        return execution_id.map_or_else(
            || format!("{action} shell execution"),
            |id| format!("{action} shell execution {id}"),
        );
    }
    join([
        first_line(args, "command"),
        path(args, "working_dir")
            .filter(|dir| dir != ".")
            .map(|dir| format!("cwd {dir}")),
    ])
}

fn worker_summary(args: &JsonValue) -> String {
    let mode = if args["mode"].as_str() == Some("write") {
        "write"
    } else {
        "read-only"
    };
    let resume = args["resume"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && !crate::contracts::tool::is_worker_resume_placeholder(id))
        .map(|id| format!("resume {}", single_line(id, 32)));
    join([Some(mode.to_owned()), resume, first_line(args, "task")])
}

fn extension_summary(args: &JsonValue) -> String {
    let Some(fields) = args.as_object() else {
        return String::new();
    };
    fields
        .iter()
        .filter(|(key, _)| !is_sensitive(key))
        .filter_map(|(key, value)| {
            let value = match value {
                JsonValue::String(value) if !value.trim().is_empty() => {
                    single_line(value.trim(), 40)
                }
                JsonValue::Number(value) => value.to_string(),
                JsonValue::Bool(value) => value.to_string(),
                _ => return None,
            };
            let label = single_line(key, 24).replace('_', " ");
            Some(format!("{label} {value}"))
        })
        .take(3)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn is_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "secret",
        "token",
        "password",
        "api_key",
        "apikey",
        "credential",
        "authorization",
    ]
    .iter()
    .any(|name| key.contains(name))
        || matches!(key.as_str(), "content" | "new_text" | "old_text")
}

fn first_line(args: &JsonValue, key: &str) -> Option<String> {
    let mut lines = args[key]
        .as_str()?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let summary = single_line(lines.next()?, 120);
    if lines.next().is_some() && !summary.ends_with('…') {
        return Some(format!("{summary} …"));
    }
    Some(summary)
}

fn join<const N: usize>(parts: [Option<String>; N]) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn text(args: &JsonValue, key: &str, limit: usize) -> Option<String> {
    let value = args[key].as_str()?.trim();
    (!value.is_empty()).then(|| single_line(value, limit))
}

fn path(args: &JsonValue, key: &str) -> Option<String> {
    const PATH_LIMIT: usize = 60;
    const PREFIX_LEN: usize = 10;

    let value = args[key].as_str()?.trim();
    if value.is_empty() {
        return None;
    }
    if value.chars().nth(PATH_LIMIT).is_none() {
        return Some(single_line(value, PATH_LIMIT));
    }
    // Keep the filename and its closest parents visible for both Windows and Unix paths.
    let suffix_len = PATH_LIMIT - PREFIX_LEN - 1;
    let (suffix_start, _) = value.char_indices().rev().nth(suffix_len - 1)?;
    let head = value.chars().take(PREFIX_LEN).map(display_char);
    let tail = value[suffix_start..].chars().map(display_char);
    Some(head.chain(['…']).chain(tail).collect())
}

fn single_line(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let mut summary: String = chars.by_ref().take(limit).map(display_char).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
}

fn display_char(ch: char) -> char {
    match ch {
        '\n' | '\r' | '\u{2028}' | '\u{2029}' => '↵',
        '\t' => ' ',
        ch if ch.is_control() => '�',
        ch => ch,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{delegation_task, search_preview, summarize_tool_arguments};

    #[test]
    fn search_previews_are_bounded_and_single_line() {
        assert_eq!(
            search_preview(&json!({"query": " a\nb\u{1b} ", "glob":"*.rs"})).as_deref(),
            Some("“ a↵b� ” · glob “*.rs”")
        );
        assert_eq!(
            search_preview(&json!({"query": "文".repeat(65)})),
            Some(format!("“{}…”", "文".repeat(64)))
        );
        assert_eq!(search_preview(&json!({"id": "PRIVATE"})), None);
    }

    #[test]
    fn delegation_task_preserves_full_multiline_text() {
        let task = "first line\nsecond line\n";
        let args = json!({"task": task, "mode": "write"});
        for name in ["worker", "delegate_task"] {
            assert_eq!(delegation_task(name, &args), Some(task), "{name}");
        }
        let nested = json!({"task": "\n  indented\n\nlast"});
        assert_eq!(
            delegation_task("worker", &nested),
            Some("\n  indented\n\nlast")
        );
    }

    #[test]
    fn delegation_task_rejects_non_delegates_and_blank_tasks() {
        let args = json!({"task": "multi\nline"});
        for name in ["shell", "files", "edit", "discover_tools"] {
            assert_eq!(delegation_task(name, &args), None, "{name}");
        }
        assert_eq!(delegation_task("worker", &json!({})), None);
        assert_eq!(
            delegation_task("worker", &json!({"task": "   \n\t "})),
            None
        );
        assert_eq!(delegation_task("delegate_task", &json!({"task": 7})), None);
    }

    #[test]
    fn summarizes_builtin_arguments_in_reading_order() {
        let samples = [
            (
                "shell",
                json!({"command": "\n cargo check -p vela-tui\n cargo test", "working_dir": "src"}),
                "cargo check -p vela-tui … · cwd src",
            ),
            (
                "files",
                json!({"ops":[{"path":"PRIVATE"}]}),
                "read-only filesystem",
            ),
            ("edit", json!({"ops":[{"content":"PRIVATE"}]}), "file edit"),
            ("discover_tools", json!({"query": "fetch"}), "“fetch”"),
            (
                "worker",
                json!({"task": "survey auth\ndetails", "thinking_effort": "low"}),
                "read-only · survey auth …",
            ),
            (
                "worker",
                json!({"task": "apply fix", "mode": "write", "resume": "child-1"}),
                "write · resume child-1 · apply fix",
            ),
            (
                "worker",
                json!({"task": "survey", "resume": "none"}),
                "read-only · survey",
            ),
            (
                "worker",
                json!({"task": "survey", "mode": "write", "resume": " Initial "}),
                "write · survey",
            ),
            (
                "worker",
                json!({"task": "survey", "resume": null}),
                "read-only · survey",
            ),
            (
                "delegate_task",
                json!({"task": "legacy survey"}),
                "legacy survey",
            ),
        ];
        for (name, args, expected) in samples {
            assert_eq!(summarize_tool_arguments(name, &args), expected, "{name}");
        }
    }

    #[test]
    fn extension_summary_skips_sensitive_and_nested_fields() {
        let args = json!({
            "apiKey": "hidden",
            "options": { "nested": "hidden" },
            "page_size": 20,
            "query": "one\ntwo",
            "token": "hidden",
        });
        assert_eq!(
            summarize_tool_arguments("example_tool", &args),
            "page size 20 · query one↵two"
        );
    }

    #[test]
    fn long_paths_keep_the_filename() {
        let path = format!("C:\\Users\\{}\\tool.rs", "目录\\".repeat(30));
        let summary = summarize_tool_arguments("shell", &json!({"working_dir": path}));
        assert!(summary.starts_with("cwd C:\\Users\\"));
        assert!(summary.contains('…'));
        assert!(summary.ends_with("tool.rs"));
    }
}
