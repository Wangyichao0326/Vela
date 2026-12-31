//! Single-level `Worker` (read-only parallel, write serial) and legacy `delegate_task` lifecycle.

use std::time::Instant;

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::config::{ConfigGetProfile, HybridSnapshot};
use vela_protocol::contracts::orchestrator::RunStarted;
use vela_protocol::contracts::session::{
    LoadView, SessionCreate, SessionLoad, SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{
    ToolFinished, ToolStarted, WorkerMode, delegation_task, summarize_tool_arguments,
};
use vela_protocol::{
    BusError, CancelReason, CancellationToken, ConversationMessage, Envelope, MessageId,
    ModelErrorCode, ModelFacingError, ProfileId, ProfileSnapshot, RunId, RunOutcome, SessionId,
    SessionRole, StepIndex, SystemError, ThinkingEffort, TokenUsage, ToolArguments, ToolCallId,
    ToolResult, ToolRiskLevel, TraceContext,
};

use crate::handlers::{settlement, step, tool_exec};
use crate::run::RunState;
use crate::run::phase::{ChildTaskState, ExecutingToolsState, PendingSubAgent, StepPhase};
use crate::run::settlement::{build_child_completion_result, prefix_worker_agent_id};
use crate::run::state::{TerminalIntent, WorkerBudget};
use crate::run::subagent::{
    DelegationCall, synthesize_restricted_subagent_profile, synthesize_worker_profile,
};
use crate::run::working_state::init_working_state;
use crate::service::{OrchestratorServiceState, ReplyTargetRoute, allocate_run_id};

enum ChildProfileStep {
    FetchProfile(ProfileId, TraceContext),
    LaunchWorker,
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
    parent_session_id: SessionId,
    working_directory: std::path::PathBuf,
    default_profile_id: ProfileId,
    role: SessionRole,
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

/// Publishes start/immediate-finish lifecycle events for parallel delegation slots.
pub(super) fn publish_delegations(
    bus: &BusHandle,
    trace: &TraceContext,
    exec: &ExecutingToolsState,
    indices: &[usize],
) {
    for &slot in indices {
        publish_started(bus, trace, exec, slot, ToolRiskLevel::ReadOnly);
        if exec.results[slot].is_some() {
            publish_finished(bus, trace, exec, slot);
        }
    }
}

pub(super) fn publish_worker_started(
    bus: &BusHandle,
    trace: &TraceContext,
    exec: &ExecutingToolsState,
    slot: usize,
    risk_level: ToolRiskLevel,
) {
    publish_started(bus, trace, exec, slot, risk_level);
}

fn publish_started(
    bus: &BusHandle,
    trace: &TraceContext,
    exec: &ExecutingToolsState,
    slot: usize,
    risk_level: ToolRiskLevel,
) {
    let call = &exec.assistant_msg.tool_calls[slot];
    let (args_summary, task) = match &call.arguments {
        ToolArguments::Valid(args) => (
            summarize_tool_arguments(&call.name, args),
            delegation_task(&call.name, args).map(str::to_owned),
        ),
        ToolArguments::Malformed { .. } => (String::new(), None),
    };
    bus.publish_event(&Envelope::new(
        trace.clone(),
        ToolStarted {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            risk_level,
            args_summary,
            command: None,
            task,
        },
    ));
}

pub(super) fn publish_finished(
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

/// Spawns queued parallel read-only calls (`worker` with `read_only` or omitted `mode`, fresh or
/// resumed, and `delegate_task`) up to `max_concurrent_subagents_per_step` and `max_active_runs`.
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

/// Spawns a serial `worker` call (`mode = "write"`) occupying `in_flight_normal`.
pub(crate) fn dispatch_serial_worker_create(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    slot_idx: usize,
    call: DelegationCall,
) {
    if ctx.state.shutting_down {
        return;
    }
    let Some((parent_session_id, working_directory, default_profile_id, trace)) =
        ctx.state.runs.get(parent_run_id).map(|parent| {
            (
                parent.session_id.clone(),
                parent.working_directory.clone(),
                parent.profile.profile_id.clone(),
                parent.trace_step(),
            )
        })
    else {
        return;
    };
    dispatch_single_subagent_create(
        ctx,
        parent_run_id,
        SpawnDispatchRequest {
            pending: PendingSubAgent {
                slot_idx,
                task: call.task,
                mode: call.mode,
                resume: call.resume,
                thinking_effort: call.thinking_effort,
            },
            parent_session_id,
            working_directory,
            default_profile_id,
            role: SessionRole::Worker,
            trace,
        },
    );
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
    let hybrid_active = parent.hybrid.is_active();
    let default_profile_id = if hybrid_active {
        parent.profile.profile_id.clone()
    } else {
        subagent_prof.unwrap_or_else(|| parent.profile.profile_id.clone())
    };
    let role = if hybrid_active {
        SessionRole::Worker
    } else {
        SessionRole::Standard
    };
    let trace = parent.trace_step();
    let pending = {
        let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
            return None;
        };
        let active_parallel = exec
            .active_children
            .values()
            .filter(|t| t.counts_toward_parallel_limit())
            .count();
        if active_parallel >= max_per_step {
            return None;
        }
        exec.pending_children.pop_front()?
    };
    Some(SpawnDispatchRequest {
        pending,
        parent_session_id,
        working_directory,
        default_profile_id,
        role,
        trace,
    })
}

fn dispatch_single_subagent_create(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    info: SpawnDispatchRequest,
) {
    let child_task_id = ctx.state.next_seq_id();
    if let Some(resume_sid) = info.pending.resume.clone() {
        dispatch_resume_load(ctx, parent_run_id, child_task_id, resume_sid, info);
        return;
    }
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
            mode: info.pending.mode,
            resume: None,
            thinking_effort: info.pending.thinking_effort,
            role: info.role,
            child_session_id: None,
        },
    );
    ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_add(1);
    send_spawn_command(ctx, parent_run_id, child_task_id, info.trace, req);
}

fn dispatch_resume_load(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    resume_sid: SessionId,
    info: SpawnDispatchRequest,
) {
    if let Err(reason) = ctx
        .state
        .locks
        .try_acquire_pending(&resume_sid, child_task_id)
    {
        fail_slot_immediately(
            ctx,
            parent_run_id,
            info.pending.slot_idx,
            ModelFacingError::sub_agent_failed(
                format!(
                    "[agent_id={resume_sid}]\nworker session {resume_sid} is busy ({reason}); no worker was started, retry shortly or omit `resume` to create a new worker"
                ),
                true,
            ),
        );
        return;
    }
    let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
        ctx.state
            .locks
            .release_pending_if_matches(&resume_sid, child_task_id);
        return;
    };
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        ctx.state
            .locks
            .release_pending_if_matches(&resume_sid, child_task_id);
        return;
    };
    exec.active_children.insert(
        child_task_id,
        ChildTaskState::Spawning {
            slot_idx: info.pending.slot_idx,
            task: info.pending.task,
            mode: info.pending.mode,
            resume: Some(resume_sid.clone()),
            thinking_effort: info.pending.thinking_effort,
            role: info.role,
            child_session_id: Some(resume_sid.clone()),
        },
    );
    ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_add(1);
    let req = SessionLoad {
        session_id: resume_sid,
        view: LoadView::Effective,
        include_trashed: false,
    };
    send_spawn_command(ctx, parent_run_id, child_task_id, info.trace, req);
}

fn send_spawn_command<C>(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    trace: TraceContext,
    req: C,
) where
    C: vela_protocol::Command + 'static,
{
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
            ModelFacingError::sub_agent_failed(
                format!("bus error spawning worker: {bus_err}"),
                false,
            ),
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
            fail_spawning_child(
                ctx,
                &parent_run_id,
                child_task_id,
                ModelFacingError::sub_agent_failed(err.to_string(), false),
            );
            return;
        }
    };
    advance_after_session_ready(ctx, &parent_run_id, child_task_id, meta.session_id);
}

pub(super) fn handle_child_session_load_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    payload: Result<Result<SessionLoadResult, SystemError>, BusError>,
) {
    let loaded = match flatten_reply(payload) {
        Ok(res) => res,
        Err(err) => {
            let error = match &err {
                SystemError::SessionNotFound(missing_id) => {
                    ModelFacingError::invalid_tool_args(format!(
                        "resume agent_id `{missing_id}` was not found in this conversation; no worker was started, pass the exact agent_id returned by a prior worker in this conversation or omit `resume` to create a new worker"
                    ))
                }
                _ => ModelFacingError::sub_agent_failed(err.to_string(), false),
            };
            fail_spawning_child(ctx, parent_run_id, child_task_id, error);
            return;
        }
    };
    let ownership_ok = ctx.state.runs.get(parent_run_id).is_some_and(|parent| {
        loaded.meta.parent_session_id.as_ref() == Some(&parent.session_id)
            && loaded.meta.root_session_id == parent.root_session_id
    });
    if !ownership_ok {
        fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            ModelFacingError::invalid_tool_args(format!(
                "agent_id `{}` does not belong to this session; no worker was started, pass the exact agent_id returned by a prior worker in this conversation or omit `resume` to create a new worker",
                loaded.meta.session_id
            )),
        );
        return;
    }
    advance_after_session_ready(ctx, parent_run_id, child_task_id, loaded.meta.session_id);
}

fn advance_after_session_ready(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    session_id: SessionId,
) {
    let Some(next_step) =
        record_child_session_and_check_profile(ctx, parent_run_id, child_task_id, session_id)
    else {
        return;
    };
    match next_step {
        ChildProfileStep::FetchProfile(profile_id, trace) => {
            request_subagent_profile(ctx, parent_run_id, child_task_id, profile_id, trace);
        }
        ChildProfileStep::LaunchWorker => {
            launch_child_run(ctx, parent_run_id, child_task_id, None);
        }
    }
}

fn record_child_session_and_check_profile(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    session_id: SessionId,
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
            ModelFacingError::sub_agent_failed("parent run cancelled during worker setup", false),
        );
        return None;
    }
    let trace = parent.trace_step();
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let Some(ChildTaskState::Spawning {
        role,
        child_session_id,
        ..
    }) = exec.active_children.get_mut(&child_task_id)
    else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let role = *role;
    *child_session_id = Some(session_id);
    if role == SessionRole::Worker {
        return Some(ChildProfileStep::LaunchWorker);
    }
    let profile_id = ctx
        .state
        .config
        .subagent_profile
        .clone()
        .unwrap_or_else(|| parent.profile.profile_id.clone());
    Some(ChildProfileStep::FetchProfile(profile_id, trace))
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
    send_spawn_command(ctx, parent_run_id, child_task_id, trace, req);
}

pub(crate) fn handle_subagent_profile_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    payload: Result<Result<ProfileSnapshot, SystemError>, BusError>,
) {
    match flatten_reply(payload) {
        Ok(base_profile) => {
            launch_child_run(ctx, parent_run_id, child_task_id, Some(&base_profile));
        }
        Err(err) => fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            ModelFacingError::sub_agent_failed(err.to_string(), false),
        ),
    }
}

fn launch_child_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    base_child_profile: Option<&ProfileSnapshot>,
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
    let allow_write = child_run.allow_write;
    let child_trace = child_run.trace_run();

    ctx.state.runs.insert(child_run);
    ctx.state.metrics.record_subagent_spawned();
    ctx.state.sync_counts();

    debug!(
        parent_run_id = %parent_run_id,
        child_run_id = %child_run_id,
        child_session_id = %child_sid,
        allow_write,
        "launched single-level worker/sub-agent run"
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

struct ChildLaunch {
    slot_idx: usize,
    task: String,
    mode: WorkerMode,
    thinking_effort: Option<ThinkingEffort>,
    role: SessionRole,
    child_session_id: SessionId,
}

impl ChildLaunch {
    fn allow_write(&self) -> bool {
        self.role == SessionRole::Worker && matches!(self.mode, WorkerMode::Write)
    }
}

fn resolve_child_profile(
    parent: &RunState,
    has_subagent_profile: bool,
    base_child_profile: Option<&ProfileSnapshot>,
    launch: &ChildLaunch,
) -> Result<
    (
        ProfileSnapshot,
        vela_protocol::PolicyMode,
        Option<vela_protocol::PolicyMode>,
    ),
    String,
> {
    if launch.role == SessionRole::Worker {
        let route = parent
            .hybrid
            .worker
            .as_ref()
            .ok_or_else(|| "hybrid worker model is no longer available".to_owned())?;
        Ok((
            synthesize_worker_profile(&parent.profile, route, launch.thinking_effort),
            parent.policy_mode,
            None,
        ))
    } else {
        let base_child_profile = base_child_profile.ok_or("missing legacy subagent profile")?;
        let limit = has_subagent_profile.then_some(base_child_profile.policy_mode);
        let mode = limit.map_or(parent.policy_mode, |l| parent.policy_mode.strictest(l));
        Ok((
            synthesize_restricted_subagent_profile(&parent.profile, base_child_profile),
            mode,
            limit,
        ))
    }
}

struct ChildSpec {
    child_session_id: SessionId,
    slot_idx: usize,
    task: String,
    role: SessionRole,
    allow_write: bool,
    worker_budget: Option<WorkerBudget>,
    profile: ProfileSnapshot,
    policy_mode: vela_protocol::PolicyMode,
    policy_mode_limit: Option<vela_protocol::PolicyMode>,
}

fn build_child_run_state(
    parent: &RunState,
    child_run_id: RunId,
    spec: ChildSpec,
    goal_max_chars: usize,
    salt: [u8; 16],
) -> (RunState, ConversationMessage) {
    let goal_input = ConversationMessage::user_text(spec.task.clone());
    let working_state = init_working_state(&goal_input, goal_max_chars);
    let text = if spec.role == SessionRole::Worker {
        let mode_header = if spec.allow_write {
            "[mode=write] Write access is enabled for this turn."
        } else {
            "[mode=read_only] Read-only turn: do not call `edit`, modify files, or run mutating commands."
        };
        format!("{mode_header}\n{}", spec.task)
    } else {
        spec.task
    };
    let input = ConversationMessage::user_text(text);
    let run = RunState {
        run_id: child_run_id,
        session_id: spec.child_session_id,
        root_session_id: parent.root_session_id.clone(),
        parent_run_id: Some(parent.run_id.clone()),
        parent_link: Some((parent.run_id.clone(), spec.slot_idx)),
        role: spec.role,
        allow_write: spec.allow_write,
        worker_budget: spec.worker_budget,
        hybrid: HybridSnapshot::default(),
        profile: spec.profile,
        policy_mode: spec.policy_mode,
        policy_mode_limit: spec.policy_mode_limit,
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
        pages: crate::run::pages::Pages::new(salt),
        headroom: 0,
        native_tools: Vec::new(),
        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
        had_side_effects_on_cancel: false,
    };
    (run, input)
}

fn take_spawning_child(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
) -> Option<ChildLaunch> {
    let parent = ctx.state.runs.get(parent_run_id)?;
    if parent.is_settling() || ctx.state.shutting_down {
        fail_spawning_child(
            ctx,
            parent_run_id,
            child_task_id,
            ModelFacingError::sub_agent_failed("parent run cancelled before worker launch", false),
        );
        return None;
    }
    let StepPhase::ExecutingTools(exec) = &parent.phase else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let Some(ChildTaskState::Spawning {
        slot_idx,
        task,
        mode,
        thinking_effort,
        role,
        child_session_id: Some(child_session_id),
        ..
    }) = exec.active_children.get(&child_task_id).cloned()
    else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    Some(ChildLaunch {
        slot_idx,
        task,
        mode,
        thinking_effort,
        role,
        child_session_id,
    })
}

fn build_and_register_child_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    base_child_profile: Option<&ProfileSnapshot>,
) -> Option<(RunState, ConversationMessage, ToolCallId)> {
    let has_subagent_profile = ctx.state.config.subagent_profile.is_some();
    let launch = take_spawning_child(ctx, parent_run_id, child_task_id)?;
    let parent = ctx.state.runs.get(parent_run_id)?;
    let allow_write = launch.allow_write();
    let (profile, policy_mode, policy_mode_limit) =
        match resolve_child_profile(parent, has_subagent_profile, base_child_profile, &launch) {
            Ok(resolved) => resolved,
            Err(err) => {
                fail_spawning_child(
                    ctx,
                    parent_run_id,
                    child_task_id,
                    ModelFacingError::sub_agent_failed(err, false),
                );
                return None;
            }
        };
    let root_sid = parent.root_session_id.clone();
    let parent_sid = parent.session_id.clone();
    let child_sid = launch.child_session_id;
    let slot_idx = launch.slot_idx;
    let mode = launch.mode;
    let salt = ctx.state.version_salts.for_session(&root_sid);
    let child_run_id = allocate_run_id();
    let (child_run, input) = build_child_run_state(
        parent,
        child_run_id.clone(),
        ChildSpec {
            child_session_id: child_sid.clone(),
            slot_idx,
            task: launch.task,
            role: launch.role,
            allow_write,
            worker_budget: (launch.role == SessionRole::Worker && !allow_write)
                .then(|| WorkerBudget::read_only(launch.thinking_effort)),
            profile,
            policy_mode,
            policy_mode_limit,
        },
        ctx.state.config.working_state_goal_max_chars,
        salt,
    );
    let parent = ctx.state.runs.get_mut(parent_run_id)?;
    let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
        return None;
    };
    let parent_tool_call_id = exec.assistant_msg.tool_calls[slot_idx].id.clone();
    exec.active_children.insert(
        child_task_id,
        ChildTaskState::Running {
            mode,
            child_session_id: child_sid.clone(),
        },
    );
    exec.active_child_runs
        .insert(child_run_id.clone(), child_task_id);
    ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
    ctx.state
        .locks
        .promote_to_active(&child_sid, child_run_id, root_sid, Some(parent_sid));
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
        let agent_id = match exec.active_children.remove(&task_id) {
            Some(ChildTaskState::Running {
                child_session_id, ..
            }) => Some(child_session_id),
            _ => None,
        };
        let limit = if exec.in_flight_normal == Some(info.slot_idx) {
            exec.in_flight_normal = None;
            exec.in_flight_limit
        } else {
            exec.slot_limit
        };
        let call = &exec.assistant_msg.tool_calls[info.slot_idx];
        let result =
            build_child_completion_result(call, info.outcome, info.final_text, agent_id.as_ref());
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
    tool_exec::advance_normal_tools(ctx, &info.parent_run_id);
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
    let mut unstarted: Vec<(usize, Option<SessionId>)> = exec
        .pending_children
        .drain(..)
        .map(|item| (item.slot_idx, item.resume.clone()))
        .collect();
    let mut released_locks = Vec::new();
    let active = exec.active_children.len();
    exec.active_children.retain(|task_id, task| match task {
        ChildTaskState::Spawning {
            slot_idx,
            resume,
            child_session_id,
            ..
        } => {
            if exec.in_flight_normal == Some(*slot_idx) {
                exec.in_flight_normal = None;
            }
            let known_id = child_session_id.clone().or_else(|| resume.clone());
            if let Some(sid) = resume {
                released_locks.push((sid.clone(), *task_id));
            }
            unstarted.push((*slot_idx, known_id));
            false
        }
        ChildTaskState::Running { .. } => true,
    });
    for (sid, task_id) in released_locks {
        ctx.state.locks.release_pending_if_matches(&sid, task_id);
    }
    let spawning = active - exec.active_children.len();
    if spawning > 0 {
        ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(spawning);
        ctx.state.correlation_routes.retain(|_, route| {
            !matches!(route, ReplyTargetRoute::SubAgentSpawn { parent_run_id: id, .. } if id == parent_run_id)
        });
    }
    for (slot_idx, known_id) in unstarted {
        let call = &exec.assistant_msg.tool_calls[slot_idx];
        let result = build_child_completion_result(
            call,
            &RunOutcome::Cancelled {
                reason,
                total_steps: 0,
            },
            None,
            known_id.as_ref(),
        );
        exec.record_result(slot_idx, result, exec.slot_limit);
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

fn fail_slot_immediately(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    slot_idx: usize,
    error: ModelFacingError,
) {
    let serial_slot = ctx.state.runs.get(parent_run_id).is_some_and(|parent| {
        matches!(
            &parent.phase,
            StepPhase::ExecutingTools(exec) if exec.in_flight_normal == Some(slot_idx)
        )
    });
    {
        let Some(parent) = ctx.state.runs.get_mut(parent_run_id) else {
            return;
        };
        let trace = parent.trace_step();
        let StepPhase::ExecutingTools(exec) = &mut parent.phase else {
            return;
        };
        let limit = if exec.in_flight_normal == Some(slot_idx) {
            exec.in_flight_normal = None;
            exec.in_flight_limit
        } else {
            exec.slot_limit
        };
        let call = &exec.assistant_msg.tool_calls[slot_idx];
        let result = ToolResult::from_error(call.id.clone(), call.name.clone(), error);
        exec.record_result(slot_idx, result, limit);
        publish_finished(&ctx.bus, &trace, exec, slot_idx);
    }
    // Serial failures must advance the serial queue now; parallel read-only queue failures return
    // to `advance_subagent_queue`, which keeps draining and whose callers commit the step.
    if serial_slot {
        tool_exec::advance_normal_tools(ctx, parent_run_id);
        advance_subagent_queue(ctx, parent_run_id);
    }
    tool_exec::maybe_commit_executing_step(ctx, parent_run_id);
}

fn fail_spawning_child(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    parent_run_id: &RunId,
    child_task_id: u64,
    error: ModelFacingError,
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
        if let Some(ChildTaskState::Spawning {
            slot_idx,
            resume,
            child_session_id,
            ..
        }) = exec.active_children.remove(&child_task_id)
        {
            let known_id = child_session_id.or_else(|| resume.clone());
            if let Some(sid) = resume {
                ctx.state
                    .locks
                    .release_pending_if_matches(&sid, child_task_id);
            }
            ctx.state.spawning_subagents = ctx.state.spawning_subagents.saturating_sub(1);
            let limit = if exec.in_flight_normal == Some(slot_idx) {
                exec.in_flight_normal = None;
                exec.in_flight_limit
            } else {
                exec.slot_limit
            };
            let call = &exec.assistant_msg.tool_calls[slot_idx];
            let mut error = error;
            if error.code != ModelErrorCode::InvalidToolArgs {
                error.message = prefix_worker_agent_id(call, known_id.as_ref(), &error.message);
            }
            let result = ToolResult::from_error(call.id.clone(), call.name.clone(), error);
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
    tool_exec::advance_normal_tools(ctx, parent_run_id);
    advance_subagent_queue(ctx, parent_run_id);
    tool_exec::maybe_commit_executing_step(ctx, parent_run_id);
}

fn flatten_reply<T>(payload: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}
