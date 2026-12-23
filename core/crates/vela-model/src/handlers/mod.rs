//! Bus handler registration entrypoint for `Model`.

mod config_sync;
mod control;
pub(crate) mod generate;
mod model_list;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::ModelServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ModelServiceState>>,
) -> Result<(), BusError> {
    generate::register(bus, module_id, mailbox, table)?;
    model_list::register(bus, module_id, mailbox, table)?;
    config_sync::register(bus, module_id, mailbox, table)?;
    control::register(bus, table);
    Ok(())
}
