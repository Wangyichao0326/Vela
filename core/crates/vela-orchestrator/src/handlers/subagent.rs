//! Single-level read-only `SubAgent` spawning, concurrency queueing, cancellation, and wakeup.

use std::time::Instant;

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::config::ConfigGetProfile;
use vela_protocol::contracts::orchestrator::RunStarted;
use vela_protocol::contracts::session::{SessionCreate, SessionMeta};
use vela_protocol::contracts::tool::{ToolFinished, ToolStarted, summarize_tool_arguments};
use vela_protocol::{
    BusError, CancelReason, CancellationToken, ConversationMessage, Envelope, MessageId,
    ModelFacingError, ProfileId, ProfileSnapshot, RunId, RunOutcome, StepIndex, SystemError,
    TokenUsage, ToolArguments, ToolCallId, ToolResult, ToolRiskLevel, TraceContext,
};

use crate::handlers::{settlement, step, tool_exec};
use crate::run::RunState;
use crate::run::phase::{ChildTaskState, ExecutingToolsState, PendingSubAgent, StepPhase};
use crate::run::settlement::build_child_completion_result;
use crate::run::state::TerminalIntent;
use crate::run::subagent::synthesize_restricted_subagent_profile;
use crate::run::working_state::init_working_state;
use crate::service::{OrchestratorServiceState, ReplyTargetRoute, allocate_run_id};

enum ChildProfileStep {
    FetchProfile(ProfileId, TraceContext),
    UseParentProfile,
}

pub(crate) struct ChildSettlementInfo<'a> {
    pub(crate) parent_run_id: RunId,
    pub(crate) slot_idx: usize,
    pub(crate) child_run_id: RunId,
    pub(crate) outcome: &'a RunOutcome,
    pub(crate) final_text: Option<&'a str>,
}

struct SpawnDispatchRequest {
    pending: PendingSubAgent,
    parent_session_id: vela_protocol::SessionId,
    working_directory: std::path::PathBuf,
    default_profile_id: ProfileId,
    trace: TraceContext,
}

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) {
    let op_create = bus.registry().reply_opcode::<SessionCreate>();
    table.on_reply::<SessionCreate>(op_create, |ctx, env| {
        handle_session_create_reply(ctx, env.meta.correlation_id, env.payload);
    });
}

/// The orchestrator owns the entire `delegate_task` lifecycle, including queueing and
/// validation failures. All events use the parent step trace, never the child's trace.
pub(super) fn publish_delegations(
    bus: &BusHandle,
    trace: &TraceContext,
    exec: &ExecutingToolsState,
    indices: &[usize],
) {
    for &slot in indices {
        let call = &exec.assistant_msg.tool_calls[slot];
        let args_summary = match &call.arguments {
            ToolArguments::Valid(args) => summarize_tool_arguments(&call.name, args),
            ToolArguments::Malformed { .. } => String::new(),
        };
        bus.publish_event(&Envelope::new(
            trace.clone(),
            ToolStarted {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                risk_level: ToolRiskLevel::ReadOnly,
                args_summary,
                command: None,
            },
        ));
        if exec.results[slot].is_some() {
            publish_finished(bus, trace, exec, slot);
        }
    }
}

fn publish_finished(
    bus: &BusHandle,
    trace: &TraceContext,
    exec: &ExecutingToolsState,
    slot: usize,
) {
    let Some(result) = &exec.results[slot] else {
        return;
    };
    bus.publish_event(&Envelope::new(
        trace.clone(),
        ToolFinished::from_outcome(&result.tool_call_id, &result.tool_name, &result.outcome),
    ));
}

/// Spawns queued single-level `SubAgent` tasks up to `max_concurrent_subagents_per_step` and
/// `max_active_runs`.
pub(crate) fn advance_subagent_queue(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
) {
    if ctx.state.shutting_down {
        return;
    }

    while let Some(req_info) = take_next_spawn_request(ctx, parent_run_id) {
        dispatch_single_subagent_create(ctx, parent_run_id, req_info);
    }
}

fn take_next_spawn_request(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
) -> Option<SpawnDispatchRequest> {
    let max_per_step = ctx.state.config.max_concurrent_subagents_per_step.max(1) as usize;
    let max_active = ctx.state.config.max_active_runs.max(1) as usize;
    if ctx.state.active_and_pending_count() >= max_active {
        return None;
    }

    let subagent_prof = ctx.state.config.subagent_profile.clone();
    let parent = ctx.state.runs.get_mut(parent_run_id)?;
    if parent.is_settling() {
        return None;
    }

    let parent_session_id = parent.session_id.clone();
    let working_directory = parent.working_directory.clone();
    let default_profile_id = subagent_prof.unwrap_or_else(|| parent.profile.profile_id.clone());
    let trace = parent.trace_step();

    let pending = {
        let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
            return None;
        };
        if exec.active_children.len() >= max_per_step {
            return None;
        }
        exec.pending_children.pop_front()?
    };

    Some(SpawnDispatchRequest {
        pending,
        parent_session_id,
        working_directory,
        default_profile_id,
        trace,
    })
}

fn dispatch_single_subagent_create(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    info: SpawnDispatchRequest,
) {
    let child_task_id = ctx.state.next_seq_id();
    let req = SessionCreate {
        title: None,
        folder_id: None,
        working_directory: Some(info.working_directory),
        default_profile_id: Some(info.default_profile_id),
        parent_session_id: Some(info.parent_session_id),
        parent_run_id: Some(parent_run_id.clone()),
    };

    let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
        return;
    };
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        return;
    };
    exec.active_children.insert(
        child_task_id,
        ChildTaskState::Spawning {
            slot_idx: info.pending.slot_idx,
            task: info.pending.task,
            child_session_id: None,
        },
    );
    ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_add(1);

    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(info.trace, req))
    {
        Ok(msg_id) => ctx.state.track_reply(
            msg_id,
            ReplyTargetRoute::SubAgentSpawn {
                parent_run_id: parent_run_id.clone(),
                child_task_id,
            },
        ),
        Err(bus_err) => fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            format!("bus error creating sub-session: {bus_err}"),
        ),
    }
}

fn handle_session_create_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<SessionMeta, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::SubAgentSpawn {
        parent_run_id,
        child_task_id,
    }) = ctx.state.take_reply_route(corr_id)
    else {
        return;
    };

    let meta = match flatten_reply(payload) {
        Ok(m) => m,
        Err(err) => {
            fail_spawning_child(ctx, &parent_run_id, child_task_id, err.to_string());
            return;
        }
    };

    let Some(next_step) =
        record_child_session_and_check_profile(ctx, &parent_run_id, child_task_id, meta.session_id)
    else {
        return;
    };

    match next_step {
        ChildProfileStep::FetchProfile(profile_id, trace) => {
            request_subagent_profile(ctx, &parent_run_id, child_task_id, profile_id, trace);
        }
        ChildProfileStep::UseParentProfile => {
            if let Some(base_profile) = ctx
                .state
                .runs
                .get(&parent_run_id)
                .map(|r| r.profile.clone())
            {
                launch_child_run(ctx, &parent_run_id, child_task_id, &base_profile);
            } else {
                ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
            }
        }
    }
}

fn record_child_session_and_check_profile(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    session_id: vela_protocol::SessionId,
) -> Option<ChildProfileStep> {
    let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    if parent.is_settling() || ctx.state.shutting_down {
        fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            "parent run cancelled during sub-session creation".to_owned(),
        );
        return None;
    }
    let trace = parent.trace_step();
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let Some(ChildTaskState::Spawning {
        child_session_id, ..
    }) = exec.active_children.get_mut(&child_task_id)
    else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    *child_session_id = Some(session_id);
    match ctx.state.config.subagent_profile.clone() {
        Some(pid) => Some(ChildProfileStep::FetchProfile(pid, trace)),
        None => Some(ChildProfileStep::UseParentProfile),
    }
}

fn request_subagent_profile(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    profile_id: ProfileId,
    trace: TraceContext,
) {
    let req = ConfigGetProfile {
        profile_id: Some(profile_id),
    };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(msg_id) => ctx.state.track_reply(
            msg_id,
            ReplyTargetRoute::SubAgentSpawn {
                parent_run_id: parent_run_id.clone(),
                child_task_id,
            },
        ),
        Err(bus_err) => fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            format!("bus error loading subagent profile: {bus_err}"),
        ),
    }
}

pub(crate) fn handle_subagent_profile_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    payload: Result<Result<ProfileSnapshot, SystemError>, BusError>,
) {
    match flatten_reply(payload) {
        Ok(base_profile) => launch_child_run(ctx, parent_run_id, child_task_id, &base_profile),
        Err(err) => fail_spawning_child(ctx, parent_run_id, child_task_id, err.to_string()),
    }
}

fn launch_child_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    base_child_profile: &ProfileSnapshot,
) {
    let Some((child_run, input, parent_tool_call_id)) =
        build_and_register_child_run(ctx, parent_run_id, child_task_id, base_child_profile)
    else {
        return;
    };

    let child_run_id = child_run.run_id.clone();
    let child_sid = child_run.session_id.clone();
    let root_sid = child_run.root_session_id.clone();
    let profile_id = child_run.profile.profile_id.clone();
    let child_trace = child_run.trace_run();

    ctx.state.runs.insert(child_run);
    ctx.state.metrics.record_subagent_spawned();
    ctx.state.sync_counts();

    debug!(
        parent_run_id = %parent_run_id,
        child_run_id = %child_run_id,
        child_session_id = %child_sid,
        "launched single-level read-only sub-agent run"
    );

    ctx.bus.publish_event(&Envelope::new(
        child_trace,
        RunStarted {
            session_id: child_sid,
            root_session_id: root_sid,
            run_id: child_run_id.clone(),
            parent_run_id: Some(parent_run_id.clone()),
            parent_tool_call_id: Some(parent_tool_call_id),
            profile_id,
        },
    ));
    step::send_append_user_message(ctx, &child_run_id, input);
}

fn build_and_register_child_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    base_child_profile: &ProfileSnapshot,
) -> Option<(RunState, ConversationMessage, ToolCallId)> {
    let parent = ctx.state.runs.get_mut(parent_run_id)?;
    if parent.is_settling() || ctx.state.shutting_down {
        fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            "parent run cancelled before sub-agent launch".to_owned(),
        );
        return None;
    }

    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let Some(ChildTaskState::Spawning {
        slot_idx,
        task,
        child_session_id: Some(child_sid),
    }) = exec.active_children.get(&child_task_id).cloned()
    else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };

    let parent_tool_call_id = exec.assistant_msg.tool_calls[slot_idx].id.clone();
    let child_run_id = allocate_run_id();
    exec.active_children
        .insert(child_task_id, ChildTaskState::Running);
    exec.active_child_runs
        .insert(child_run_id.clone(), child_task_id);
    ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);

    let restricted = synthesize_restricted_subagent_profile(&parent.profile, base_child_profile);
    let policy_mode_limit = ctx
        .state
        .config
        .subagent_profile
        .as_ref()
        .map(|_| base_child_profile.policy_mode);
    let policy_mode = policy_mode_limit.map_or(parent.policy_mode, |limit| {
        parent.policy_mode.strictest(limit)
    });
    let root_sid = parent.root_session_id.clone();
    let parent_sid = parent.session_id.clone();

    ctx.state.locks.promote_to_active(
        &child_sid,
        child_run_id.clone(),
        root_sid.clone(),
        Some(parent_sid),
    );

    let input = ConversationMessage::user_text(task);
    let working_state = init_working_state(&input, ctx.state.config.working_state_goal_max_chars);

    let child_run = RunState {
        run_id: child_run_id,
        session_id: child_sid,
        root_session_id: root_sid.clone(),
        parent_run_id: Some(parent_run_id.clone()),
        parent_link: Some((parent_run_id.clone(), slot_idx)),
        profile: restricted,
        policy_mode,
        policy_mode_limit,
        working_directory: parent.working_directory.clone(),
        workspace_roots: parent.workspace_roots.clone(),
        step_index: StepIndex::FIRST,
        expected_seq: 0,
        committed_delta: None,
        last_usage: None,
        last_usage_seq: None,
        total_usage: TokenUsage::default(),
        working_state,
        cancellation: CancellationToken::new(),
        started_at: Instant::now(),
        phase: StepPhase::AppendingUserInput(input.clone()),
        terminal_intent: None,
        last_assistant_text: None,
        pages: crate::run::pages::Pages::new(ctx.state.version_salts.for_session(&root_sid)),
        headroom: 0,
        native_tools: Vec::new(),
        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
        had_side_effects_on_cancel: false,
    };
    Some((child_run, input, parent_tool_call_id))
}

/// Wakes the parent run directly in memory when a child run settles into any terminal state.
pub(crate) fn on_child_run_settled(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    info: &ChildSettlementInfo<'_>,
) {
    {
        let Some(parent) = ctx.state.runs.get_mut(&info.parent_run_id) else {
            return;
        };
        let trace = parent.trace_step();
        let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
            return;
        };
        let Some(task_id) = exec.active_child_runs.remove(&info.child_run_id) else {
            return;
        };
        exec.active_children.remove(&task_id);
        let call = &exec.assistant_msg.tool_calls[info.slot_idx];
        let limit = exec.slot_limit;
        let result = build_child_completion_result(call, info.outcome, info.final_text);
        exec.record_result(info.slot_idx, result, limit);
        publish_finished(&ctx.bus, &trace, exec, info.slot_idx);
    }

    if ctx
        .state
        .runs
        .get(&info.parent_run_id)
        .is_some_and(RunState::is_settling)
    {
        settlement::try_settle_executing_cancel(ctx, &info.parent_run_id);
        return;
    }

    advance_subagent_queue(ctx, &info.parent_run_id);
    tool_exec::maybe_commit_executing_step(ctx, &info.parent_run_id);
}

/// Immediately drops `Spawning` child entries and cascades cancellation to `Running` child runs.
pub(crate) fn cancel_executing_children(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    reason: CancelReason,
) {
    let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
        return;
    };
    let trace = parent.trace_step();
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        return;
    };
    let mut unstarted: Vec<_> = exec
        .pending_children
        .drain(..)
        .map(|item| item.slot_idx)
        .collect();
    let active = exec.active_children.len();
    exec.active_children.retain(|_, task| match task {
        ChildTaskState::Spawning { slot_idx, .. } => {
            unstarted.push(*slot_idx);
            false
        }
        ChildTaskState::Running => true,
    });
    let spawning = active - exec.active_children.len();
    if spawning > 0 {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(spawning);
        // Late SessionCreate/ConfigGetProfile replies must not release a second slot.
        ctx.state.correlation_routes.retain(|_, route| {
            !matches!(route, ReplyTargetRoute::SubAgentSpawn { parent_run_id: id, .. } if id == parent_run_id)
        });
    }
    for slot_idx in unstarted {
        let call = &exec.assistant_msg.tool_calls[slot_idx];
        let limit = exec.slot_limit;
        let result = build_child_completion_result(
            call,
            &RunOutcome::Cancelled {
                reason,
                total_steps: 0,
            },
            None,
        );
        exec.record_result(slot_idx, result, limit);
        publish_finished(&ctx.bus, &trace, exec, slot_idx);
    }
    let running_children = exec.active_child_runs.keys().cloned().collect::<Vec<_>>();
    for child_id in running_children {
        settlement::interrupt_with_intent(
            ctx,
            &child_id,
            reason,
            TerminalIntent::Cancelled { reason },
        );
    }
}

fn fail_spawning_child(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    message: String,
) {
    {
        let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
            ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
            return;
        };
        let trace = parent.trace_step();
        let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
            ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
            return;
        };
        if let Some(ChildTaskState::Spawning { slot_idx, .. }) =
            exec.active_children.remove(&child_task_id)
        {
            ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
            let call = &exec.assistant_msg.tool_calls[slot_idx];
            let limit = exec.slot_limit;
            let result = ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                ModelFacingError::sub_agent_failed(message, false),
            );
            exec.record_result(slot_idx, result, limit);
            publish_finished(&ctx.bus, &trace, exec, slot_idx);
        }
    }

    if ctx
        .state
        .runs
        .get(parent_run_id)
        .is_some_and(RunState::is_settling)
    {
        settlement::try_settle_executing_cancel(ctx, parent_run_id);
        return;
    }
    advance_subagent_queue(ctx, parent_run_id);
    tool_exec::maybe_commit_executing_step(ctx, parent_run_id);
}

fn flatten_reply<T>(payload: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}
