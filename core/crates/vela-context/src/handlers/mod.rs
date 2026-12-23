//! Bus handler registration entrypoint for `Context`.

pub(crate) mod assemble;
pub(crate) mod config_sync;
mod control;
mod invalidate;
mod reduction;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::ContextServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) -> Result<(), BusError> {
    assemble::register(bus, module_id, mailbox, table)?;
    reduction::register(bus, table);
    config_sync::register(bus, module_id, mailbox, table);
    invalidate::register(bus, module_id, mailbox, table);
    control::register(bus, table);
    Ok(())
}
