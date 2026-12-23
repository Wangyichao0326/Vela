//! `SessionTrashChanged` cache invalidation handler for `Context`.

use tracing::debug;
use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::session::{SessionTrashAction, SessionTrashChanged};

use crate::service::ContextServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) {
    let op_trash = bus.subscribe_event::<SessionTrashChanged>(module_id, mailbox.clone());
    table.on_event::<SessionTrashChanged>(op_trash, |ctx, env| {
        if ctx.state.shutting_down {
            return;
        }
        match env.payload.action {
            SessionTrashAction::Trashed | SessionTrashAction::Purged => {
                let evicted_hist = ctx.state.history_cache.invalidate(&env.payload.session_id);
                ctx.state.calibrator.invalidate(&env.payload.session_id);
                if evicted_hist {
                    debug!(
                        session_id = %env.payload.session_id,
                        action = ?env.payload.action,
                        "evicted trashed/purged session from context cache"
                    );
                }
                ctx.state.sync_cache_metrics();
            }
            SessionTrashAction::Restored => {}
        }
    });
}
