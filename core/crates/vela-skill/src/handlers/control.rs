//! Priority-lane lifecycle control handlers for `Skill`.

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::ShutdownSignal;

use crate::service::SkillServiceState;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<SkillServiceState>>,
) {
    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        ctx.state.scanner.stop_accepting();
        for (_, task) in ctx.state.pending.drain() {
            ctx.state.metrics.inc_activations_failed();
            task.reply
                .reply(Err(vela_protocol::BusError::MailboxClosed {
                    target: "skill".into(),
                }
                .into()));
        }
        ctx.state.sync_pending_metric();
        ctx.request_stop();
    });
}
