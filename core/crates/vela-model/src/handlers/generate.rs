//! `ModelGenerate` intake, stale-revision gating, and worker completion handlers.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::{BusError, SystemError, TraceContext};

use crate::metrics::ProviderErrorKind;
use crate::service::{ModelServiceState, PendingSyncGenerate};
use crate::transport::{GenerateDispatch, WorkerEndpoints, spawn_generate_task};
use crate::worker::GenerateCompleted;

use super::config_sync;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ModelServiceState>>,
) -> Result<(), BusError> {
    let op_gen =
        bus.register_command::<ModelGenerate>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ModelGenerate>(op_gen, |ctx, env, reply| {
        handle_generate(ctx, env.meta.trace, env.payload, reply);
    });

    let op_done =
        bus.register_command::<GenerateCompleted>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<GenerateCompleted>(op_done, |ctx, env, reply| {
        ctx.state.in_flight.remove(&env.payload.dispatch_id);
        ctx.state
            .remove_run_token(env.payload.run_id.as_ref(), env.payload.dispatch_id);
        let should_stop = ctx.state.should_stop_now();
        reply.reply(());
        if should_stop {
            ctx.request_stop();
        }
    });
    table.on_reply::<GenerateCompleted>(
        bus.registry().reply_opcode::<GenerateCompleted>(),
        |_, _| {},
    );

    Ok(())
}

fn handle_generate(
    ctx: &mut ModuleContext<ModelServiceState>,
    trace: TraceContext,
    request: ModelGenerate,
    reply: ReplyHandle<Result<ModelGenerateReply, SystemError>>,
) {
    if request.visibility == vela_protocol::ModelVisibility::SearchTool {
        reply.reply(Err(SystemError::model_provider(
            "search requests require ToolExecute",
        )));
        return;
    }
    if ctx.state.shutting_down {
        reply.reply(Err(SystemError::model_provider(
            "model module is shutting down",
        )));
        return;
    }

    if request.cancellation.is_cancelled() {
        ctx.state
            .metrics
            .record_failure("unrouted", ProviderErrorKind::Cancelled, 0);
        reply.reply(Err(SystemError::model_provider("model request cancelled")));
        return;
    }

    let local_rev = ctx.state.snapshot.load().revision;
    if request.expected_config_revision > local_rev {
        ctx.state.pending_sync_generates.push(PendingSyncGenerate {
            trace,
            request,
            reply,
        });
        ctx.state
            .metrics
            .set_pending_sync(ctx.state.pending_sync_generates.len());
        config_sync::request_provider_sync(ctx);
        return;
    }

    dispatch_generate(ctx, trace, request, reply);
}

pub(super) fn dispatch_generate(
    ctx: &mut ModuleContext<ModelServiceState>,
    trace: TraceContext,
    request: ModelGenerate,
    reply: ReplyHandle<Result<ModelGenerateReply, SystemError>>,
) {
    dispatch(
        ctx,
        trace,
        request,
        crate::search::GenerationTarget::Model(reply),
    );
}

pub(crate) fn dispatch(
    ctx: &mut ModuleContext<ModelServiceState>,
    trace: TraceContext,
    request: ModelGenerate,
    reply: crate::search::GenerationTarget,
) {
    let Some(rt_handle) = ctx.state.worker.handle().cloned() else {
        reply.finish(
            Err(SystemError::model_provider(
                "model tokio worker runtime is unavailable",
            )),
            &request,
        );
        return;
    };

    let dispatch_id = ctx.state.next_dispatch_id();
    let request_seq = ctx.state.next_request_seq();
    let exec_cancel = request.cancellation.child_token();
    if let Some(ref run_id) = trace.run_id {
        ctx.state
            .track_run_token(run_id, dispatch_id, exec_cancel.clone());
    }
    ctx.state.in_flight.insert(dispatch_id);
    ctx.state.metrics.adjust_in_flight(1);

    let endpoints = WorkerEndpoints {
        bus: ctx.bus.clone(),
        mailbox: ctx.mailbox.clone(),
        metrics: ctx.state.metrics.clone(),
    };
    let dispatch = GenerateDispatch {
        dispatch_id,
        request_seq,
        trace,
        request,
        exec_cancel,
        reply,
        snapshot: ctx.state.snapshot.clone(),
        module_config: ctx.state.config.clone(),
    };
    spawn_generate_task(&rt_handle, endpoints, dispatch);
}
