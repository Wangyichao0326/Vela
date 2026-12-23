//! Dynamic Mode B `ToolInvoke` bridge handler for `MCP`.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::tool::{ToolInvoke, ToolInvokeReply};
use vela_protocol::{BusError, Opcode, ToolOutcome};

use crate::bridge::client;
use crate::service::McpServiceState;

const MCP_INVOKE_OPCODE_NAME: &str = "plugin.mcp.invoke";

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<McpServiceState>>,
) -> Result<Opcode, BusError> {
    let opcode = bus.register_dynamic_command(
        module_id,
        MCP_INVOKE_OPCODE_NAME,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_dynamic_command(opcode, |ctx, env, reply| {
        if let Ok(call) = env.payload.downcast::<ToolInvoke>() {
            ctx.state.metrics.inc_invoke_requests();
            let peers = ctx.state.peers.clone();
            let metrics = ctx.state.metrics.clone();
            let handle = ctx.state.worker.handle();
            handle.spawn(async move {
                let dispatch_id = call.dispatch_id;
                let outcome = client::invoke(&peers, *call).await;
                if matches!(outcome, ToolOutcome::Error { .. }) {
                    metrics.inc_invoke_errors();
                }
                reply.reply(Box::new(ToolInvokeReply {
                    dispatch_id,
                    outcome,
                }));
            });
        }
    });
    Ok(opcode)
}
