//! Request/reply continuations for non-blocking, sequential skill activation reads.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::{policy::PolicyCheck, skill::PrepareSkills, skill::ReadSkillPage};
use vela_protocol::{BusError, Command, Envelope, SystemError};

use crate::activation::Activation;
use crate::service::SkillServiceState;

type Context = ModuleContext<SkillServiceState>;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<Context>,
) -> Result<(), BusError> {
    let op_prepare =
        bus.register_command::<PrepareSkills>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<PrepareSkills>(op_prepare, |ctx, env, reply| {
        ctx.state.metrics.inc_activations_started();
        if ctx.state.shutting_down {
            ctx.state.metrics.inc_activations_failed();
            reply.reply(Err(BusError::MailboxClosed {
                target: "skill".into(),
            }
            .into()));
            return;
        }
        let catalog = ctx.state.catalog.load_full();
        let mut task = Activation::new(env.meta.trace, env.payload, &catalog, reply);
        match task.resolve(&catalog, &ctx.state.settings) {
            Ok(()) => advance(ctx, task),
            Err(err) => {
                ctx.state.metrics.inc_activations_failed();
                task.reply.reply(Err(err));
            }
        }
    });

    table.on_reply::<PolicyCheck>(bus.registry().reply_opcode::<PolicyCheck>(), |ctx, env| {
        let Some(mut task) = env
            .meta
            .correlation_id
            .and_then(|id| ctx.state.pending.remove(&id))
        else {
            return;
        };
        ctx.state.sync_pending_metric();
        let result = env
            .payload
            .map_err(SystemError::from)
            .and_then(std::convert::identity)
            .and_then(|verdict| task.approved(&verdict));
        match result {
            Ok(call) => send(ctx, task, call),
            Err(err) => {
                ctx.state.metrics.inc_activations_failed();
                task.reply.reply(Err(err));
            }
        }
    });

    table.on_reply::<ReadSkillPage>(
        bus.registry().reply_opcode::<ReadSkillPage>(),
        |ctx, env| {
            let Some(mut task) = env
                .meta
                .correlation_id
                .and_then(|id| ctx.state.pending.remove(&id))
            else {
                return;
            };
            ctx.state.sync_pending_metric();
            let result = env
                .payload
                .map_err(SystemError::from)
                .and_then(std::convert::identity)
                .and_then(|page| task.append(&page));
            match result {
                Ok(()) => advance(ctx, task),
                Err(err) => {
                    ctx.state.metrics.inc_activations_failed();
                    task.reply.reply(Err(err));
                }
            }
        },
    );

    Ok(())
}

fn advance(ctx: &mut Context, mut task: Activation) {
    match task.policy() {
        Ok(Some(check)) => send(ctx, task, check),
        Ok(None) => {
            ctx.state.metrics.inc_activations_completed();
            task.reply.reply(Ok(task.skills));
        }
        Err(err) => {
            ctx.state.metrics.inc_activations_failed();
            task.reply.reply(Err(err));
        }
    }
}

fn send<C: Command>(ctx: &mut Context, task: Activation, command: C) {
    if task.request.cancellation.is_cancelled() {
        ctx.state.metrics.inc_activations_failed();
        task.reply
            .reply(Err(SystemError::SkillActivation("cancelled".into())));
        return;
    }
    let envelope = Envelope::new(task.trace.clone(), command);
    match ctx.bus.send_command(&ctx.mailbox, envelope) {
        Ok(id) => {
            ctx.state.pending.insert(id, task);
            ctx.state.sync_pending_metric();
        }
        Err(err) => {
            ctx.state.metrics.inc_activations_failed();
            task.reply.reply(Err(err.into()));
        }
    }
}
