//! Priority-lane control handlers (`RunCancelNotice` and `ShutdownSignal`) for `Model`.

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownSignal};

use crate::service::ModelServiceState;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<ModelServiceState>>,
) {
    let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
    table.on_control::<RunCancelNotice>(op_cancel, |ctx, env| {
        debug!(run_id = %env.payload.run_id, "model received priority RunCancelNotice");
        ctx.state.cancel_run(&env.payload.run_id);
    });

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        ctx.state.cancel_all();
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
}
