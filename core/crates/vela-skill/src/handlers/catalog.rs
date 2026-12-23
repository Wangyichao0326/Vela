//! Catalog query, skill enable/trust control, reload, and policy mode sync handlers.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::{
    policy::PolicyUpdateModes,
    skill::{SkillControl, SkillList, SkillReload, SkillUpdateModes},
};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::service::SkillServiceState;

type Context = ModuleContext<SkillServiceState>;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<Context>,
) -> Result<(), BusError> {
    let op_modes =
        bus.register_command::<SkillUpdateModes>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SkillUpdateModes>(op_modes, |ctx, env, reply| {
        update_modes(ctx, &env.payload.0);
        reply.reply(());
    });
    table.on_reply::<PolicyUpdateModes>(
        bus.registry().reply_opcode::<PolicyUpdateModes>(),
        |_, _| {},
    );

    let op_list =
        bus.register_command::<SkillList>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SkillList>(op_list, |ctx, _, reply| {
        reply.reply((ctx.state.catalog.load_full(), ctx.state.settings.clone()));
    });

    let op_control =
        bus.register_command::<SkillControl>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SkillControl>(op_control, |ctx, env, reply| {
        reply.reply(control_skills(&mut ctx.state, env.payload));
    });

    let op_reload =
        bus.register_command::<SkillReload>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SkillReload>(op_reload, |ctx, _, reply| {
        if ctx.state.shutting_down {
            reply.reply(Err(BusError::MailboxClosed {
                target: "skill".into(),
            }
            .into()));
            return;
        }
        ctx.state.scanner.reload(reply);
    });

    Ok(())
}

fn update_modes(ctx: &mut Context, update: &PolicyUpdateModes) {
    for task in ctx.state.pending.values_mut() {
        if let Some((_, mode)) = update
            .modes
            .iter()
            .find(|(id, _)| task.trace.run_id.as_ref() == Some(id))
        {
            task.request.policy_mode = *mode;
        }
    }
    if let Err(err) = ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(TraceContext::new(), update.clone()),
    ) {
        let affected = ctx.state.pending.extract_if(|_, task| {
            update
                .modes
                .iter()
                .any(|(id, _)| task.trace.run_id.as_ref() == Some(id))
        });
        for (_, task) in affected {
            ctx.state.metrics.inc_activations_failed();
            task.reply.reply(Err(err.clone().into()));
        }
        ctx.state.sync_pending_metric();
    }
}

fn control_skills(state: &mut SkillServiceState, command: SkillControl) -> Result<(), SystemError> {
    let settings = &mut state.settings;
    match command {
        SkillControl::TrustProject(trust) => settings.trust_project = trust,
        SkillControl::Enabled(name, enabled) => {
            if !state.catalog.load().metadata.contains_key(&name) {
                return Err(SystemError::SkillActivation("unknown skill".into()));
            }
            if enabled {
                settings.disabled.remove(&name);
            } else {
                settings.disabled.insert(name);
            }
        }
    }
    Ok(())
}
