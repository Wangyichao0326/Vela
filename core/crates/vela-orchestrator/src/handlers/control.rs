//! Priority-lane control handlers (`RunCancel`, `ShutdownSignal`, and internal timer ticks).

use std::collections::BTreeSet;

use tracing::{debug, warn};
use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::config::{
    ConfigGetHybrid, ConfigSection, ConfigSetPolicyMode, ConfigUpdated, GlobalPolicyMode,
    HybridSnapshot,
};
use vela_protocol::contracts::control::ShutdownSignal;
use vela_protocol::contracts::orchestrator::{RunCancel, RunCancelAck, SetPolicyMode};
use vela_protocol::contracts::policy::PolicyUpdateModes;
use vela_protocol::contracts::skill::SkillUpdateModes;
use vela_protocol::{
    BusError, CancelReason, Envelope, PolicyMode, SessionId, SystemError, TraceContext,
};

use crate::handlers::{run_start, settlement};
use crate::run::RunState;
use crate::run::phase::StepPhase;
use crate::service::{ORCHESTRATOR_MODULE_ID, OrchestratorServiceState};
use crate::worker::InitTimeoutTick;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) -> Result<(), BusError> {
    let op_cancel =
        bus.register_command::<RunCancel>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<RunCancel>(op_cancel, |ctx, env, reply| {
        let accepted =
            settlement::begin_interrupt_run(ctx, &env.payload.run_id, env.payload.reason);
        reply.reply(Ok(RunCancelAck { accepted }));
    });

    register_policy_mode(bus, module_id, mailbox, table)?;
    register_hybrid_sync(bus, module_id, mailbox, table);
    table
        .on_reply::<SkillUpdateModes>(bus.registry().reply_opcode::<SkillUpdateModes>(), |_, _| {});
    table.on_reply::<PolicyUpdateModes>(
        bus.registry().reply_opcode::<PolicyUpdateModes>(),
        |_, _| {},
    );

    let op_init_tick = bus.registry().control_opcode::<InitTimeoutTick>();
    table.on_control::<InitTimeoutTick>(op_init_tick, |ctx, env| {
        run_start::handle_init_timeout(ctx, &env.payload.session_id, env.payload.generation);
    });

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        handle_shutdown_signal(ctx);
    });

    Ok(())
}

fn register_hybrid_sync(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) {
    let op_updated = bus.subscribe_event::<ConfigUpdated>(module_id, mailbox.clone());
    table.on_event::<ConfigUpdated>(op_updated, |ctx, env| {
        if env.payload.changed_sections.iter().any(|section| {
            matches!(
                section,
                ConfigSection::Hybrid | ConfigSection::Core | ConfigSection::Providers
            )
        }) && ctx
            .state
            .hybrid_config_revision
            .is_none_or(|rev| env.payload.revision > rev)
            && let Err(error) = ctx.bus.send_command(
                &ctx.mailbox,
                Envelope::new(TraceContext::new(), ConfigGetHybrid),
            )
        {
            warn!(%error, "could not refresh hybrid configuration");
        }
    });
    let op_hybrid = bus.registry().reply_opcode::<ConfigGetHybrid>();
    table.on_reply::<ConfigGetHybrid>(op_hybrid, |ctx, env| match env.payload {
        Ok(Ok(snapshot)) => apply_hybrid_snapshot(ctx, snapshot),
        Ok(Err(error)) => warn!(%error, "failed to load updated hybrid configuration"),
        Err(error) => warn!(%error, "bus error loading updated hybrid configuration"),
    });
}

fn apply_hybrid_snapshot(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    snapshot: HybridSnapshot,
) {
    if ctx
        .state
        .hybrid_config_revision
        .is_some_and(|rev| rev > snapshot.revision)
    {
        return;
    }
    ctx.state.hybrid_config_revision = Some(snapshot.revision);
    ctx.state.config.hybrid = snapshot;
}

fn register_policy_mode(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) -> Result<(), BusError> {
    let op =
        bus.register_command::<SetPolicyMode>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SetPolicyMode>(op, |ctx, env, reply| {
        set_policy_mode(ctx, env.payload, reply);
    });
    let op = bus.subscribe_event::<GlobalPolicyMode>(module_id, mailbox.clone());
    table.on_event::<GlobalPolicyMode>(op, |ctx, env| {
        if let Err(error) = apply_global_policy_mode(ctx, env.payload) {
            warn!(%error, "could not refresh active policy checks");
        }
    });
    let op = bus.registry().reply_opcode::<ConfigSetPolicyMode>();
    table.on_reply::<ConfigSetPolicyMode>(op, |ctx, env| {
        let Some(reply) = env
            .meta
            .correlation_id
            .and_then(|id| ctx.state.pending_policy_edits.remove(&id))
        else {
            return;
        };
        let outcome = env.payload.map_err(SystemError::from).and_then(|result| {
            let saved = result.map_err(|error| SystemError::StorageError(error.to_string()))?;
            apply_global_policy_mode(ctx, saved)?;
            Ok(Some(saved))
        });
        reply.reply(outcome);
    });
    Ok(())
}

fn set_policy_mode(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    request: SetPolicyMode,
    reply: ReplyHandle<Result<Option<GlobalPolicyMode>, SystemError>>,
) {
    let mode = request.policy_mode;
    if let Some(session_id) = request.session_id {
        reply.reply(set_session_policy_mode(ctx, &session_id, mode).map(|()| None));
        return;
    }
    let edit = ConfigSetPolicyMode { policy_mode: mode };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(TraceContext::new(), edit))
    {
        Ok(id) => {
            ctx.state.pending_policy_edits.insert(id, reply);
        }
        Err(error) => reply.reply(Err(error.into())),
    }
}

fn apply_global_policy_mode(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    saved: GlobalPolicyMode,
) -> Result<(), SystemError> {
    if ctx
        .state
        .policy_config_revision
        .is_some_and(|revision| revision >= saved.revision)
    {
        return Ok(());
    }
    let previous = std::mem::replace(&mut ctx.state.config.global_policy_mode, saved.policy_mode);
    if previous != saved.policy_mode
        && let Err(error) = update_runs(ctx, |_, run| {
            Some(saved.policy_mode.unwrap_or(run.profile.policy_mode))
        })
    {
        ctx.state.config.global_policy_mode = previous;
        return Err(error);
    }
    ctx.state.policy_config_revision = Some(saved.revision);
    Ok(())
}

fn set_session_policy_mode(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    session_id: &SessionId,
    mode: PolicyMode,
) -> Result<(), SystemError> {
    if let Some(pending) = ctx
        .state
        .pending_inits
        .values_mut()
        .find(|init| &init.session_id == session_id)
    {
        pending.cmd.policy_mode = Some(mode);
        return Ok(());
    }

    let Some(target) = ctx
        .state
        .runs
        .list_for_session(session_id)
        .into_iter()
        .find(|run| &run.session_id == session_id)
    else {
        return Ok(());
    };
    let mode = target
        .parent_run_id
        .as_ref()
        .and_then(|parent| ctx.state.runs.get(parent))
        .map_or(mode, |parent| mode.strictest(parent.policy_mode));
    update_runs(ctx, |_, run| {
        (run.run_id == target.run_id || run.parent_run_id.as_ref() == Some(&target.run_id))
            .then_some(mode)
    })
}

fn update_runs(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    mode_for: impl Fn(&OrchestratorServiceState, &RunState) -> Option<PolicyMode>,
) -> Result<(), SystemError> {
    let updates: Vec<_> = ctx
        .state
        .runs
        .run_ids()
        .into_iter()
        .filter_map(|id| {
            let run = ctx.state.runs.get(&id)?;
            let mode = mode_for(&ctx.state, run)?;
            let effective = run
                .policy_mode_limit
                .map_or(mode, |limit| mode.strictest(limit));
            (!run.is_settling() && effective != run.policy_mode).then_some((id, effective))
        })
        .collect();
    let mut normal = Vec::new();
    let mut skills = Vec::new();
    for (id, mode) in &updates {
        match ctx.state.runs.get(id).map(|run| &run.phase) {
            Some(StepPhase::CheckingPolicy { .. }) => normal.push((id.clone(), *mode)),
            Some(StepPhase::ExecutingTools(exec))
                if exec
                    .in_flight_normal
                    .is_some_and(|i| exec.assistant_msg.tool_calls[i].name == "activate_skill") =>
            {
                skills.push((id.clone(), *mode));
            }
            Some(StepPhase::PreparingSkills) => skills.push((id.clone(), *mode)),
            _ => {}
        }
    }
    if !normal.is_empty() {
        ctx.bus.send_command(
            &ctx.mailbox,
            Envelope::new(TraceContext::new(), PolicyUpdateModes { modes: normal }),
        )?;
    }
    if !skills.is_empty() {
        ctx.bus.send_command(
            &ctx.mailbox,
            Envelope::new(
                TraceContext::new(),
                SkillUpdateModes(PolicyUpdateModes { modes: skills }),
            ),
        )?;
    }
    let roots: BTreeSet<SessionId> = updates
        .iter()
        .filter_map(|(id, _)| {
            ctx.state
                .runs
                .get(id)
                .map(|run| run.root_session_id.clone())
        })
        .collect();
    for (run_id, effective) in updates {
        if let Some(run) = ctx.state.runs.get_mut(&run_id) {
            run.policy_mode = effective;
        }
        super::filesystem::invalidate(ctx, &run_id);
    }
    // Rotate once per root session so parallel runs of one session share the new salt.
    let rotated: Vec<_> = roots
        .into_iter()
        .map(|root| (ctx.state.version_salts.rotate(&root), root))
        .collect();
    let run_ids = ctx.state.runs.run_ids();
    for (salt, root) in rotated {
        for id in &run_ids {
            if let Some(run) = ctx.state.runs.get_mut(id)
                && run.root_session_id == root
            {
                run.pages.rotate_salt(salt);
            }
        }
    }
    Ok(())
}

fn handle_shutdown_signal(ctx: &mut ModuleContext<OrchestratorServiceState>) {
    debug!("orchestrator received ShutdownSignal");
    ctx.state.shutting_down = true;

    let pending_ids: Vec<u64> = ctx.state.pending_inits.keys().copied().collect();
    for id in pending_ids {
        if let Some(pending) = ctx.state.pending_inits.remove(&id) {
            run_start::abort_pending_init(
                ctx,
                pending,
                SystemError::BusError(BusError::MailboxClosed {
                    target: ORCHESTRATOR_MODULE_ID.to_owned(),
                }),
            );
        }
    }

    let active_ids = ctx.state.runs.run_ids();
    for run_id in active_ids {
        settlement::begin_interrupt_run(ctx, &run_id, CancelReason::SystemShutdown);
    }

    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}
