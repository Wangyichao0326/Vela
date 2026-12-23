//! Priority-lane control handlers (`RunCancelNotice` and `ShutdownSignal`) for `Policy`.

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownSignal};

use crate::service::PolicyServiceState;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) {
    let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
    table.on_control::<RunCancelNotice>(op_cancel, |ctx, env| {
        debug!(run_id = %env.payload.run_id, "policy received priority RunCancelNotice");
        ctx.state.mark_run_dispatches_cancelled(&env.payload.run_id);
        let meta_cancelled = ctx.state.pending_metadata.cancel_run(&env.payload.run_id);
        let app_cancelled = ctx.state.pending_approvals.cancel_run(&env.payload.run_id);
        let expired = ctx.state.pending_approvals.purge_cancelled_tokens();
        ctx.state
            .metrics
            .record_cancelled_approval(meta_cancelled + app_cancelled + expired);
        ctx.state
            .metrics
            .set_pending_metadata_batches(ctx.state.pending_metadata.len());
        ctx.state
            .metrics
            .set_pending_approval_batches(ctx.state.pending_approvals.len());
    });

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        ctx.state.filesystem_epoch.cancel();
        ctx.state.worker.stop_accepting();
        ctx.state.mark_all_dispatches_cancelled();
        let meta_cancelled = ctx.state.pending_metadata.cancel_all();
        let app_cancelled = ctx.state.pending_approvals.cancel_all();
        ctx.state
            .metrics
            .record_cancelled_approval(meta_cancelled + app_cancelled);
        ctx.state.metrics.set_pending_metadata_batches(0);
        ctx.state.metrics.set_pending_approval_batches(0);
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
}
