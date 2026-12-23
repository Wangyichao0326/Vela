//! Connection lifecycle handlers (`ConnectionOpened` and `ConnectionClosed`).

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, ModuleContext};

use crate::service::GatewayServiceState;
use crate::worker::{ConnectionClosed, ConnectionOpened};

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) {
    let reg = bus.registry();
    let op_open = reg.control_opcode::<ConnectionOpened>();
    table.on_control::<ConnectionOpened>(op_open, |ctx, env| {
        let open = env.payload;
        if ctx.state.shutting_down {
            open.sender.close();
            return;
        }
        debug!(
            conn_id = open.conn_id.as_u64(),
            kind = ?open.kind,
            "registered gateway connection"
        );
        ctx.state
            .routing
            .register_connection(open.conn_id, open.kind, open.sender);
        ctx.state.sync_metrics();
    });

    let op_closed = reg.control_opcode::<ConnectionClosed>();
    table.on_control::<ConnectionClosed>(op_closed, |ctx, env| {
        let conn_id = env.payload.conn_id;
        if ctx.state.routing.remove_connection(conn_id) {
            ctx.state
                .pending_session_gets
                .retain(|_, pending| pending.conn_id != conn_id);
            debug!(conn_id = conn_id.as_u64(), "cleaned up gateway connection");
            ctx.state.sync_metrics();
        }
    });
}
