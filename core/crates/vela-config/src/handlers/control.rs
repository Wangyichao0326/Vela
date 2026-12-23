//! Control-plane shutdown handler for `Config`.

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::ShutdownSignal;

use crate::service::{ConfigServiceState, ReloadLifecycle};

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) {
    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        if handle_shutdown(&mut ctx.state) {
            ctx.request_stop();
        }
    });
}

fn handle_shutdown(state: &mut ConfigServiceState) -> bool {
    state.shutting_down = true;
    for waiter in state.refresh_waiters.drain(..) {
        waiter.reply(Err(vela_protocol::contracts::config::PresetError(
            "config is shutting down".into(),
        )));
    }
    if matches!(state.reload, ReloadLifecycle::Idle) {
        state.worker.stop_accepting();
        true
    } else {
        false
    }
}
