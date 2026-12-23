//! Lightweight in-memory `WorkingState` initialization and per-step incremental refresh.

use std::collections::VecDeque;

use vela_protocol::contracts::context::WorkingState;
use vela_protocol::{
    CommitState, ConversationMessage, FilesystemReport, FilesystemStats, FilesystemStatus,
    ToolCall, ToolOutcome, ToolResult,
};

/// Builds the initial [`WorkingState`] for a run from its starting user message.
pub(crate) fn init_working_state(
    input: &ConversationMessage,
    max_goal_chars: usize,
) -> WorkingState {
    let raw = input.display_text();
    let goal = extract_goal_summary(&raw, max_goal_chars);
    WorkingState {
        goal_seq: 0,
        skill_positions: std::collections::BTreeMap::new(),
        skills: vela_protocol::contracts::skill::RunSkills::default(),
        goal,
        items: Vec::new(),
        constraints: Vec::new(),
        active_files: Vec::new(),
    }
}

/// Incrementally updates `active_files` from successful reads and confirmed writes.
/// Leaves `state` untouched when no tracked file paths were touched so prompt suffix caching stays stable.
pub(crate) fn update_working_state_from_step(
    state: &mut WorkingState,
    calls: &[ToolCall],
    results: &[ToolResult],
    max_active_files: usize,
) {
    if max_active_files == 0 {
        return;
    }

    let mut queue: VecDeque<String> = state.active_files.iter().cloned().collect();
    let mut changed = false;

    for (call, result) in calls.iter().zip(results.iter()) {
        if call.id != result.tool_call_id || call.name != result.tool_name {
            continue;
        }
        if matches!(call.name.as_str(), "edit" | "files") {
            track_workspace(call, &result.outcome, |path| {
                push_recent_unique(&mut queue, path, max_active_files);
                changed = true;
            });
        }
    }

    if changed {
        state.active_files = queue.into_iter().collect();
    }
}

fn track_workspace(call: &ToolCall, outcome: &ToolOutcome, mut track: impl FnMut(String)) {
    match (call.name.as_str(), outcome.report().map(AsRef::as_ref)) {
        ("files", Some(FilesystemReport::Operations { ops })) => {
            for op in ops {
                if matches!(op.stats, FilesystemStats::Read { .. })
                    && op.status == FilesystemStatus::Ok
                    && let Some(path) = &op.path
                {
                    track(path.clone());
                }
            }
        }
        ("edit", Some(FilesystemReport::Edit { ops, .. })) => {
            for op in ops.iter().filter(|o| o.status == CommitState::Committed) {
                track(op.path.clone());
            }
        }
        _ => {}
    }
}

fn extract_goal_summary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let first_para = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    for ch in first_para.chars().take(max_chars) {
        out.push(ch);
    }
    out
}

fn push_recent_unique(queue: &mut VecDeque<String>, path: String, limit: usize) {
    if let Some(pos) = queue.iter().position(|existing| existing == &path) {
        queue.remove(pos);
    }
    while queue.len() >= limit {
        queue.pop_front();
    }
    queue.push_back(path);
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vela_protocol::{EditKind, EditResult, FilesystemResult, ToolArguments, ToolCallId};

    use super::*;

    fn read_result(id: ToolCallId, paths: &[&str]) -> ToolResult {
        let mut result = ToolResult::success(id, "files", "PRIVATE", None);
        result.outcome = result.outcome.with_report(FilesystemReport::Operations {
            ops: paths
                .iter()
                .map(|p| FilesystemResult {
                    path: Some((*p).into()),
                    stats: FilesystemStats::Read { lines: 1 },
                    status: FilesystemStatus::Ok,
                    continued: false,
                    capture_limit: false,
                    next_start_line: None,
                })
                .collect(),
        });
        result
    }

    #[test]
    fn only_confirmed_writes_affect_working_state() -> Result<(), Box<dyn std::error::Error>> {
        let mut state = init_working_state(&ConversationMessage::user_text("test"), 10);
        let edit = ToolCall {
            id: ToolCallId::new("edit")?,
            name: "edit".into(),
            arguments: ToolArguments::Valid(json!({})),
        };
        let mut result = ToolResult::from_error(
            edit.id.clone(),
            "edit",
            vela_protocol::ModelFacingError::tool_exec_failed("ops=CCC", false),
        );
        result.outcome = result.outcome.with_report(FilesystemReport::Edit {
            ops: [
                ("a", CommitState::Committed),
                ("b", CommitState::Unknown),
                ("c", CommitState::Uncommitted),
            ]
            .into_iter()
            .map(|(path, status)| EditResult {
                path: path.into(),
                op: EditKind::Create,
                status,
            })
            .collect(),
            failed_at: Some(1),
            files: vec![],
        });
        update_working_state_from_step(&mut state, &[edit], &[result], 3);
        assert_eq!(state.active_files, ["a"]);
        Ok(())
    }

    #[test]
    fn goal_truncates_by_char_limit_and_tracks_recent_files() {
        let input =
            ConversationMessage::user_text("\n  Investigate auth flow and fix bug\n\nextra");
        let mut ws = init_working_state(&input, 11);
        assert_eq!(ws.goal, "Investigate");

        let tcid = |s: &str| ToolCallId::new(s).unwrap_or_else(|e| unreachable!("{e}"));
        let call = ToolCall {
            id: tcid("c1"),
            name: "files".into(),
            arguments: ToolArguments::Valid(json!({"ops":[
                {"id":"a","op":"read","path":"src/a.rs"},
                {"id":"b","op":"read","path":"src/b.rs"},
                {"id":"c","op":"read","path":"src/a.rs"}
            ]})),
        };
        let result = read_result(tcid("c1"), &["src/a.rs", "src/b.rs", "src/a.rs"]);
        update_working_state_from_step(&mut ws, &[call], &[result], 2);
        assert_eq!(ws.active_files, vec!["src/b.rs", "src/a.rs"]);
    }
}
