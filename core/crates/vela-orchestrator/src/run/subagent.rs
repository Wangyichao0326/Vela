//! Partitioning, validation, and monotonically restricted profile synthesis for single-level `SubAgent`s.

use std::collections::VecDeque;

use vela_protocol::{
    ModelFacingError, ProfileSnapshot, ToolArguments, ToolCall, ToolFilter, ToolResult,
};

use crate::run::phase::{PendingNormalTool, PendingSubAgent, ToolRoute};

/// Reserved built-in tool name intercepted directly by `Orchestrator` (never forwarded to `Tool`).
pub(crate) const DELEGATE_TASK_TOOL_NAME: &str = "delegate_task";

/// Select ordinary policy and delegation slots. Filesystems are queued separately.
pub(crate) fn partition_tool_calls(tool_calls: &[ToolCall]) -> (Vec<usize>, Vec<usize>) {
    let mut normal = Vec::new();
    let mut subagents = Vec::new();
    for (idx, call) in tool_calls.iter().enumerate() {
        if call.name == DELEGATE_TASK_TOOL_NAME {
            subagents.push(idx);
        } else if !matches!(call.name.as_str(), "files" | "edit") {
            normal.push(idx);
        }
    }
    (normal, subagents)
}

/// Validates local `SubAgent` eligibility and arguments, populating immediate Tier 1 failures
/// directly into `results` and queueing valid invocations into `pending_children`.
pub(crate) fn prepare_subagent_queue(
    parent_has_parent: bool,
    parent_allowlist: &ToolFilter,
    tool_calls: &[ToolCall],
    subagent_indices: &[usize],
    results: &mut [Option<ToolResult>],
) -> VecDeque<PendingSubAgent> {
    let mut queue = VecDeque::new();
    for &slot_idx in subagent_indices {
        let call = &tool_calls[slot_idx];
        if parent_has_parent {
            results[slot_idx] = Some(ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::tool_not_found(
                    "nested sub-agent delegation is forbidden inside sub-sessions",
                ),
            ));
            continue;
        }
        if !parent_allowlist.allows(DELEGATE_TASK_TOOL_NAME) {
            results[slot_idx] = Some(ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::tool_not_found("tool `delegate_task` is not allowed by profile"),
            ));
            continue;
        }
        match validate_delegate_task_args(&call.arguments) {
            Ok(task) => queue.push_back(PendingSubAgent { slot_idx, task }),
            Err(err) => {
                results[slot_idx] = Some(ToolResult::from_error(
                    call.id.clone(),
                    call.name.clone(),
                    err,
                ));
            }
        }
    }
    queue
}

/// Validates `delegate_task` arguments (`{"task": "<non-empty>"}` with no unknown keys).
pub(crate) fn validate_delegate_task_args(
    args: &ToolArguments,
) -> Result<String, ModelFacingError> {
    let value = match args {
        ToolArguments::Valid(val) => val,
        ToolArguments::Malformed { error, .. } => {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "malformed JSON arguments: {error}"
            )));
        }
    };
    let Some(map) = value.as_object() else {
        return Err(ModelFacingError::invalid_tool_args(
            "delegate_task arguments must be a JSON object",
        ));
    };
    for key in map.keys() {
        if key != "task" {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "unexpected property {key:?} in delegate_task arguments"
            )));
        }
    }
    let Some(task) = map.get("task").and_then(|v| v.as_str()) else {
        return Err(ModelFacingError::invalid_tool_args(
            "delegate_task requires a string `task` argument",
        ));
    };
    let trimmed = task.trim();
    if trimmed.is_empty() {
        return Err(ModelFacingError::invalid_tool_args(
            "delegate_task `task` argument must not be empty",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Synthesizes a focused `ProfileSnapshot` for a child sub-agent.
/// Enforces `policy_mode = strictest(parent, child)` and strips edit/delegation tools.
pub(crate) fn synthesize_restricted_subagent_profile(
    parent: &ProfileSnapshot,
    base_child: &ProfileSnapshot,
) -> ProfileSnapshot {
    let read_only_baseline =
        ToolFilter::Deny(vec!["edit".to_owned(), DELEGATE_TASK_TOOL_NAME.to_owned()]);
    let restricted_allowlist = read_only_baseline
        .tighten(&parent.tool_allowlist)
        .tighten(&base_child.tool_allowlist)
        .with_baseline_tools();

    ProfileSnapshot {
        // Preserve both workspace restrictions.
        profile_id: base_child.profile_id.clone(),
        config_revision: base_child.config_revision,
        system_prompt: base_child.system_prompt.clone(),
        model_id: base_child.model_id.clone(),
        tool_allowlist: restricted_allowlist,
        policy_mode: parent.policy_mode.strictest(base_child.policy_mode),
        max_steps: base_child.max_steps,
        model_options: base_child.model_options.clone(),
    }
}

/// Builds a `VecDeque<PendingNormalTool>` from aligned ordinary tool indices and verdicts.
pub(crate) fn build_normal_queue(
    calls: &[ToolCall],
    normal_indices: &[usize],
    verdicts: Vec<vela_protocol::contracts::policy::ToolCallVerdict>,
) -> VecDeque<PendingNormalTool> {
    let mut queue: VecDeque<_> = normal_indices
        .iter()
        .copied()
        .zip(verdicts)
        .map(|(slot_idx, verdict)| PendingNormalTool {
            slot_idx,
            route: ToolRoute::Ordinary(verdict),
        })
        .collect();
    for (slot_idx, call) in calls.iter().enumerate() {
        if matches!(call.name.as_str(), "files" | "edit") {
            queue.push_back(PendingNormalTool {
                slot_idx,
                route: ToolRoute::Filesystem,
            });
        }
    }
    queue
        .make_contiguous()
        .sort_unstable_by_key(|entry| entry.slot_idx);
    queue
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vela_protocol::{ModelOptions, PolicyMode, ProfileId};

    use super::*;

    fn profile(mode: PolicyMode, filter: ToolFilter) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_id: ProfileId::default(),
            config_revision: 1,
            system_prompt: "sys".to_owned(),
            model_id: "m".to_owned(),
            tool_allowlist: filter,
            policy_mode: mode,
            max_steps: 10,
            model_options: ModelOptions::default(),
        }
    }

    #[test]
    fn subagent_profile_tightens_policy_and_strips_write_tools() {
        let parent = profile(
            PolicyMode::WorkspaceAuto,
            ToolFilter::Allow(vec![
                "files".to_owned(),
                "edit".to_owned(),
                "web_search".to_owned(),
                "delegate_task".to_owned(),
            ]),
        );
        let child = profile(PolicyMode::FullAuto, ToolFilter::All);
        let synth = synthesize_restricted_subagent_profile(&parent, &child);
        assert_eq!(synth.policy_mode, PolicyMode::WorkspaceAuto);
        assert!(synth.tool_allowlist.allows("files"));
        assert!(synth.tool_allowlist.allows("shell"));
        assert!(synth.tool_allowlist.allows("web_search"));
        assert!(!synth.tool_allowlist.allows("edit"));
        assert!(!synth.tool_allowlist.allows("delegate_task"));
    }

    #[test]
    fn child_files_and_shell_are_available_but_edit_stays_disabled() {
        let parent = profile(PolicyMode::Interactive, ToolFilter::All);
        let child = parent.clone();
        let restricted = synthesize_restricted_subagent_profile(&parent, &child);
        assert!(restricted.tool_allowlist.allows("files"));
        assert!(restricted.tool_allowlist.allows("shell"));
        assert!(!restricted.tool_allowlist.allows("edit"));
    }

    #[test]
    fn delegate_task_validation_checks_schema() {
        assert!(
            validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "scan"}))).is_ok()
        );
        assert!(validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "  "}))).is_err());
        assert!(
            validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "a", "extra": 1})))
                .is_err()
        );
    }
}
