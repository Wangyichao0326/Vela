//! Bus handler registration entrypoint for `Gateway`.

pub(crate) mod connection;
pub(crate) mod control;
pub(crate) mod inbound;
pub(crate) mod outbound;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::GatewayServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<GatewayServiceState>>,
) -> Result<(), BusError> {
    inbound::register(bus, module_id, mailbox, table)?;
    outbound::register(bus, module_id, mailbox, table);
    connection::register(bus, table);
    control::register(bus, table);
    Ok(())
}
