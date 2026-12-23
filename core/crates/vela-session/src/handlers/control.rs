//! Priority-lane control and internal IO completion handlers for `Session`.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;
use vela_protocol::contracts::control::ShutdownSignal;

use crate::service::SessionServiceState;
use crate::worker::IoTaskCompleted;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    let op_done =
        bus.register_command::<IoTaskCompleted>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<IoTaskCompleted>(op_done, |ctx, env, reply| {
        ctx.state.complete_job(env.payload.job_id);
        let should_stop = ctx.state.should_stop_now();
        reply.reply(());
        if should_stop {
            ctx.state.worker.stop_accepting();
            ctx.request_stop();
        }
    });
    table.on_reply::<IoTaskCompleted>(bus.registry().reply_opcode::<IoTaskCompleted>(), |_, _| {});

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        if ctx.state.should_stop_now() {
            ctx.state.worker.stop_accepting();
            ctx.request_stop();
        }
    });

    Ok(())
}
