//! Inbound external request dispatching from `Transport` into `Bus` commands.

use tracing::debug;
use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::orchestrator::RunListActive;
use vela_protocol::contracts::policy::PolicyListPending;
use vela_protocol::contracts::session::{LoadView, SessionLoad};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::codec::{GatewayError, GatewayRequest, OutboundResponse};
use crate::routing::ConnId;
use crate::service::{GatewayServiceState, PendingRequest, PendingSessionGet};
use crate::worker::ConnectionInbound;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) -> Result<(), BusError> {
    let op_in = bus.register_command::<ConnectionInbound>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConnectionInbound>(op_in, |ctx, env, reply| {
        reply.reply(());
        handle_inbound(ctx, env.payload);
    });

    let op_in_reply = bus.registry().reply_opcode::<ConnectionInbound>();
    table.on_reply::<ConnectionInbound>(op_in_reply, |_, _| {});
    Ok(())
}

struct InboundTarget {
    conn_id: ConnId,
    request_id: String,
}

fn handle_inbound(ctx: &mut ModuleContext<GatewayServiceState>, msg: ConnectionInbound) {
    if !ctx.state.routing.contains_connection(msg.conn_id) {
        return;
    }

    let request = match msg.action {
        Ok(req) => req,
        Err(err) => {
            ctx.state.routing.send_response(
                msg.conn_id,
                OutboundResponse {
                    request_id: msg.request_id,
                    outcome: Err(err),
                },
            );
            ctx.state.sync_metrics();
            return;
        }
    };

    let target = InboundTarget {
        conn_id: msg.conn_id,
        request_id: msg.request_id,
    };
    dispatch_request(ctx, target, request);
    ctx.state.sync_metrics();
}

fn dispatch_request(
    ctx: &mut ModuleContext<GatewayServiceState>,
    target: InboundTarget,
    request: GatewayRequest,
) {
    match request {
        GatewayRequest::SessionCreate(cmd) => {
            let route = PendingRequest::SessionCreate {
                conn_id: target.conn_id,
                request_id: target.request_id.clone(),
            };
            dispatch_simple(ctx, target, TraceContext::new(), cmd, route);
        }
        GatewayRequest::SessionGet { session_id } => {
            dispatch_session_get(ctx, target.conn_id, target.request_id, session_id);
        }
        GatewayRequest::RunStart(cmd) => {
            if ctx.state.shutting_down {
                ctx.state.routing.send_response(
                    target.conn_id,
                    OutboundResponse {
                        request_id: target.request_id,
                        outcome: Err(GatewayError::shutting_down()),
                    },
                );
                return;
            }
            let trace = TraceContext::new().with_session_id(cmd.session_id.clone());
            let route = PendingRequest::RunStart {
                conn_id: target.conn_id,
                request_id: target.request_id.clone(),
            };
            dispatch_simple(ctx, target, trace, cmd, route);
        }
        GatewayRequest::RunCancel(cmd) => {
            let trace = TraceContext::new().with_run_id(cmd.run_id.clone());
            let route = PendingRequest::RunCancel {
                conn_id: target.conn_id,
                request_id: target.request_id.clone(),
            };
            dispatch_simple(ctx, target, trace, cmd, route);
        }
        GatewayRequest::SetPolicyMode(cmd) => {
            let route = PendingRequest::SetPolicyMode {
                conn_id: target.conn_id,
                request_id: target.request_id.clone(),
            };
            dispatch_simple(ctx, target, TraceContext::new(), cmd, route);
        }
        GatewayRequest::ApprovalSubmit(cmd) => {
            let route = PendingRequest::ApprovalSubmit {
                conn_id: target.conn_id,
                request_id: target.request_id.clone(),
            };
            dispatch_simple(ctx, target, TraceContext::new(), cmd, route);
        }
    }
}

fn dispatch_simple<C: vela_protocol::Command>(
    ctx: &mut ModuleContext<GatewayServiceState>,
    target: InboundTarget,
    trace: TraceContext,
    cmd: C,
    route: PendingRequest,
) {
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, cmd))
    {
        Ok(msg_id) => {
            ctx.state.track_request(msg_id, route);
        }
        Err(err) => {
            let gw_err = GatewayError::from_system_error(&SystemError::BusError(err));
            ctx.state.routing.send_response(
                target.conn_id,
                OutboundResponse {
                    request_id: target.request_id,
                    outcome: Err(gw_err),
                },
            );
        }
    }
}

fn dispatch_session_get(
    ctx: &mut ModuleContext<GatewayServiceState>,
    conn_id: ConnId,
    request_id: String,
    session_id: vela_protocol::SessionId,
) {
    if !ctx.state.routing.begin_syncing(conn_id, session_id.clone()) {
        return;
    }

    let trace = TraceContext::new().with_session_id(session_id.clone());
    let load_cmd = SessionLoad {
        session_id: session_id.clone(),
        view: LoadView::Full,
        include_trashed: false,
    };
    let runs_cmd = RunListActive {
        session_id: session_id.clone(),
    };
    let policy_cmd = PolicyListPending {
        root_session_id: session_id.clone(),
    };

    let sent = send_session_get_triplet(ctx, &trace, load_cmd, runs_cmd, policy_cmd);
    match sent {
        Ok((id_load, id_runs, id_policy)) => {
            let sync_id = ctx.state.next_sync_id();
            ctx.state.pending_session_gets.insert(
                sync_id,
                PendingSessionGet::new(conn_id, request_id, session_id),
            );
            ctx.state
                .track_request(id_load, PendingRequest::SessionGetLoad { sync_id });
            ctx.state
                .track_request(id_runs, PendingRequest::SessionGetRuns { sync_id });
            ctx.state
                .track_request(id_policy, PendingRequest::SessionGetPolicy { sync_id });
            debug!(
                conn_id = conn_id.as_u64(),
                sync_id, "started session.get syncing"
            );
        }
        Err(err) => {
            ctx.state.routing.finish_syncing(conn_id, &session_id);
            let gw_err = GatewayError::from_system_error(&SystemError::BusError(err));
            ctx.state.routing.send_response(
                conn_id,
                OutboundResponse {
                    request_id,
                    outcome: Err(gw_err),
                },
            );
        }
    }
}

fn send_session_get_triplet(
    ctx: &ModuleContext<GatewayServiceState>,
    trace: &TraceContext,
    load_cmd: SessionLoad,
    runs_cmd: RunListActive,
    policy_cmd: PolicyListPending,
) -> Result<
    (
        vela_protocol::MessageId,
        vela_protocol::MessageId,
        vela_protocol::MessageId,
    ),
    BusError,
> {
    let id_load = ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace.clone(), load_cmd))?;
    let id_runs = ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace.clone(), runs_cmd))?;
    let id_policy = ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace.clone(), policy_cmd))?;
    Ok((id_load, id_runs, id_policy))
}
