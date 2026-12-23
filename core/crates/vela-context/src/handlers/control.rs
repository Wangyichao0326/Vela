//! Priority-lane control handlers (`RunCancelNotice` and `ShutdownSignal`) for `Context`.

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownSignal};

use crate::service::ContextServiceState;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) {
    let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
    table.on_control::<RunCancelNotice>(op_cancel, |ctx, env| {
        debug!(run_id = %env.payload.run_id, "context received priority RunCancelNotice");
        ctx.state.mark_run_dispatches_cancelled(&env.payload.run_id);
        let (cancelled_count, dispatches) = ctx.state.pending.cancel_run(&env.payload.run_id);
        for dispatch_id in dispatches {
            ctx.state.cancelled_dispatches.insert(dispatch_id);
        }
        if cancelled_count > 0 {
            ctx.state
                .metrics
                .record_assemble_cancelled(cancelled_count as u64);
        }
        ctx.state.sync_cache_metrics();
    });

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        ctx.state.worker.stop_accepting();
        ctx.state.mark_all_dispatches_cancelled();
        let (cancelled_count, dispatches) = ctx.state.pending.cancel_all("context-shutting-down");
        for dispatch_id in dispatches {
            ctx.state.cancelled_dispatches.insert(dispatch_id);
        }
        if cancelled_count > 0 {
            ctx.state
                .metrics
                .record_assemble_cancelled(cancelled_count as u64);
        }
        ctx.state.sync_cache_metrics();
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
}
