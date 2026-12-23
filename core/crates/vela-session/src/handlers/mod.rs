//! Bus command, reply, and control handler registration for `Session`.

mod control;
mod folder;
mod history;
mod session;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::SessionServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    session::register(bus, module_id, mailbox, table)?;
    history::register(bus, module_id, mailbox, table)?;
    folder::register(bus, module_id, mailbox, table)?;
    control::register(bus, module_id, mailbox, table)?;
    Ok(())
}
