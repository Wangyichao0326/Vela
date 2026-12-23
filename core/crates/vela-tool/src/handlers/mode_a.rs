//! Mode A worker dispatch and completion callback handlers.

use std::sync::Arc;

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::{BusError, SystemError, ToolResult};

use crate::dispatch::{BusEndpoints, ModeADispatch, spawn_mode_a_task};
use crate::registry::ModeAToolHandler;
use crate::service::ToolServiceState;
use crate::worker::ModeACompleted;

use super::execute::DispatchMeta;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    let op_a_done =
        bus.register_command::<ModeACompleted>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ModeACompleted>(op_a_done, |ctx, env, reply| {
        ctx.state.in_flight_mode_a.remove(&env.payload.dispatch_id);
        ctx.state.metrics.adjust_in_flight(-1, 0);
        ctx.state
            .remove_run_token(env.payload.run_id.as_ref(), env.payload.dispatch_id);
        let should_stop = ctx.state.should_stop_now();
        reply.reply(());
        if should_stop {
            ctx.request_stop();
        }
    });
    table.on_reply::<ModeACompleted>(bus.registry().reply_opcode::<ModeACompleted>(), |_, _| {});
    Ok(())
}

pub(super) fn start(
    state: &mut ToolServiceState,
    endpoints: &BusEndpoints<'_>,
    meta: DispatchMeta,
    handler: Arc<dyn ModeAToolHandler>,
    reply: ReplyHandle<Result<ToolResult, SystemError>>,
) {
    let Some(rt_handle) = state.worker.handle().cloned() else {
        reply.reply(Err(SystemError::StorageError(
            "tool tokio runtime is unavailable".to_owned(),
        )));
        return;
    };
    let dispatch_id = state.next_dispatch_id();
    let exec_cancel = meta.cancellation.child_token();
    if let Some(ref rid) = meta.trace.run_id {
        state.track_run_token(rid, dispatch_id, exec_cancel.clone());
    }
    state.in_flight_mode_a.insert(dispatch_id);
    state.metrics.adjust_in_flight(1, 0);

    let req = ModeADispatch {
        dispatch_id,
        trace: meta.trace,
        call_id: meta.call_id,
        tool_name: meta.tool_name,
        args: meta.args,
        allowlist: meta.allowlist,
        timeout_ms: meta.timeout_ms,
        exec_cancel,
        working_directory: state.config.working_directory.clone(),
        limits: state.config.limits,
        handler,
        reply,
    };
    spawn_mode_a_task(
        &rt_handle,
        endpoints.bus,
        endpoints.mailbox,
        &state.metrics,
        req,
    );
}
