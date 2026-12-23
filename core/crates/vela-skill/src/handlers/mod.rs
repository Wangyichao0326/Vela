//! Bus handler registration entrypoint for `Skill`.

mod activate;
mod catalog;
mod control;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::SkillServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SkillServiceState>>,
) -> Result<(), BusError> {
    catalog::register(bus, module_id, mailbox, table)?;
    activate::register(bus, module_id, mailbox, table)?;
    control::register(bus, table);
    Ok(())
}
