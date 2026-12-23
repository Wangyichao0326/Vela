//! `ContextAssemble` state machine intake, `ContextWorker` callbacks, and async dependency replies.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::context::{AssembleStats, ContextAssemble, ModelInput};
use vela_protocol::contracts::session::{LoadView, SessionLoad};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::assembler::{AssemblyJobInput, AssemblyOutcome, evaluate_and_assemble};
use crate::pending::{DepWaiters, PendingAssemble, PendingPhase};
use crate::service::ContextServiceState;
use crate::worker::AssemblyComputed;

use super::{config_sync, reduction};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) -> Result<(), BusError> {
    let op_assemble =
        bus.register_command::<ContextAssemble>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ContextAssemble>(op_assemble, |ctx, env, reply| {
        handle_context_assemble(ctx, env.meta.trace, env.payload, reply);
    });

    let op_computed =
        bus.register_command::<AssemblyComputed>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<AssemblyComputed>(op_computed, |ctx, env, reply| {
        handle_assembly_computed(ctx, env.payload);
        reply.reply(());
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
    table
        .on_reply::<AssemblyComputed>(bus.registry().reply_opcode::<AssemblyComputed>(), |_, _| {});

    Ok(())
}

fn handle_context_assemble(
    ctx: &mut ModuleContext<ContextServiceState>,
    trace: TraceContext,
    request: ContextAssemble,
    reply: ReplyHandle<Result<ModelInput, SystemError>>,
) {
    if ctx.state.shutting_down {
        reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
            target: "context-shutting-down".to_owned(),
        })));
        return;
    }
    if request.cancellation.is_cancelled() {
        ctx.state.metrics.record_assemble_cancelled(1);
        reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
            target: "context-cancelled".to_owned(),
        })));
        return;
    }

    let cached_session = ctx.state.history_cache.try_hit_and_apply(
        &request.session_id,
        request.expected_seq,
        request.committed_delta.as_ref(),
    );
    if cached_session.is_some() {
        ctx.state.metrics.record_cache_hit();
    } else {
        ctx.state.metrics.record_cache_miss();
    }

    let need_config = request.profile.config_revision > ctx.state.context_config.revision;
    let need_tools = !ctx.state.metadata_cache.tools_populated();
    let need_models = !ctx.state.metadata_cache.models_populated()
        || !ctx
            .state
            .metadata_cache
            .has_model(&request.profile.model_id);

    let pending_id = ctx.state.pending.allocate_id();
    let child_token = request.cancellation.child_token();
    let mut waiters = DepWaiters {
        session_msg_id: None,
        waiting_config: need_config,
        waiting_tools: need_tools,
        waiting_models: need_models,
    };

    if cached_session.is_none() {
        let load_cmd = SessionLoad {
            session_id: request.session_id.clone(),
            view: LoadView::Effective,
            include_trashed: false,
        };
        let env = Envelope::new(trace.clone(), load_cmd);
        match ctx.bus.send_command(&ctx.mailbox, env) {
            Ok(msg_id) => {
                waiters.session_msg_id = Some(msg_id);
                ctx.state.pending.bind_correlation(msg_id, pending_id);
            }
            Err(bus_err) => {
                child_token.cancel();
                ctx.state.metrics.record_assemble_failed();
                reply.reply(Err(SystemError::BusError(bus_err)));
                return;
            }
        }
    }

    let entry = PendingAssemble {
        pending_id,
        trace,
        request,
        reply,
        child_token,
        session: cached_session,
        stats: AssembleStats::default(),
        phase: PendingPhase::WaitingDeps(waiters),
    };
    ctx.state.pending.insert(entry);
    ctx.state.sync_cache_metrics();

    dispatch_missing_syncs(ctx, pending_id, need_config, need_tools, need_models);
}

fn dispatch_missing_syncs(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    need_config: bool,
    need_tools: bool,
    need_models: bool,
) {
    if need_config {
        config_sync::request_config_sync(ctx);
    }
    if need_tools {
        config_sync::request_tool_list(ctx);
    }
    if need_models {
        config_sync::request_model_list(ctx);
    }

    let is_ready = ctx
        .state
        .pending
        .get_mut(pending_id)
        .is_some_and(|e| matches!(&e.phase, PendingPhase::WaitingDeps(w) if !w.is_waiting()));
    if is_ready {
        submit_ready_pending(ctx, pending_id);
    }
}

pub(super) fn submit_ready_pending(ctx: &mut ModuleContext<ContextServiceState>, pending_id: u64) {
    let Some(entry) = ctx.state.pending.get_mut(pending_id) else {
        return;
    };
    if entry.request.cancellation.is_cancelled() {
        cancel_pending(ctx, pending_id);
        return;
    }
    let Some(session) = entry.session.clone() else {
        return;
    };

    if let Some(abs_err) = ctx.state.calibrator.observe_usage(
        &entry.request.session_id,
        session.is_sub_session(),
        entry.request.last_usage,
        entry.request.last_usage_seq,
    ) {
        ctx.state.metrics.set_last_calibration_error_abs(abs_err);
    }

    dispatch_worker_eval(ctx, pending_id, true, true);
}

pub(super) fn dispatch_worker_eval(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    allow_mask: bool,
    allow_compact: bool,
) {
    let dispatch_id = ctx.state.next_dispatch_id();
    let Some(entry) = ctx.state.pending.get_mut(pending_id) else {
        return;
    };
    if ctx.state.shutting_down || entry.request.cancellation.is_cancelled() {
        cancel_pending(ctx, pending_id);
        return;
    }
    let Some(session) = entry.session.clone() else {
        return;
    };

    let calibration = ctx
        .state
        .calibrator
        .baseline_for(&entry.request.session_id, session.is_sub_session());
    let run_id = entry.trace.run_id.clone();
    let job_input = AssemblyJobInput {
        request: entry.request.clone(),
        session,
        metadata: ctx.state.metadata_cache.snapshot(),
        context_config: ctx.state.context_config.clone(),
        module_config: ctx.state.module_config,
        calibration,
        stats: entry.stats,
        allow_mask,
        allow_compact,
        compaction_child_token: entry.child_token.clone(),
    };
    entry.phase = PendingPhase::Computing { dispatch_id };
    ctx.state.in_flight.insert(dispatch_id, run_id);

    let queued = ctx.state.worker.submit(move |bus, mailbox| {
        let (outcome, prompt) = evaluate_and_assemble(&job_input);
        let callback = AssemblyComputed {
            prompt,
            dispatch_id,
            pending_id,
            outcome,
        };
        let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), callback));
    });

    if !queued {
        ctx.state.in_flight.remove(&dispatch_id);
        fail_pending(
            ctx,
            pending_id,
            SystemError::BusError(BusError::MailboxClosed {
                target: "context-worker-closed".to_owned(),
            }),
        );
    }
}

fn handle_assembly_computed(ctx: &mut ModuleContext<ContextServiceState>, done: AssemblyComputed) {
    ctx.state.in_flight.remove(&done.dispatch_id);
    let was_cancelled = ctx.state.cancelled_dispatches.remove(&done.dispatch_id);

    if ctx.state.shutting_down {
        cancel_pending(ctx, done.pending_id);
        return;
    }
    if was_cancelled {
        cancel_pending(ctx, done.pending_id);
        return;
    }

    let is_cancelled = ctx
        .state
        .pending
        .get_mut(done.pending_id)
        .is_some_and(|e| e.request.cancellation.is_cancelled());
    if is_cancelled {
        cancel_pending(ctx, done.pending_id);
        return;
    }

    if let Some(prompt) = done.prompt {
        reduction::start_save_prompt(ctx, done.pending_id, prompt, done.outcome);
    } else {
        complete_outcome(ctx, done.pending_id, done.outcome);
    }
}

pub(super) fn complete_outcome(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    outcome: AssemblyOutcome,
) {
    match outcome {
        AssemblyOutcome::Ready {
            model_input,
            raw_estimated_tokens,
            disclosure_active,
            session_latest_seq,
            is_sub_session,
        } => {
            let Some(entry) = ctx.state.pending.take_by_id(pending_id) else {
                return;
            };
            ctx.state.calibrator.record_estimate(
                &entry.request.session_id,
                is_sub_session,
                session_latest_seq,
                raw_estimated_tokens,
            );
            if disclosure_active {
                ctx.state.metrics.record_progressive_disclosure();
            }
            ctx.state.metrics.record_assemble_succeeded();
            ctx.state.sync_cache_metrics();
            entry.reply.reply(Ok(model_input));
        }
        AssemblyOutcome::NeedMask { plan } => {
            reduction::start_save_mask(ctx, pending_id, plan);
        }
        AssemblyOutcome::NeedCompaction {
            target_until_seq,
            generate_request,
        } => {
            reduction::start_compaction_generate(
                ctx,
                pending_id,
                target_until_seq,
                generate_request,
            );
        }
        AssemblyOutcome::Failed(err) => {
            if matches!(err, SystemError::ContextOverflow(_)) {
                ctx.state.metrics.record_overflow();
            }
            fail_pending(ctx, pending_id, err);
        }
    }
}

fn cancel_pending(ctx: &mut ModuleContext<ContextServiceState>, pending_id: u64) {
    if let Some(entry) = ctx.state.pending.take_by_id(pending_id) {
        entry.child_token.cancel();
        ctx.state.metrics.record_assemble_cancelled(1);
        ctx.state.sync_cache_metrics();
        entry
            .reply
            .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                target: "context-cancelled".to_owned(),
            })));
    }
}

pub(super) fn fail_pending(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    err: SystemError,
) {
    if let Some(entry) = ctx.state.pending.take_by_id(pending_id) {
        entry.child_token.cancel();
        ctx.state.metrics.record_assemble_failed();
        ctx.state.sync_cache_metrics();
        entry.reply.reply(Err(err));
    }
}
