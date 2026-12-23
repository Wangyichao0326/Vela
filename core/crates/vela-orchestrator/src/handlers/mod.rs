//! Bus handler registration entrypoint for `Orchestrator`.

pub(crate) mod control;
mod filesystem;
pub(crate) mod run_start;
pub(crate) mod settlement;
mod skills;
pub(crate) mod step;
pub(crate) mod subagent;
pub(crate) mod tool_exec;
pub(crate) mod trash_gate;

use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;

use crate::service::OrchestratorServiceState;

pub(crate) fn register_handlers(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) -> Result<(), BusError> {
    run_start::register(bus, module_id, mailbox, table)?;
    filesystem::register(bus, module_id, mailbox, table)?;
    skills::register(bus, table);
    step::register(bus, table);
    tool_exec::register(bus, table);
    subagent::register(bus, table);
    trash_gate::register(bus, module_id, mailbox, table)?;
    control::register(bus, module_id, mailbox, table)?;
    Ok(())
}
