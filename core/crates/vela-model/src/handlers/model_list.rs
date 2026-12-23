//! `ModelList` command handler returning current providers and model capabilities.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;
use vela_protocol::contracts::model::ModelList;

use crate::router::list_models;
use crate::service::ModelServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ModelServiceState>>,
) -> Result<(), BusError> {
    let op_list =
        bus.register_command::<ModelList>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ModelList>(op_list, |ctx, _env, reply| {
        if ctx.state.shutting_down {
            reply.reply(Ok(Vec::new()));
            return;
        }
        let snap = ctx.state.snapshot.load();
        reply.reply(Ok(list_models(&snap.providers)));
    });
    Ok(())
}
