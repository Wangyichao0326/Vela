//! Partitioning, validation, and permission-scoped profile synthesis for `delegate_task` and `worker`.

use std::collections::VecDeque;

use vela_protocol::contracts::config::HybridRoleRoute;
use vela_protocol::contracts::tool::{
    DELEGATE_TASK, WORKER_TOOL, WorkerMode, is_worker_resume_placeholder,
};
use vela_protocol::{
    ModelFacingError, ProfileSnapshot, SessionId, SessionRole, ThinkingEffort, ToolArguments,
    ToolCall, ToolFilter, ToolResult,
};

use crate::run::phase::{PendingNormalTool, PendingSubAgent, ToolRoute};

/// Validated delegation call arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationCall {
    pub(crate) task: String,
    pub(crate) mode: WorkerMode,
    pub(crate) resume: Option<SessionId>,
    pub(crate) thinking_effort: Option<ThinkingEffort>,
}

fn worker_is_serial(call: &ToolCall) -> bool {
    if call.name != WORKER_TOOL {
        return false;
    }
    let ToolArguments::Valid(serde_json::Value::Object(map)) = &call.arguments else {
        return false;
    };
    map.get("mode")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|m| m == "write")
}

/// Extracts the exact `resume` `agent_id` from raw `worker` arguments for error annotations.
///
/// JSON `null`, placeholder strings, padded strings, and invalid values yield `None`; real
/// session IDs are returned unchanged and never trimmed.
pub(crate) fn raw_resume_agent_id(args: &ToolArguments) -> Option<SessionId> {
    let ToolArguments::Valid(serde_json::Value::Object(map)) = args else {
        return None;
    };
    let raw = map.get("resume")?.as_str()?;
    if is_worker_resume_placeholder(raw) || raw.is_empty() || raw.trim() != raw {
        return None;
    }
    SessionId::new(raw).ok()
}

/// Selects ordinary policy slots and parallel read-only delegation slots.
/// Filesystem calls and serial `worker` calls (`mode = "write"`) are queued in `build_normal_queue`;
/// read-only `worker` calls run in parallel whether or not they carry `resume`.
pub(crate) fn partition_tool_calls(tool_calls: &[ToolCall]) -> (Vec<usize>, Vec<usize>) {
    let mut normal = Vec::new();
    let mut subagents = Vec::new();
    for (idx, call) in tool_calls.iter().enumerate() {
        if call.name == DELEGATE_TASK || (call.name == WORKER_TOOL && !worker_is_serial(call)) {
            subagents.push(idx);
        } else if !matches!(call.name.as_str(), "files" | "edit" | WORKER_TOOL) {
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

/// Validates parallel read-only delegation calls, recording Tier 1 errors into `results`
/// and queueing valid invocations into `pending_children`.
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
            SessionRole::Manager => call.name == WORKER_TOOL && ctx.allowlist.allows(WORKER_TOOL),
            SessionRole::Standard => {
                call.name == DELEGATE_TASK && ctx.allowlist.allows(DELEGATE_TASK)
            }
            SessionRole::Worker => false,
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
        let parsed = if call.name == WORKER_TOOL {
            validate_worker_args(&call.arguments)
        } else {
            validate_delegate_task_args(&call.arguments)
        };
        match parsed {
            Ok(p) => queue.push_back(PendingSubAgent {
                slot_idx,
                task: p.task,
                mode: p.mode,
                resume: p.resume,
                thinking_effort: p.thinking_effort,
            }),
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

/// Validates a serial `worker` invocation (`mode = "write"`) before launch.
pub(crate) fn validate_worker_serial_call(
    parent_is_sub_session: bool,
    has_worker: bool,
    parent_allowlist: &ToolFilter,
    args: &ToolArguments,
) -> Result<DelegationCall, ModelFacingError> {
    if parent_is_sub_session {
        return Err(ModelFacingError::tool_not_found(
            "nested sub-agent delegation is forbidden inside sub-sessions",
        ));
    }
    if !has_worker {
        return Err(ModelFacingError::tool_not_found(
            "tool `worker` is not configured in this session",
        ));
    }
    if !parent_allowlist.allows(WORKER_TOOL) {
        return Err(ModelFacingError::tool_not_found(
            "tool `worker` is not allowed by profile",
        ));
    }
    validate_worker_args(args)
}

fn object_args(
    args: &ToolArguments,
) -> Result<&serde_json::Map<String, serde_json::Value>, ModelFacingError> {
    let value = match args {
        ToolArguments::Valid(val) => val,
        ToolArguments::Malformed { error, .. } => {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "malformed JSON arguments: {error}"
            )));
        }
    };
    value.as_object().ok_or_else(|| {
        ModelFacingError::invalid_tool_args("delegation arguments must be a JSON object")
    })
}

fn require_task(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, ModelFacingError> {
    let Some(task) = map.get("task").and_then(serde_json::Value::as_str) else {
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

/// Validates legacy `delegate_task` arguments (`{"task": "<non-empty>"}`).
pub(crate) fn validate_delegate_task_args(
    args: &ToolArguments,
) -> Result<DelegationCall, ModelFacingError> {
    let map = object_args(args)?;
    for key in map.keys() {
        if key != "task" {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "unexpected property {key:?} in delegation arguments"
            )));
        }
    }
    Ok(DelegationCall {
        task: require_task(map)?,
        mode: WorkerMode::ReadOnly,
        resume: None,
        thinking_effort: None,
    })
}

/// Validates unified `worker` arguments (`task`, optional `mode`, `resume`, `thinking_effort`).
pub(crate) fn validate_worker_args(
    args: &ToolArguments,
) -> Result<DelegationCall, ModelFacingError> {
    let map = object_args(args)?;
    for key in map.keys() {
        if !matches!(key.as_str(), "task" | "mode" | "resume" | "thinking_effort") {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "unexpected property {key:?} in worker arguments"
            )));
        }
    }
    let mode = match map.get("mode") {
        None | Some(serde_json::Value::Null) => WorkerMode::ReadOnly,
        Some(serde_json::Value::String(raw)) => match raw.as_str() {
            "read_only" => WorkerMode::ReadOnly,
            "write" => WorkerMode::Write,
            other => {
                return Err(ModelFacingError::invalid_tool_args(format!(
                    "invalid `mode` {other:?}; expected \"read_only\" or \"write\""
                )));
            }
        },
        Some(_) => {
            return Err(ModelFacingError::invalid_tool_args(
                "worker `mode` must be a string",
            ));
        }
    };
    let resume = match map.get("resume") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) if is_worker_resume_placeholder(raw) => None,
        Some(serde_json::Value::String(raw)) if !raw.is_empty() && raw.trim() == raw => {
            Some(SessionId::new(raw.as_str()).map_err(|_| {
                ModelFacingError::invalid_tool_args(format!(
                    "invalid `resume` agent_id {raw:?}; omit `resume` to create a new worker or pass the exact prior agent_id"
                ))
            })?)
        }
        Some(_) => {
            return Err(ModelFacingError::invalid_tool_args(
                "invalid `resume`: omit `resume` to create a new worker, or pass the exact non-empty agent_id string (no leading/trailing whitespace) returned by a prior worker in this conversation",
            ));
        }
    };
    let thinking_effort = match map.get("thinking_effort") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) => Some(ThinkingEffort::from_name(raw).ok_or_else(
            || {
                ModelFacingError::invalid_tool_args(format!(
                    "invalid `thinking_effort` {raw:?}; expected one of off, minimal, low, medium, high, xhigh, max"
                ))
            },
        )?),
        Some(_) => {
            return Err(ModelFacingError::invalid_tool_args(
                "worker `thinking_effort` must be a string",
            ));
        }
    };
    Ok(DelegationCall {
        task: require_task(map)?,
        mode,
        resume,
        thinking_effort,
    })
}

const fn effort_rank(effort: ThinkingEffort) -> u8 {
    match effort {
        ThinkingEffort::Off => 0,
        ThinkingEffort::Minimal => 1,
        ThinkingEffort::Low => 2,
        ThinkingEffort::Medium => 3,
        ThinkingEffort::High => 4,
        ThinkingEffort::XHigh => 5,
        ThinkingEffort::Max => 6,
    }
}

/// Resolves Manager's optional per-call `thinking_effort` against the worker model's capability.
/// Omitted effort stays `None` (provider auto/default). Unsupported tiers clamp to the nearest
/// allowed tier (tie-breaking toward lower effort).
pub(crate) fn resolve_delegated_effort(
    route: &HybridRoleRoute,
    requested: Option<ThinkingEffort>,
) -> Option<ThinkingEffort> {
    let req = requested?;
    if !route.thinking.supported {
        return None;
    }
    if route.thinking.allows_request(req) {
        return Some(req);
    }
    if route.thinking.supported_efforts.is_empty() {
        return None;
    }
    let req_rank = effort_rank(req);
    route
        .thinking
        .supported_efforts
        .iter()
        .copied()
        .min_by_key(|cand| {
            let rank = effort_rank(*cand);
            (rank.abs_diff(req_rank), rank)
        })
}

fn delegation_denylist(extra: &[&str]) -> ToolFilter {
    let mut denied: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
    for name in [DELEGATE_TASK, WORKER_TOOL] {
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
    let restricted_allowlist = delegation_denylist(&["edit"])
        .tighten(&parent.tool_allowlist)
        .tighten(&base_child.tool_allowlist)
        .with_baseline_tools();

    ProfileSnapshot {
        profile_id: base_child.profile_id.clone(),
        config_revision: base_child.config_revision,
        // Only a dedicated legacy subagent profile supplies child instructions.
        system_prompt: if base_child.profile_id == parent.profile_id {
            String::new()
        } else {
            base_child.system_prompt.clone()
        },
        model_id: base_child.model_id.clone(),
        tool_allowlist: restricted_allowlist,
        policy_mode: parent.policy_mode.strictest(base_child.policy_mode),
        max_steps: base_child.max_steps,
        model_options: base_child.model_options.clone(),
    }
}

/// Synthesizes a hybrid `Worker` profile routed to `route` with per-invocation effort.
///
/// Native `tool_allowlist` stays identical across `read_only` and `write` turns so resuming
/// preserves the static prompt cache; Orchestrator enforces read-only restrictions at runtime.
pub(crate) fn synthesize_worker_profile(
    parent: &ProfileSnapshot,
    route: &HybridRoleRoute,
    requested_effort: Option<ThinkingEffort>,
) -> ProfileSnapshot {
    let mut model_options = parent.model_options.clone();
    model_options.thinking_effort = resolve_delegated_effort(route, requested_effort);
    ProfileSnapshot {
        profile_id: parent.profile_id.clone(),
        config_revision: parent.config_revision,
        // Context supplies the worker prompt independently of the manager profile.
        system_prompt: String::new(),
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
/// filesystem calls, and serial `worker` executions (`mode = "write"`).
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
        } else if worker_is_serial(call) {
            queue.push_back(PendingNormalTool {
                slot_idx,
                route: ToolRoute::WorkerSerial,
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
    use vela_protocol::{ModelOptions, PolicyMode, ProfileId, ThinkingCapability, ToolCallId};

    use super::*;

    fn profile(policy_mode: PolicyMode, allowlist: ToolFilter) -> ProfileSnapshot {
        ProfileSnapshot {
            profile_id: ProfileId::new("p").unwrap_or_else(|e| unreachable!("{e}")),
            config_revision: 1,
            system_prompt: "Parent instructions".to_owned(),
            model_id: "m:p".to_owned(),
            tool_allowlist: allowlist,
            policy_mode,
            max_steps: 5,
            model_options: ModelOptions::default(),
        }
    }

    fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(id).unwrap_or_else(|e| unreachable!("{e}")),
            name: name.to_owned(),
            arguments: ToolArguments::Valid(args),
        }
    }

    #[test]
    fn partition_routes_read_only_parallel_and_write_serial() {
        let calls = vec![
            tool_call("1", "worker", json!({"task": "scan a"})),
            tool_call(
                "2",
                "worker",
                json!({"task": "scan b", "mode": "read_only"}),
            ),
            tool_call("3", "worker", json!({"task": "edit x", "mode": "write"})),
            tool_call(
                "4",
                "worker",
                json!({"task": "follow up", "resume": "child-1"}),
            ),
            tool_call("5", "delegate_task", json!({"task": "legacy"})),
            tool_call("6", "shell", json!({"command": "echo hi"})),
            tool_call("7", "worker", json!({"task": "null", "resume": null})),
            tool_call("8", "worker", json!({"task": "none", "resume": " NoNe "})),
            tool_call(
                "9",
                "worker",
                json!({"task": "initial", "resume": "INITIAL"}),
            ),
            tool_call(
                "10",
                "worker",
                json!({"task": "word null", "resume": "null"}),
            ),
            tool_call(
                "11",
                "worker",
                json!({"task": "write fresh", "mode": "write", "resume": "none"}),
            ),
            tool_call(
                "12",
                "worker",
                json!({"task": "write resume", "mode": "write", "resume": "child-1"}),
            ),
        ];
        let (normal, parallel) = partition_tool_calls(&calls);
        assert_eq!(normal, vec![5]);
        assert_eq!(parallel, vec![0, 1, 3, 4, 6, 7, 8, 9]);
        let queue = build_normal_queue(
            &calls,
            &normal,
            vec![vela_protocol::contracts::policy::ToolCallVerdict::Allow { matched_rule: None }],
        );
        let slots: Vec<_> = queue.iter().map(|entry| entry.slot_idx).collect();
        assert_eq!(slots, vec![2, 5, 10, 11]);
    }

    #[test]
    fn worker_profile_applies_mode_permissions_and_clamps_effort() {
        let parent = profile(PolicyMode::Interactive, ToolFilter::All);
        let route = HybridRoleRoute {
            model_id: "flash:p".to_owned(),
            thinking: ThinkingCapability {
                supported: true,
                supported_efforts: vec![ThinkingEffort::Low, ThinkingEffort::High],
                default_effort: None,
            },
        };
        let ro = synthesize_worker_profile(&parent, &route, Some(ThinkingEffort::Medium));
        assert_eq!(ro.system_prompt, "");
        assert_eq!(ro.model_id, "flash:p");
        assert_eq!(ro.model_options.thinking_effort, Some(ThinkingEffort::Low));
        assert!(ro.tool_allowlist.allows("edit"));
        assert!(!ro.tool_allowlist.allows("worker"));
        assert!(!ro.tool_allowlist.allows("delegate_task"));

        let rw = synthesize_worker_profile(&parent, &route, None);
        assert_eq!(rw.system_prompt, "");
        assert_eq!(rw.model_options.thinking_effort, None);
        assert_eq!(rw.tool_allowlist, ro.tool_allowlist);
        assert!(rw.tool_allowlist.allows("files"));
        assert!(rw.tool_allowlist.allows("shell"));
        assert!(rw.tool_allowlist.allows("edit"));
        assert!(!rw.tool_allowlist.allows("worker"));
        assert!(!rw.tool_allowlist.allows("delegate_task"));
    }

    #[test]
    fn child_files_and_shell_are_available_but_edit_stays_disabled() {
        let parent = profile(PolicyMode::Interactive, ToolFilter::All);
        let restricted = synthesize_restricted_subagent_profile(&parent, &parent);
        assert_eq!(restricted.system_prompt, "");
        assert!(restricted.tool_allowlist.allows("files"));
        assert!(restricted.tool_allowlist.allows("shell"));
        assert!(restricted.tool_allowlist.allows("web_search"));
        assert!(!restricted.tool_allowlist.allows("edit"));
        assert!(!restricted.tool_allowlist.allows("worker"));
        assert!(!restricted.tool_allowlist.allows("delegate_task"));
    }

    #[test]
    fn dedicated_legacy_profile_keeps_its_own_instructions() {
        let parent = profile(PolicyMode::Interactive, ToolFilter::All);
        let mut child = parent.clone();
        child.profile_id = ProfileId::new("researcher").unwrap_or_else(|e| unreachable!("{e}"));
        child.system_prompt = "Cite primary sources".to_owned();
        let restricted = synthesize_restricted_subagent_profile(&parent, &child);
        assert_eq!(restricted.system_prompt, child.system_prompt);
    }

    #[test]
    fn argument_validation_handles_mode_resume_and_rejects_unknown_fields() {
        assert!(
            validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "scan"}))).is_ok()
        );
        assert!(validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "  "}))).is_err());
        assert!(
            validate_delegate_task_args(&ToolArguments::Valid(json!({"task": "a", "extra": 1})))
                .is_err()
        );
        assert!(
            validate_worker_args(&ToolArguments::Valid(json!({
                "task": "patch",
                "mode": "write",
                "resume": "child-1",
                "thinking_effort": "high"
            })))
            .is_ok()
        );
        assert!(
            validate_worker_args(&ToolArguments::Valid(json!({"task": "x", "mode": "bad"})))
                .is_err()
        );
        assert!(
            validate_worker_args(&ToolArguments::Valid(
                json!({"task": "x", "thinking_effort": "turbo"})
            ))
            .is_err()
        );
    }

    #[test]
    fn worker_args_resume_and_optional_effort_rules() {
        let parse = |v: serde_json::Value| validate_worker_args(&ToolArguments::Valid(v));

        // Omitted resume -> new read-only worker, omitted effort -> None.
        let fresh = parse(json!({"task": "scan"}))
            .unwrap_or_else(|e| unreachable!("omitted optional fields must be valid: {e}"));
        assert_eq!(fresh.resume, None);
        assert_eq!(fresh.mode, WorkerMode::ReadOnly);
        assert_eq!(fresh.thinking_effort, None);

        // JSON null and placeholder strings are treated exactly like omitted resume.
        assert_placeholder_resume_is_fresh(&parse);

        // Non-placeholder strings that merely contain a placeholder stay exact session IDs.
        let named = parse(json!({"task": "follow up", "resume": "none-ish"}))
            .unwrap_or_else(|e| unreachable!("exact agent_id must be valid: {e}"));
        assert_eq!(
            named.resume.as_ref().map(SessionId::as_str),
            Some("none-ish")
        );

        // Valid resume without effort, and with explicit effort on resume.
        let resumed = parse(json!({"task": "follow up", "resume": "child-1"}))
            .unwrap_or_else(|e| unreachable!("exact agent_id resume must be valid: {e}"));
        assert_eq!(
            resumed.resume.as_ref().map(SessionId::as_str),
            Some("child-1")
        );
        assert_eq!(resumed.thinking_effort, None);
        let with_effort = parse(json!({
            "task": "follow up",
            "resume": "child-1",
            "thinking_effort": "high"
        }))
        .unwrap_or_else(|e| unreachable!("explicit thinking_effort on resume must be valid: {e}"));
        assert_eq!(with_effort.thinking_effort, Some(ThinkingEffort::High));
        let create_effort =
            parse(json!({"task": "edit", "mode": "write", "thinking_effort": "low"}))
                .unwrap_or_else(|e| {
                    unreachable!("explicit thinking_effort on create must be valid: {e}")
                });
        assert_eq!(create_effort.thinking_effort, Some(ThinkingEffort::Low));

        // Invalid resume values: non-string, empty, whitespace-only, padded.
        for bad_resume in [
            json!(123),
            json!(""),
            json!("   "),
            json!(" child-1"),
            json!("child-1 "),
        ] {
            let Err(err) = parse(json!({"task": "x", "resume": bad_resume})) else {
                unreachable!("invalid resume must be rejected");
            };
            assert_eq!(err.code, vela_protocol::ModelErrorCode::InvalidToolArgs);
            assert!(
                err.retryable,
                "InvalidToolArgs is recoverable by fixing the call"
            );
            assert!(
                err.message.contains("omit `resume`"),
                "hint must mention omitting resume: {}",
                err.message
            );
        }

        // Explicit null for mode/thinking_effort behaves like omitted (schema still prefers strings).
        let null_opts = parse(json!({"task": "x", "mode": null, "thinking_effort": null}))
            .unwrap_or_else(|e| {
                unreachable!("null mode/thinking_effort stay default-compatible: {e}")
            });
        assert_eq!(null_opts.mode, WorkerMode::ReadOnly);
        assert_eq!(null_opts.thinking_effort, None);
    }

    fn assert_placeholder_resume_is_fresh(
        parse: &impl Fn(serde_json::Value) -> Result<DelegationCall, ModelFacingError>,
    ) {
        for placeholder in [
            json!(null),
            json!("none"),
            json!("initial"),
            json!("null"),
            json!(" None "),
            json!("INITIAL"),
            json!("NuLl"),
        ] {
            let fresh = parse(json!({"task": "scan", "resume": placeholder}))
                .unwrap_or_else(|e| unreachable!("placeholder resume must be omitted: {e}"));
            assert_eq!(fresh.resume, None, "{placeholder}");
            assert_eq!(fresh.mode, WorkerMode::ReadOnly, "{placeholder}");
            assert_eq!(fresh.thinking_effort, None, "{placeholder}");
        }
    }

    #[test]
    fn raw_resume_agent_id_skips_placeholders_and_keeps_exact_ids() {
        let extract = |v: serde_json::Value| raw_resume_agent_id(&ToolArguments::Valid(v));
        assert_eq!(
            extract(json!({"task": "x", "resume": "child-1"}))
                .as_ref()
                .map(SessionId::as_str),
            Some("child-1")
        );
        for omitted in [
            json!(null),
            json!("none"),
            json!(" None "),
            json!("initial"),
            json!("NULL"),
            json!(""),
            json!(" child-1"),
            json!("child-1 "),
            json!(7),
        ] {
            assert_eq!(
                extract(json!({"task": "x", "resume": omitted})),
                None,
                "{omitted}"
            );
        }
        assert_eq!(extract(json!({"task": "x"})), None);
    }
}
