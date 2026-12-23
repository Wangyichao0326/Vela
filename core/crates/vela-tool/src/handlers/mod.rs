//! Bus command, reply, and control handler registration for `Tool`.

mod control;
mod execute;
mod filesystem;
mod mode_a;
mod mode_b;
mod registry;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::ToolServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    execute::register(bus, module_id, mailbox, table)?;
    filesystem::register(bus, module_id, mailbox, table)?;
    registry::register(bus, module_id, mailbox, table)?;
    mode_a::register(bus, module_id, mailbox, table)?;
    mode_b::register(bus, module_id, mailbox, table)?;
    control::register(bus, module_id, mailbox, table);
    Ok(())
}
