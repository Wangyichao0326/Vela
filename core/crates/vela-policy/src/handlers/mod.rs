//! Bus handler registration entrypoint for `Policy`.

mod approval;
mod check;
pub(crate) mod config_sync;
mod control;
mod filesystem;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::PolicyServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) -> Result<(), BusError> {
    filesystem::register(bus, module_id, mailbox, table)?;
    check::register(bus, module_id, mailbox, table)?;
    approval::register(bus, module_id, mailbox, table)?;
    config_sync::register(bus, module_id, mailbox, table);
    control::register(bus, table);
    Ok(())
}
