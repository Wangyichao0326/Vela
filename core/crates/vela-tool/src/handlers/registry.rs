//! Tool listing and Mode B plugin registration/unregistration handlers.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::tool::{
    ToolDelta, ToolRegistryChanged, WEB_SEARCH, WebSearchBackends,
};
use vela_protocol::contracts::tool::{ToolList, ToolRegister, ToolUnregister};
use vela_protocol::{BusError, Envelope, TraceContext};

use crate::registry::SearchBindingChange;
use crate::service::ToolServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    let op_list =
        bus.register_command::<ToolList>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ToolList>(op_list, |ctx, env, reply| {
        reply.reply(Ok(ctx.state.registry.list(env.payload.filter.as_ref())));
    });

    let op_search = bus.register_command::<WebSearchBackends>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<WebSearchBackends>(op_search, |ctx, env, reply| {
        let result = ctx.state.registry.set_search_backends(&env.payload);
        reply.reply(result.map(|change| match change {
            SearchBindingChange::Unchanged => {}
            SearchBindingChange::Added => notify_change(&mut ctx.state, &ctx.bus, &[]),
            SearchBindingChange::Removed => {
                notify_change(&mut ctx.state, &ctx.bus, &[WEB_SEARCH.into()]);
            }
            SearchBindingChange::Rebound { mode_changed } => {
                for (rid, did) in ctx.state.mode_b.settle_rebound(&ctx.bus, WEB_SEARCH) {
                    ctx.state.remove_run_token(rid.as_ref(), did);
                }
                if mode_changed {
                    notify_change(&mut ctx.state, &ctx.bus, &[]);
                }
            }
        }));
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });

    let op_reg =
        bus.register_command::<ToolRegister>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ToolRegister>(op_reg, |ctx, env, reply| {
        let res = ctx.state.registry.register_mode_b(env.payload);
        if res.is_ok() {
            let (mode_a, mode_b) = ctx.state.registry.counts();
            ctx.state.metrics.set_registry_counts(mode_a, mode_b);
            ctx.bus
                .publish_event(&Envelope::new(env.meta.trace, ToolRegistryChanged));
        }
        reply.reply(res);
    });

    let op = bus.register_command::<ToolDelta>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ToolDelta>(op, |ctx, env, reply| {
        let result = ctx.state.registry.apply_delta(env.payload);
        reply.reply(result.map(|names| notify_change(&mut ctx.state, &ctx.bus, &names)));
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });

    let op_unreg =
        bus.register_command::<ToolUnregister>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ToolUnregister>(op_unreg, |ctx, env, reply| {
        let count = handle_unregister(&mut ctx.state, &ctx.bus, &env.payload);
        let should_stop = ctx.state.should_stop_now();
        reply.reply(Ok(count));
        if should_stop {
            ctx.request_stop();
        }
    });

    Ok(())
}

fn handle_unregister(state: &mut ToolServiceState, bus: &BusHandle, cmd: &ToolUnregister) -> usize {
    let removed = state.registry.unregister_mode_b(&cmd.target);
    if removed.is_empty() {
        return 0;
    }
    notify_change(state, bus, &removed);
    removed.len()
}

fn notify_change(state: &mut ToolServiceState, bus: &BusHandle, removed: &[String]) {
    let (mode_a, mode_b) = state.registry.counts();
    state.metrics.set_registry_counts(mode_a, mode_b);
    for (rid, did) in state.mode_b.settle_unregistered(bus, removed) {
        state.remove_run_token(rid.as_ref(), did);
    }
    bus.publish_event(&Envelope::new(TraceContext::new(), ToolRegistryChanged));
}
