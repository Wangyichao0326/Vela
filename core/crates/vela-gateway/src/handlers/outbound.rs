//! Outbound `Bus` event forwarding and asynchronous `Reply` correlation.

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::model::{
    ModelCitations, ModelRequestFinished, ModelStreamReset, ModelTextDelta, ModelThinkingDelta,
    ModelToolCallDelta, ModelWebSearch,
};
use vela_protocol::contracts::orchestrator::{
    RunCancel, RunCancelled, RunFailed, RunFinished, RunListActive, RunStart, RunStarted,
    SetPolicyMode, StepFinished, StepStarted,
};
use vela_protocol::contracts::policy::{
    ApprovalRequired, ApprovalSubmit, ApprovalWithdrawn, PolicyListPending,
};
use vela_protocol::contracts::session::{SessionCreate, SessionLoad};
use vela_protocol::contracts::tool::{ToolException, ToolFinished, ToolStarted};
use vela_protocol::{BusError, Envelope, Event, SystemError};

use crate::codec::{
    GatewayError, GatewayEventKind, GatewayResult, OutboundEvent, OutboundResponse, SessionSnapshot,
};
use crate::service::{GatewayServiceState, PendingRequest, PendingSessionGet};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) {
    register_reply_handlers(bus, table);
    register_event_handlers(bus, module_id, mailbox, table);
}

fn register_reply_handlers(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) {
    let reg = bus.registry();

    table.on_reply::<SessionCreate>(
        reg.reply_opcode::<SessionCreate>(),
        handle_session_create_reply,
    );
    table.on_reply::<SessionLoad>(reg.reply_opcode::<SessionLoad>(), handle_session_load_reply);
    table.on_reply::<RunListActive>(reg.reply_opcode::<RunListActive>(), handle_run_list_reply);
    table.on_reply::<PolicyListPending>(
        reg.reply_opcode::<PolicyListPending>(),
        handle_policy_list_reply,
    );
    table.on_reply::<RunStart>(reg.reply_opcode::<RunStart>(), handle_run_start_reply);
    table.on_reply::<RunCancel>(reg.reply_opcode::<RunCancel>(), handle_run_cancel_reply);
    table.on_reply::<SetPolicyMode>(reg.reply_opcode::<SetPolicyMode>(), |ctx, env| {
        let Some(PendingRequest::SetPolicyMode {
            conn_id,
            request_id,
        }) = ctx.state.take_request(env.meta.correlation_id)
        else {
            return;
        };
        let outcome = flatten_sys_reply(env.payload)
            .map(GatewayResult::PolicyModeSet)
            .map_err(|err| GatewayError::from_system_error(&err));
        ctx.state.routing.send_response(
            conn_id,
            OutboundResponse {
                request_id,
                outcome,
            },
        );
        ctx.state.sync_metrics();
    });
    table.on_reply::<ApprovalSubmit>(
        reg.reply_opcode::<ApprovalSubmit>(),
        handle_approval_submit_reply,
    );
}

fn register_event_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) {
    macro_rules! sub {
        ($evt:ty, $variant:expr) => {
            subscribe_and_forward::<$evt>(bus, module_id, mailbox, table, $variant);
        };
    }

    sub!(RunStarted, GatewayEventKind::RunStarted);
    sub!(StepStarted, GatewayEventKind::StepStarted);
    sub!(StepFinished, GatewayEventKind::StepFinished);
    sub!(RunFinished, GatewayEventKind::RunFinished);
    sub!(RunFailed, GatewayEventKind::RunFailed);
    sub!(RunCancelled, GatewayEventKind::RunCancelled);
    sub!(ModelTextDelta, GatewayEventKind::ModelTextDelta);
    sub!(ModelThinkingDelta, GatewayEventKind::ModelThinkingDelta);
    sub!(ModelWebSearch, GatewayEventKind::ModelWebSearch);
    sub!(ModelCitations, GatewayEventKind::ModelCitations);
    sub!(ModelToolCallDelta, GatewayEventKind::ModelToolCallDelta);
    sub!(ModelStreamReset, GatewayEventKind::ModelStreamReset);
    sub!(ModelRequestFinished, GatewayEventKind::ModelRequestFinished);
    sub!(ApprovalRequired, GatewayEventKind::ApprovalRequired);
    sub!(ApprovalWithdrawn, GatewayEventKind::ApprovalWithdrawn);
    sub!(ToolStarted, GatewayEventKind::ToolStarted);
    sub!(ToolFinished, GatewayEventKind::ToolFinished);
    sub!(ToolException, GatewayEventKind::ToolException);
}

fn subscribe_and_forward<E: Event>(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
    wrap: fn(E) -> GatewayEventKind,
) {
    let opcode = bus.subscribe_event::<E>(module_id, mailbox.clone());
    table.on_event::<E>(opcode, move |ctx, env| {
        let outbound = OutboundEvent {
            delivery_class: env.payload.delivery_class(),
            trace: env.meta.trace,
            kind: wrap(env.payload),
        };
        let outcome = ctx.state.routing.route_event(&outbound);
        ctx.state.metrics.inc_dropped_deltas(outcome.dropped_deltas);
        ctx.state
            .metrics
            .inc_slow_disconnects(outcome.slow_disconnects);
        ctx.state.sync_metrics();
    });
}

fn flatten_sys_reply<T>(res: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match res {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}

fn handle_session_create_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<SessionCreate as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::SessionCreate {
        conn_id,
        request_id,
    }) = ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if !ctx.state.routing.contains_connection(conn_id) {
        ctx.state.sync_metrics();
        return;
    }

    let outcome = match flatten_sys_reply(env.payload) {
        Ok(meta) => {
            ctx.state
                .routing
                .subscribe_live(conn_id, meta.session_id.clone());
            Ok(GatewayResult::SessionCreated(meta))
        }
        Err(err) => Err(GatewayError::from_system_error(&err)),
    };
    ctx.state.routing.send_response(
        conn_id,
        OutboundResponse {
            request_id,
            outcome,
        },
    );
    ctx.state.sync_metrics();
}

fn handle_run_start_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<RunStart as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::RunStart {
        conn_id,
        request_id,
    }) = ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if !ctx.state.routing.contains_connection(conn_id) {
        ctx.state.sync_metrics();
        return;
    }

    let outcome = match flatten_sys_reply(env.payload) {
        Ok(reply) => Ok(GatewayResult::RunStarted(reply)),
        Err(err) => Err(GatewayError::from_system_error(&err)),
    };
    ctx.state.routing.send_response(
        conn_id,
        OutboundResponse {
            request_id,
            outcome,
        },
    );
    ctx.state.sync_metrics();
}

fn handle_run_cancel_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<RunCancel as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::RunCancel {
        conn_id,
        request_id,
    }) = ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if !ctx.state.routing.contains_connection(conn_id) {
        ctx.state.sync_metrics();
        return;
    }

    let outcome = match flatten_sys_reply(env.payload) {
        Ok(ack) => Ok(GatewayResult::RunCancelled(ack)),
        Err(err) => Err(GatewayError::from_system_error(&err)),
    };
    ctx.state.routing.send_response(
        conn_id,
        OutboundResponse {
            request_id,
            outcome,
        },
    );
    ctx.state.sync_metrics();
}

fn handle_approval_submit_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<ApprovalSubmit as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::ApprovalSubmit {
        conn_id,
        request_id,
    }) = ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if !ctx.state.routing.contains_connection(conn_id) {
        ctx.state.sync_metrics();
        return;
    }

    let outcome = match env.payload {
        Ok(Ok(ack)) => Ok(GatewayResult::ApprovalSubmitted(ack)),
        Ok(Err(err)) => Err(GatewayError::from_approval_error(&err)),
        Err(bus_err) => Err(GatewayError::from_system_error(&SystemError::BusError(
            bus_err,
        ))),
    };
    ctx.state.routing.send_response(
        conn_id,
        OutboundResponse {
            request_id,
            outcome,
        },
    );
    ctx.state.sync_metrics();
}

fn handle_session_load_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<SessionLoad as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::SessionGetLoad { sync_id }) =
        ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if let Some(pending) = ctx.state.pending_session_gets.get_mut(&sync_id) {
        pending.session = Some(flatten_sys_reply(env.payload));
    }
    try_finalize_session_get(ctx, sync_id);
}

fn handle_run_list_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<RunListActive as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::SessionGetRuns { sync_id }) =
        ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if let Some(pending) = ctx.state.pending_session_gets.get_mut(&sync_id) {
        pending.active_runs = Some(flatten_sys_reply(env.payload));
    }
    try_finalize_session_get(ctx, sync_id);
}

fn handle_policy_list_reply(
    ctx: &mut ModuleContext<GatewayServiceState>,
    env: Envelope<Result<<PolicyListPending as vela_protocol::Command>::Reply, BusError>>,
) {
    let Some(PendingRequest::SessionGetPolicy { sync_id }) =
        ctx.state.take_request(env.meta.correlation_id)
    else {
        return;
    };
    if let Some(pending) = ctx.state.pending_session_gets.get_mut(&sync_id) {
        pending.pending_approvals = Some(flatten_sys_reply(env.payload));
    }
    try_finalize_session_get(ctx, sync_id);
}

fn try_finalize_session_get(ctx: &mut ModuleContext<GatewayServiceState>, sync_id: u64) {
    let ready = ctx
        .state
        .pending_session_gets
        .get(&sync_id)
        .is_some_and(PendingSessionGet::is_complete);
    if !ready {
        return;
    }
    let Some(pending) = ctx.state.pending_session_gets.remove(&sync_id) else {
        return;
    };
    if !ctx.state.routing.contains_connection(pending.conn_id) {
        ctx.state.sync_metrics();
        return;
    }

    let conn_id = pending.conn_id;
    let session_id = pending.session_id;
    let request_id = pending.request_id;

    let (Some(sess_res), Some(runs_res), Some(pol_res)) = (
        pending.session,
        pending.active_runs,
        pending.pending_approvals,
    ) else {
        ctx.state.sync_metrics();
        return;
    };

    match (sess_res, runs_res, pol_res) {
        (Ok(session), Ok(active_runs), Ok(pending_approvals)) => {
            let sent = ctx.state.routing.send_response(
                conn_id,
                OutboundResponse {
                    request_id,
                    outcome: Ok(GatewayResult::SessionLoaded(Box::new(SessionSnapshot {
                        session,
                        active_runs,
                        pending_approvals,
                    }))),
                },
            );
            if sent {
                let flush_outcome = ctx.state.routing.finish_syncing(conn_id, &session_id);
                ctx.state
                    .metrics
                    .inc_dropped_deltas(flush_outcome.dropped_deltas);
                ctx.state
                    .metrics
                    .inc_slow_disconnects(flush_outcome.slow_disconnects);
            }
        }
        (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
            ctx.state.routing.abort_syncing(conn_id, &session_id);
            ctx.state.routing.send_response(
                conn_id,
                OutboundResponse {
                    request_id,
                    outcome: Err(GatewayError::from_system_error(&err)),
                },
            );
        }
    }
    ctx.state.sync_metrics();
}
