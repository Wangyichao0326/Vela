//! Bus handlers for dynamic OAuth token resolution, listing, and logout.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::config::{AuthListAccounts, AuthLogout, AuthResolveToken};
use vela_protocol::{BusError, SystemError};

use crate::auth::{AccountKey, AuthStore};
use crate::service::ConfigServiceState;
use crate::worker::AuthJob;

pub(super) fn register(
    bus: &BusHandle,
    id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) -> Result<(), BusError> {
    let op_resolve =
        bus.register_command::<AuthResolveToken>(id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<AuthResolveToken>(op_resolve, |ctx, env, reply| {
        if ctx.state.shutting_down {
            reply.reply(Err(SystemError::model_provider("config is shutting down")));
            return;
        }
        ctx.state.worker.submit_auth(AuthJob {
            request: env.payload,
            reply,
        });
    });

    let op_list =
        bus.register_command::<AuthListAccounts>(id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<AuthListAccounts>(op_list, |ctx, _, reply| {
        let Some(store) = auth_store(&ctx.state) else {
            reply.reply(Err(SystemError::model_provider(
                "no user-global config path is available for auth.toml",
            )));
            return;
        };
        reply.reply(store.list_summaries().map_err(SystemError::from));
    });

    let op_logout =
        bus.register_command::<AuthLogout>(id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<AuthLogout>(op_logout, |ctx, env, reply| {
        let Some(store) = auth_store(&ctx.state) else {
            reply.reply(Err(SystemError::model_provider(
                "no user-global config path is available for auth.toml",
            )));
            return;
        };
        let key = AccountKey::new(env.payload.scheme, env.payload.account);
        reply.reply(store.remove(&key).map(|_| ()).map_err(SystemError::from));
    });

    Ok(())
}

fn auth_store(state: &ConfigServiceState) -> Option<AuthStore> {
    state.auth_store.clone()
}
