//! Priority-lane control handlers (`ShutdownSignal` and drain completion).

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::ShutdownSignal;

use crate::service::GatewayServiceState;
use crate::worker::DrainElapsed;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) {
    let reg = bus.registry();
    let op_shutdown = reg.control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, env| {
        debug!("gateway received ShutdownSignal");
        ctx.state.shutting_down = true;
        ctx.state.worker.stop_accepting();

        let drain_ms = env
            .payload
            .grace_period_ms
            .map_or(ctx.state.config.shutdown_drain_ms, |grace| {
                grace.min(ctx.state.config.shutdown_drain_ms)
            });

        if drain_ms == 0 || ctx.state.routing.counts().0 == 0 {
            finish_shutdown(ctx);
        } else {
            ctx.state.worker.schedule_shutdown_drain(
                ctx.bus.clone(),
                ctx.mailbox.clone(),
                drain_ms,
            );
        }
    });

    let op_drain = reg.control_opcode::<DrainElapsed>();
    table.on_control::<DrainElapsed>(op_drain, |ctx, _env| {
        debug!("gateway shutdown drain elapsed; closing transports");
        finish_shutdown(ctx);
    });
}

fn finish_shutdown(ctx: &mut ModuleContext<GatewayServiceState>) {
    ctx.state.routing.close_all();
    ctx.state.worker.stop_all_transports();
    ctx.state.sync_metrics();
    ctx.request_stop();
}
