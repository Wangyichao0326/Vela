//! Bus command, reply, and control handler registration for `Config`.

mod auth;
mod control;
mod models;
mod query;
mod reload;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::ConfigServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) -> Result<(), BusError> {
    auth::register(bus, module_id, mailbox, table)?;
    models::register(bus, module_id, mailbox, table)?;
    query::register(bus, module_id, mailbox, table)?;
    reload::register(bus, module_id, mailbox, table)?;
    control::register(bus, table);
    Ok(())
}
