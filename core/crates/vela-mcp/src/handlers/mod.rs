//! Bus handler registration entrypoint for `MCP`.

mod browse;
mod control;
mod invoke;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::{BusError, Opcode};

use crate::service::McpServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<McpServiceState>>,
) -> Result<Opcode, BusError> {
    browse::register(bus, module_id, mailbox, table)?;
    let invoke_opcode = invoke::register(bus, module_id, mailbox, table)?;
    control::register(bus, table);
    Ok(invoke_opcode)
}
