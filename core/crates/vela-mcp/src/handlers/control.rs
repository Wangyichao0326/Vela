//! Priority-lane lifecycle control handlers for `MCP`.

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::control::ShutdownSignal;

use crate::service::McpServiceState;

pub(super) fn register(bus: &BusHandle, table: &mut DispatchTable<ModuleContext<McpServiceState>>) {
    let op_shutdown = bus.registry().control_opcode::<ShutdownSignal>();
    table.on_control::<ShutdownSignal>(op_shutdown, |ctx, _env| {
        ctx.state.shutting_down = true;
        ctx.request_stop();
    });
}
