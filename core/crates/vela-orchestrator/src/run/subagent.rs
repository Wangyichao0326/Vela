//! Partitioning, validation, and monotonically restricted profile synthesis for single-level `SubAgent`s.

use std::collections::VecDeque;

use vela_protocol::contracts::config::HybridRoleRoute;
use vela_protocol::contracts::tool::{
    DELEGATE_EYE, DELEGATE_HAND, DELEGATE_TASK, delegate_eye_allowed, is_eye_delegate_tool,
};
use vela_protocol::{
    ModelFacingError, ProfileSnapshot, SessionRole, ToolArguments, ToolCall, ToolFilter, ToolResult,
};

use crate::run::phase::{PendingNormalTool, PendingSubAgent, ToolRoute};

/// Select ordinary policy and parallel read-only delegation slots.
/// Filesystems and writable `delegate_hand` calls are queued serially by `build_normal_queue`.
pub(crate) fn partition_tool_calls(tool_calls: &[ToolCall]) -> (Vec<usize>, Vec<usize>) {
    let mut normal = Vec::new();
    let mut subagents = Vec::new();
    for (idx, call) in tool_calls.iter().enumerate() {
        if is_eye_delegate_tool(&call.name) {
            subagents.push(idx);
        } else if !matches!(call.name.as_str(), "files" | "edit" | DELEGATE_HAND) {
            normal.push(idx);
        }
    }
    (normal, subagents)
}

#[derive(Clone, Copy)]
pub(crate) struct SubagentQueueContext<'a> {
    pub(crate) has_parent: bool,
    pub(crate) role: SessionRole,
    pub(crate) allowlist: &'a ToolFilter,
}

/// Validates local read-only `SubAgent` eligibility and arguments, populating immediate Tier 1
/// failures directly into `results` and queueing valid invocations into `pending_children`.
pub(crate) fn prepare_subagent_queue(
    ctx: SubagentQueueContext<'_>,
    tool_calls: &[ToolCall],
    subagent_indices: &[usize],
    results: &mut [Option<ToolResult>],
) -> VecDeque<PendingSubAgent> {
    let mut queue = VecDeque::new();
    for &slot_idx in subagent_indices {
        let call = &tool_calls[slot_idx];
        if ctx.has_parent {
            results[slot_idx] = Some(ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::tool_not_found(
                    "nested sub-agent delegation is forbidden inside sub-sessions",
                ),
            ));
            continue;
        }
        let allowed = match ctx.role {
            SessionRole::Brain => delegate_eye_allowed(ctx.allowlist),
            SessionRole::Standard => {
                call.name == DELEGATE_TASK && ctx.allowlist.allows(DELEGATE_TASK)
            }
            SessionRole::Eye | SessionRole::Hand => false,
        };
        if !allowed {
            results[slot_idx] = Some(ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::tool_not_found(format!(
                    "tool `{}` is not allowed by profile",
                    call.name
                )),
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

/// Validates a serial writable `delegate_hand` invocation before spawning a child run.
pub(crate) fn validate_hand_call(
    parent_is_sub_session: bool,
    has_hand: bool,
    parent_allowlist: &ToolFilter,
    args: &ToolArguments,
) -> Result<String, ModelFacingError> {
    if parent_is_sub_session {
        return Err(ModelFacingError::tool_not_found(
            "nested sub-agent delegation is forbidden inside sub-sessions",
        ));
    }
    if !has_hand {
        return Err(ModelFacingError::tool_not_found(
            "tool `delegate_hand` is not configured in this session",
        ));
    }
    if !parent_allowlist.allows(DELEGATE_HAND) {
        return Err(ModelFacingError::tool_not_found(
            "tool `delegate_hand` is not allowed by profile",
        ));
    }
    validate_delegate_task_args(args)
}

/// Validates delegation arguments (`{"task": "<non-empty>"}` with no unknown keys).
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
            "delegation arguments must be a JSON object",
        ));
    };
    for key in map.keys() {
        if key != "task" {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "unexpected property {key:?} in delegation arguments"
            )));
        }
    }
    let Some(task) = map.get("task").and_then(|v| v.as_str()) else {
        return Err(ModelFacingError::invalid_tool_args(
            "delegation requires a string `task` argument",
        ));
    };
    let trimmed = task.trim();
    if trimmed.is_empty() {
        return Err(ModelFacingError::invalid_tool_args(
            "delegation `task` argument must not be empty",
        ));
    }
    Ok(trimmed.to_owned())
}

fn delegation_denylist(extra: &[&str]) -> ToolFilter {
    let mut denied: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
    for name in [DELEGATE_TASK, DELEGATE_EYE, DELEGATE_HAND] {
        denied.push(name.to_owned());
    }
    ToolFilter::Deny(denied)
}

/// Synthesizes a focused read-only `ProfileSnapshot` for a legacy/configured `SubAgent`.
/// Enforces `policy_mode = strictest(parent, child)` and strips edit/delegation tools.
pub(crate) fn synthesize_restricted_subagent_profile(
    parent: &ProfileSnapshot,
    base_child: &ProfileSnapshot,
) -> ProfileSnapshot {
    let read_only_baseline = delegation_denylist(&["edit"]);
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

/// Synthesizes a read-only hybrid `Eye` profile routed to `route`.
pub(crate) fn synthesize_eye_profile(
    parent: &ProfileSnapshot,
    route: &HybridRoleRoute,
) -> ProfileSnapshot {
    let mut model_options = parent.model_options.clone();
    model_options.thinking_effort = route.thinking_effort;
    ProfileSnapshot {
        profile_id: parent.profile_id.clone(),
        config_revision: parent.config_revision,
        system_prompt: parent.system_prompt.clone(),
        model_id: route.model_id.clone(),
        tool_allowlist: delegation_denylist(&["edit"])
            .tighten(&parent.tool_allowlist)
            .with_baseline_tools(),
        policy_mode: parent.policy_mode,
        max_steps: parent.max_steps,
        model_options,
    }
}

/// Synthesizes a writable hybrid `Hand` profile routed to `route` (delegation stays forbidden).
pub(crate) fn synthesize_hand_profile(
    parent: &ProfileSnapshot,
    route: &HybridRoleRoute,
) -> ProfileSnapshot {
    let mut model_options = parent.model_options.clone();
    model_options.thinking_effort = route.thinking_effort;
    ProfileSnapshot {
        profile_id: parent.profile_id.clone(),
        config_revision: parent.config_revision,
        system_prompt: parent.system_prompt.clone(),
        model_id: route.model_id.clone(),
        tool_allowlist: delegation_denylist(&[])
            .tighten(&parent.tool_allowlist)
            .with_baseline_tools(),
        policy_mode: parent.policy_mode,
        max_steps: parent.max_steps,
        model_options,
    }
}

/// Builds a `VecDeque<PendingNormalTool>` preserving original call order across ordinary tools,
/// filesystem calls, and serial `delegate_hand` executions.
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
        } else if call.name == DELEGATE_HAND {
            queue.push_back(PendingNormalTool {
                slot_idx,
                route: ToolRoute::Hand,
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
    use vela_protocol::{ModelOptions, PolicyMode, ProfileId, ThinkingEffort};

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
        assert!(!synth.tool_allowlist.allows("delegate_eye"));
        assert!(!synth.tool_allowlist.allows("delegate_hand"));
    }

    #[test]
    fn eye_and_hand_profiles_apply_distinct_permissions_and_routes() {
        let parent = profile(PolicyMode::Interactive, ToolFilter::All);
        let route = HybridRoleRoute {
            model_id: "flash:p".to_owned(),
            thinking_effort: Some(ThinkingEffort::Low),
        };
        let eye = synthesize_eye_profile(&parent, &route);
        assert_eq!(eye.model_id, "flash:p");
        assert_eq!(eye.model_options.thinking_effort, Some(ThinkingEffort::Low));
        assert!(!eye.tool_allowlist.allows("edit"));
        assert!(!eye.tool_allowlist.allows("delegate_eye"));
        assert!(!eye.tool_allowlist.allows("delegate_hand"));
        assert!(!eye.tool_allowlist.allows("delegate_task"));

        let hand = synthesize_hand_profile(&parent, &route);
        assert_eq!(hand.model_id, "flash:p");
        assert_eq!(hand.policy_mode, PolicyMode::Interactive);
        assert!(hand.tool_allowlist.allows("files"));
        assert!(hand.tool_allowlist.allows("shell"));
        assert!(hand.tool_allowlist.allows("edit"));
        assert!(!hand.tool_allowlist.allows("delegate_eye"));
        assert!(!hand.tool_allowlist.allows("delegate_hand"));
        assert!(!hand.tool_allowlist.allows("delegate_task"));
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
