//! `RunStart` validation, `PendingInit` lock management, and three-tier `ProfileId` resolution.

use std::time::{Duration, Instant};

use tracing::debug;
use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::config::ConfigGetProfile;
use vela_protocol::contracts::orchestrator::{RunStart, RunStartReply, RunStarted};
use vela_protocol::contracts::session::{LoadView, SessionLoad, SessionLoadResult, SessionMeta};
use vela_protocol::{
    BusError, CancellationToken, Envelope, MessageId, MessageRole, ProfileSnapshot, SessionId,
    SessionRole, StepIndex, SystemError, TokenUsage, TraceContext,
};

use crate::handlers::{step, subagent};
use crate::run::RunState;
use crate::run::phase::StepPhase;
use crate::run::working_state::init_working_state;
use crate::service::{
    ORCHESTRATOR_MODULE_ID, OrchestratorServiceState, PendingInit, PendingInitStage,
    ReplyTargetRoute, allocate_run_id,
};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) -> Result<(), BusError> {
    let op_start =
        bus.register_command::<RunStart>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<RunStart>(op_start, |ctx, env, reply| {
        handle_run_start(ctx, env.payload, reply);
    });

    let op_load_reply = bus.registry().reply_opcode::<SessionLoad>();
    table.on_reply::<SessionLoad>(op_load_reply, |ctx, env| {
        handle_session_load_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_profile_reply = bus.registry().reply_opcode::<ConfigGetProfile>();
    table.on_reply::<ConfigGetProfile>(op_profile_reply, |ctx, env| {
        let Some(route) = ctx.state.take_reply_route(env.meta.correlation_id) else {
            return;
        };
        match route {
            ReplyTargetRoute::Init(init_id) => handle_profile_reply(ctx, init_id, env.payload),
            ReplyTargetRoute::SubAgentSpawn {
                parent_run_id,
                child_task_id,
            } => subagent::handle_subagent_profile_reply(
                ctx,
                &parent_run_id,
                child_task_id,
                env.payload,
            ),
            _ => {}
        }
    });

    Ok(())
}

fn handle_run_start(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    cmd: RunStart,
    reply: ReplyHandle<Result<RunStartReply, SystemError>>,
) {
    if let Err(err) = precheck_run_start(&ctx.state, &cmd) {
        record_rejection(&ctx.state, &err);
        reply.reply(Err(err));
        return;
    }

    let init_id = ctx.state.next_seq_id();
    let session_id = cmd.session_id.clone();
    if let Err(reason) = ctx.state.locks.try_acquire_pending(&session_id, init_id) {
        let err = SystemError::SessionBusy(format!("session {session_id} has {reason}"));
        record_rejection(&ctx.state, &err);
        reply.reply(Err(err));
        return;
    }

    let trace = TraceContext::new().with_session_id(session_id.clone());
    let req = SessionLoad {
        session_id: session_id.clone(),
        view: LoadView::Effective,
        include_trashed: false,
    };
    let msg_id = match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(id) => id,
        Err(bus_err) => {
            ctx.state
                .locks
                .release_pending_if_matches(&session_id, init_id);
            ctx.state.metrics.record_run_rejected_error();
            reply.reply(Err(SystemError::BusError(bus_err)));
            return;
        }
    };

    let init_timeout = Duration::from_secs(ctx.state.config.init_timeout_secs.max(1));
    ctx.state
        .timer
        .schedule_init(session_id.clone(), Instant::now() + init_timeout, init_id);
    ctx.state.pending_inits.insert(
        init_id,
        PendingInit {
            session_id,
            generation: init_id,
            cmd,
            reply,
            stage: PendingInitStage::LoadingSession,
        },
    );
    ctx.state
        .track_reply(msg_id, ReplyTargetRoute::Init(init_id));
    ctx.state.sync_counts();
}

fn precheck_run_start(state: &OrchestratorServiceState, cmd: &RunStart) -> Result<(), SystemError> {
    if state.shutting_down {
        return Err(SystemError::BusError(BusError::MailboxClosed {
            target: ORCHESTRATOR_MODULE_ID.to_owned(),
        }));
    }
    if cmd.input.role != MessageRole::User {
        return Err(SystemError::StorageError(
            "run input message must have role User".to_owned(),
        ));
    }
    if !cmd.input.has_text() && !cmd.input.has_image() {
        return Err(SystemError::StorageError(
            "user message must contain text or an image".to_owned(),
        ));
    }
    if state.folder_trash_gate_count > 0 {
        return Err(SystemError::SessionBusy(
            "folder deletion gate active".to_owned(),
        ));
    }
    if state.active_and_pending_count() >= state.config.max_active_runs as usize {
        return Err(SystemError::SessionBusy(
            "global max_active_runs limit reached".to_owned(),
        ));
    }
    Ok(())
}

fn handle_session_load_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<SessionLoadResult, SystemError>, BusError>,
) {
    let Some(route) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let init_id = match route {
        ReplyTargetRoute::Init(init_id) => init_id,
        ReplyTargetRoute::SubAgentSpawn {
            parent_run_id,
            child_task_id,
        } => {
            subagent::handle_child_session_load_reply(ctx, &parent_run_id, child_task_id, payload);
            return;
        }
        _ => return,
    };
    let Some(mut pending) = ctx.state.pending_inits.remove(&init_id) else {
        return;
    };
    if ctx.state.shutting_down {
        abort_pending_init(ctx, pending, shutdown_err());
        return;
    }

    let meta = match flatten_bus_reply(payload) {
        Ok(res) => res.meta,
        Err(err) => {
            abort_pending_init(ctx, pending, err);
            return;
        }
    };

    let root_session_id = pending
        .cmd
        .root_session_id
        .clone()
        .unwrap_or_else(|| meta.root_session_id.clone());
    let requested_profile_id = pending
        .cmd
        .profile_id
        .clone()
        .or_else(|| meta.default_profile_id.clone());

    let trace = TraceContext::new()
        .with_session_id(meta.session_id.clone())
        .with_root_session_id(root_session_id.clone());
    let msg_id = match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            trace,
            ConfigGetProfile {
                profile_id: requested_profile_id,
            },
        ),
    ) {
        Ok(id) => id,
        Err(bus_err) => {
            abort_pending_init(ctx, pending, SystemError::BusError(bus_err));
            return;
        }
    };

    pending.stage = PendingInitStage::LoadingProfile {
        meta: Box::new(meta),
        root_session_id,
    };
    ctx.state.pending_inits.insert(init_id, pending);
    ctx.state
        .track_reply(msg_id, ReplyTargetRoute::Init(init_id));
}

fn handle_profile_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    init_id: u64,
    payload: Result<Result<ProfileSnapshot, SystemError>, BusError>,
) {
    let Some(pending) = ctx.state.pending_inits.remove(&init_id) else {
        return;
    };
    if ctx.state.shutting_down {
        abort_pending_init(ctx, pending, shutdown_err());
        return;
    }
    let mut profile = match flatten_bus_reply(payload) {
        Ok(p) => p,
        Err(err) => {
            abort_pending_init(ctx, pending, err);
            return;
        }
    };
    let PendingInitStage::LoadingProfile {
        meta,
        root_session_id,
    } = pending.stage
    else {
        abort_pending_init(
            ctx,
            pending,
            SystemError::StorageError("unexpected init stage for profile reply".to_owned()),
        );
        return;
    };

    if let Some(policy_mode) = pending.cmd.policy_mode {
        profile.policy_mode = policy_mode;
    }

    promote_and_launch_run(
        ctx,
        pending.cmd,
        pending.reply,
        *meta,
        root_session_id,
        profile,
    );
}

#[allow(clippy::too_many_arguments)]
fn promote_and_launch_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    cmd: RunStart,
    reply: ReplyHandle<Result<RunStartReply, SystemError>>,
    meta: SessionMeta,
    root_session_id: SessionId,
    profile: ProfileSnapshot,
) {
    let session_id = cmd.session_id.clone();
    ctx.state.timer.cancel_init(&session_id);
    let run_id = allocate_run_id();
    let working_state =
        init_working_state(&cmd.input, ctx.state.config.working_state_goal_max_chars);
    let version_salt = ctx.state.version_salts.for_session(&root_session_id);

    ctx.state.locks.promote_to_active(
        &session_id,
        run_id.clone(),
        root_session_id.clone(),
        meta.parent_session_id,
    );

    let hybrid = if cmd.parent_run_id.is_none() {
        ctx.state.config.hybrid.clone()
    } else {
        vela_protocol::contracts::config::HybridSnapshot::default()
    };
    let role = if cmd.parent_run_id.is_none() && hybrid.is_active() {
        SessionRole::Manager
    } else {
        SessionRole::Standard
    };

    let run = RunState {
        run_id: run_id.clone(),
        session_id: session_id.clone(),
        root_session_id,
        parent_run_id: cmd.parent_run_id,
        parent_link: None,
        role,
        allow_write: false,
        worker_budget: None,
        hybrid,
        policy_mode: cmd
            .policy_mode
            .or(ctx.state.config.global_policy_mode)
            .unwrap_or(profile.policy_mode),
        profile,
        policy_mode_limit: None,
        workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
            meta.working_directory.clone(),
        ),
        working_directory: meta.working_directory,
        step_index: StepIndex::FIRST,
        expected_seq: 0,
        committed_delta: None,
        last_usage: None,
        last_usage_seq: None,
        total_usage: TokenUsage::default(),
        working_state,
        cancellation: CancellationToken::new(),
        started_at: Instant::now(),
        phase: StepPhase::AppendingUserInput(cmd.input.clone()),
        terminal_intent: None,
        last_assistant_text: None,
        pages: crate::run::pages::Pages::new(version_salt),
        headroom: 0,
        native_tools: Vec::new(),
        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
        had_side_effects_on_cancel: false,
    };

    ctx.state.runs.insert(run);
    ctx.state.awaiting_claim.insert(run_id.clone(), reply);
    ctx.state.sync_counts();
    step::send_append_user_message(ctx, &run_id, cmd.input);
}

pub(super) fn acknowledge_claim(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &vela_protocol::RunId,
) {
    let Some(reply) = ctx.state.awaiting_claim.remove(run_id) else {
        return;
    };
    let Some(run) = ctx.state.runs.get(run_id) else {
        return;
    };
    ctx.state.metrics.record_run_accepted();
    debug!(%run_id, session_id = %run.session_id, "orchestrator accepted RunStart");
    reply.reply(Ok(RunStartReply {
        run_id: run_id.clone(),
        session_id: run.session_id.clone(),
        root_session_id: run.root_session_id.clone(),
        resolved_profile_id: run.profile.profile_id.clone(),
    }));
    ctx.bus.publish_event(&Envelope::new(
        run.trace_run(),
        RunStarted {
            session_id: run.session_id.clone(),
            root_session_id: run.root_session_id.clone(),
            run_id: run_id.clone(),
            parent_run_id: run.parent_run_id.clone(),
            parent_tool_call_id: None,
            profile_id: run.profile.profile_id.clone(),
        },
    ));
}

pub(super) fn reject_claim(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &vela_protocol::RunId,
    err: SystemError,
) {
    let Some(reply) = ctx.state.awaiting_claim.remove(run_id) else {
        // Subagents have already announced their start to the parent.
        super::settlement::fail_run(ctx, run_id, err);
        return;
    };
    if let Some(run) = ctx.state.runs.remove(run_id) {
        ctx.state
            .locks
            .release_active_if_matches(&run.session_id, run_id);
    }
    record_rejection(&ctx.state, &err);
    ctx.state.sync_counts();
    reply.reply(Err(err));
    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}

pub(crate) fn abort_pending_init(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    pending: PendingInit,
    err: SystemError,
) {
    ctx.state.timer.cancel_init(&pending.session_id);
    ctx.state
        .locks
        .release_pending_if_matches(&pending.session_id, pending.generation);
    record_rejection(&ctx.state, &err);
    ctx.state.sync_counts();
    pending.reply.reply(Err(err));
}

pub(crate) fn handle_init_timeout(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    session_id: &SessionId,
    generation: u64,
) {
    let target_id = ctx
        .state
        .pending_inits
        .iter()
        .find(|(_, p)| &p.session_id == session_id && p.generation == generation)
        .map(|(id, _)| *id);
    if let Some(init_id) = target_id
        && let Some(pending) = ctx.state.pending_inits.remove(&init_id)
    {
        abort_pending_init(
            ctx,
            pending,
            SystemError::RunTimeout("run initialization timed out".to_owned()),
        );
    }
}

fn shutdown_err() -> SystemError {
    SystemError::BusError(BusError::MailboxClosed {
        target: ORCHESTRATOR_MODULE_ID.to_owned(),
    })
}

fn flatten_bus_reply<T>(
    payload: Result<Result<T, SystemError>, BusError>,
) -> Result<T, SystemError> {
    match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}

fn record_rejection(state: &OrchestratorServiceState, err: &SystemError) {
    if matches!(err, SystemError::SessionBusy(_)) {
        state.metrics.record_run_rejected_busy();
    } else {
        state.metrics.record_run_rejected_error();
    }
}
