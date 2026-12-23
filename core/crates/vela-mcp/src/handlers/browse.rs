//! User-driven MCP resource and prompt template browsing handler.

use std::time::Duration;

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;
use vela_protocol::contracts::mcp::McpBrowse;

use crate::bridge::content;
use crate::service::McpServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<McpServiceState>>,
) -> Result<(), BusError> {
    let op = bus.register_command::<McpBrowse>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<McpBrowse>(op, |ctx, env, reply| {
        ctx.state.metrics.inc_browse_requests();
        if ctx.state.shutting_down {
            reply.reply(Err("MCP plugin shutting down"));
            return;
        }
        let peers = ctx.state.peers.clone();
        let handle = ctx.state.worker.handle();
        handle.spawn(async move {
            let response = tokio::time::timeout(
                Duration::from_secs(10),
                content::browse(&peers, env.payload),
            )
            .await
            .unwrap_or(Err("request timed out"));
            reply.reply(response);
        });
    });
    Ok(())
}
