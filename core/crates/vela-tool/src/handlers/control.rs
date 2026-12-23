//! Priority-lane control handlers (`RunCancelNotice` and `ShutdownSignal`) for `Tool`.

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::Event;
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownSignal};
use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunFinished};

use crate::service::ToolServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) {
    let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
    table.on_control::<RunCancelNotice>(op_cancel, |ctx, env| {
        debug!(run_id = %env.payload.run_id, "tool received priority RunCancelNotice");
        ctx.state.cancel_run_tokens(&env.payload.run_id);
        ctx.state.shell_jobs.cancel_run(&env.payload.run_id);
    });

    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        if handle_shutdown(&mut ctx.state) {
            ctx.request_stop();
        }
    });

    subscribe_run_end::<RunFinished>(bus, module_id, mailbox, table);
    subscribe_run_end::<RunFailed>(bus, module_id, mailbox, table);
    subscribe_run_end::<RunCancelled>(bus, module_id, mailbox, table);
}

fn subscribe_run_end<E: Event>(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) {
    let opcode = bus.subscribe_event::<E>(module_id, mailbox.clone());
    table.on_event::<E>(opcode, |ctx, env| {
        if let Some(run_id) = env.meta.trace.run_id.as_ref() {
            ctx.state.shell_jobs.cancel_run(run_id);
        }
    });
}

fn handle_shutdown(state: &mut ToolServiceState) -> bool {
    state.shutting_down = true;
    state.cancel_all_tokens();
    state.shell_jobs.cancel_all();
    state.mode_b.cancel_all();
    state.should_stop_now()
}
