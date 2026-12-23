//! Mode B dynamic plugin invocation, reply, deadline, and grace settlement handlers.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::tool::ToolInvoke;
use vela_protocol::{BusError, Opcode, SystemError, ToolResult};

use crate::dispatch::{BusEndpoints, ModeBDispatch};
use crate::service::ToolServiceState;
use crate::worker::{ModeBDeadline, ModeBGraceExpired};

use super::execute::DispatchMeta;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    let op_invoke_reply = bus.registry().reply_opcode::<ToolInvoke>();
    table.on_reply::<ToolInvoke>(op_invoke_reply, |ctx, env| {
        if let Some((rid, did)) = ctx.state.mode_b.handle_reply(&ctx.bus, env) {
            ctx.state.remove_run_token(rid.as_ref(), did);
            if ctx.state.should_stop_now() {
                ctx.request_stop();
            }
        }
    });

    let op_b_deadline =
        bus.register_command::<ModeBDeadline>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ModeBDeadline>(op_b_deadline, |ctx, env, reply| {
        let rt = ctx.state.worker.handle();
        let endpoints = BusEndpoints {
            bus: &ctx.bus,
            mailbox: &ctx.mailbox,
        };
        ctx.state.mode_b.handle_deadline(
            &endpoints,
            rt,
            env.payload.dispatch_id,
            env.payload.timed_out,
        );
        reply.reply(());
    });
    table.on_reply::<ModeBDeadline>(bus.registry().reply_opcode::<ModeBDeadline>(), |_, _| {});

    let op_b_grace =
        bus.register_command::<ModeBGraceExpired>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ModeBGraceExpired>(op_b_grace, |ctx, env, reply| {
        if let Some((rid, did)) = ctx
            .state
            .mode_b
            .handle_grace_expired(&ctx.bus, env.payload.dispatch_id)
        {
            ctx.state.remove_run_token(rid.as_ref(), did);
        }
        let should_stop = ctx.state.should_stop_now();
        reply.reply(());
        if should_stop {
            ctx.request_stop();
        }
    });
    table.on_reply::<ModeBGraceExpired>(
        bus.registry().reply_opcode::<ModeBGraceExpired>(),
        |_, _| {},
    );

    Ok(())
}

pub(super) fn start(
    state: &mut ToolServiceState,
    endpoints: &BusEndpoints<'_>,
    meta: DispatchMeta,
    target_opcode: Opcode,
    reply: ReplyHandle<Result<ToolResult, SystemError>>,
) {
    let dispatch_id = state.next_dispatch_id();
    let exec_cancel = meta.cancellation.child_token();
    let rt = state.worker.handle();
    let req = ModeBDispatch {
        dispatch_id,
        target_opcode,
        trace: meta.trace,
        call_id: meta.call_id,
        tool_name: meta.tool_name,
        args: meta.args,
        timeout_ms: meta.timeout_ms,
        exec_cancel,
        reply,
    };
    if let Some((rid, did, tok)) = state
        .mode_b
        .dispatch(endpoints.bus, endpoints.mailbox, rt, req)
    {
        state.track_run_token(&rid, did, tok);
    }
}
