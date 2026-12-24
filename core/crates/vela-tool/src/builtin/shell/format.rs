//! Result formatting for finished, timed-out and aborted commands.

use super::STALL_HINT_MS;

use std::fmt::Write as _;
use std::time::Duration;

use serde_json::json;
use vela_protocol::{ModelFacingError, ToolOutcome};

use super::Advisory;

pub(super) fn combine_streams(stdout: &str, stderr: &str) -> String {
    let mut combined = String::new();
    for (label, text) in [("stdout", stdout), ("stderr", stderr)] {
        if text.is_empty() {
            continue;
        }
        let _ = write!(combined, "{label}:\n{text}");
        if !text.ends_with('\n') {
            combined.push('\n');
        }
    }
    combined
}

/// Ensures combined rendered stream output fits within `max_bytes`.
pub(super) fn apply_combined_budget(stdout: &mut String, stderr: &mut String, max_bytes: usize) {
    if combine_streams(stdout, stderr).len() <= max_bytes {
        return;
    }
    let out_overhead = if stdout.is_empty() { 0 } else { 9 };
    let err_overhead = if stderr.is_empty() { 0 } else { 9 };
    let avail = max_bytes.saturating_sub(out_overhead + err_overhead);
    let (out_cap, err_cap) = match (!stdout.is_empty(), !stderr.is_empty()) {
        (true, true) => {
            let half = avail / 2;
            if stdout.len() <= half {
                (stdout.len(), avail - stdout.len())
            } else if stderr.len() <= half {
                (avail - stderr.len(), stderr.len())
            } else {
                (half, avail - half)
            }
        }
        (true, false) => (avail, 0),
        (false, true) => (0, avail),
        (false, false) => (0, 0),
    };
    trim_stream_to_budget(stdout, out_cap);
    trim_stream_to_budget(stderr, err_cap);
}

fn trim_stream_to_budget(stream: &mut String, cap: usize) {
    const MAX_NOTE_RESERVE: usize = 64;
    if stream.len() <= cap {
        return;
    }
    if cap == 0 {
        stream.clear();
        return;
    }
    if cap <= MAX_NOTE_RESERVE + 16 {
        stream.truncate(stream.floor_char_boundary(cap));
        return;
    }
    let usable = cap - MAX_NOTE_RESERVE;
    let mut head_end = stream.floor_char_boundary(usable / 2);
    if let Some(nl) = stream[..head_end].rfind('\n')
        && nl >= head_end / 2
    {
        head_end = nl + 1;
    }
    let tail_budget = usable.saturating_sub(head_end);
    let raw_tail_start = stream.ceil_char_boundary(stream.len().saturating_sub(tail_budget));
    let mut tail_start = raw_tail_start.max(head_end);
    if let Some(nl) = stream[tail_start..].find('\n')
        && nl <= tail_budget / 2
    {
        tail_start += nl + 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    let note = format!("\n... [{omitted} bytes omitted; max_output_bytes] ...\n");
    let head = &stream[..head_end];
    let tail = &stream[tail_start..];
    let mut trimmed = String::with_capacity(head.len() + note.len() + tail.len());
    trimmed.push_str(head);
    trimmed.push_str(&note);
    trimmed.push_str(tail);
    if trimmed.len() > cap {
        trimmed.truncate(trimmed.floor_char_boundary(cap));
    }
    *stream = trimmed;
}

pub(super) fn format_exit_outcome(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    allow_nonzero: bool,
) -> ToolOutcome {
    let code = exit_code.unwrap_or(-1);
    let combined = combine_streams(stdout, stderr);
    let body = if combined.is_empty() {
        "(no output)".to_owned()
    } else {
        combined
    };

    if code == 0 {
        return ToolOutcome::Success {
            report: None,
            content: body,
            metadata: Some(json!({ "exit_code": 0 })),
        };
    }
    if allow_nonzero {
        return ToolOutcome::Success {
            report: None,
            content: format!("exit_code: {code}\n{body}"),
            metadata: Some(json!({ "exit_code": code, "allowed_nonzero": true })),
        };
    }

    let mut message = format!("command exited with code {code}\n{body}");
    if !message.ends_with('\n') {
        message.push('\n');
    }
    message.push_str(
        "[note: a nonzero exit can be the expected answer (`grep`, `diff`, `--exit-code`); \
         pass `allow_nonzero: true` to receive the output as a success]",
    );
    ModelFacingError::tool_exec_failed(message, false).into()
}

/// Appends a pre-flight advisory to whatever outcome the command produced.
///
/// The advisory rides along instead of replacing the result: the model gets the
/// output it asked for plus the note that steers the next call.
pub(super) fn apply_advisory(outcome: ToolOutcome, advisory: Option<&Advisory>) -> ToolOutcome {
    let Some(advisory) = advisory else {
        return outcome;
    };
    match outcome {
        ToolOutcome::Success {
            report,
            content,
            metadata,
        } => ToolOutcome::Success {
            report,
            content: append_note(&content, &advisory.note),
            metadata,
        }
        .with_advisory(advisory.kind),
        ToolOutcome::Error {
            report,
            code,
            message,
            retryable,
        } => ToolOutcome::Error {
            report,
            code,
            message: append_note(&message, &advisory.note),
            retryable,
        },
    }
}

fn append_note(body: &str, note: &str) -> String {
    format!("{}\n\n{note}", body.trim_end_matches('\n'))
}

pub(super) fn timeout_message(
    budget: Duration,
    idle_ms: u64,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut message = format!(
        "shell command timed out after {}ms (pass a larger `timeout_ms` to wait longer)",
        budget.as_millis()
    );
    let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
    if idle_ms >= STALL_HINT_MS.min(budget_ms / 2) {
        let _ = write!(
            message,
            "\nno output for {idle_ms}ms before the timeout; the command gets no stdin and no \
             controlling terminal, so a prompt fails at once instead of waiting — look for a \
             non-interactive flag such as `-y`, `--no-pager`, or `CI=1`"
        );
    }
    let output = combine_streams(stdout, stderr);
    if !output.is_empty() {
        message.push('\n');
        message.push_str(&output);
    }
    message
}

/// Message for a command killed because it stayed silent past the idle window.
pub(super) fn idle_abort_message(idle_ms: u64, stdout: &str, stderr: &str) -> String {
    let mut message = format!(
        "shell command aborted after {idle_ms}ms with no output on stdout or stderr; commands \
         get no stdin and no controlling terminal, so a prompt cannot wait here — silence this \
         long usually means the command is working quietly (builds, downloads) or wedged. Increase \
         `shell_idle_abort_ms` in tool limits, or set it to `0`, for a known-silent workload."
    );
    let output = combine_streams(stdout, stderr);
    if !output.is_empty() {
        message.push('\n');
        message.push_str(&output);
    }
    message
}
