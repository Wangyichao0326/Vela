//! `ConfigUpdated` subscription and non-blocking `ConfigGetProviders` reconciliation.

use std::sync::Arc;

use tracing::{debug, warn};
use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::config::{
    ConfigGetProviders, ConfigSection, ConfigUpdated, ProviderSnapshot,
};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::service::ModelServiceState;
use crate::transport::ProviderRegistrySnapshot;
use crate::worker::ProviderSnapshotBuilt;

use super::generate;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ModelServiceState>>,
) -> Result<(), BusError> {
    let op_updated = bus.subscribe_event::<ConfigUpdated>(module_id, mailbox.clone());
    table.on_event::<ConfigUpdated>(op_updated, |ctx, env| {
        if ctx.state.shutting_down {
            return;
        }
        if env
            .payload
            .changed_sections
            .contains(&ConfigSection::Providers)
        {
            debug!(
                revision = env.payload.revision,
                "model noticed provider config update"
            );
            request_provider_sync(ctx);
        }
    });

    let op_get_reply = bus.registry().reply_opcode::<ConfigGetProviders>();
    table.on_reply::<ConfigGetProviders>(op_get_reply, |ctx, env| {
        handle_providers_reply(ctx, env.payload);
    });

    let op_built = bus.register_command::<ProviderSnapshotBuilt>(
        module_id,
        mailbox.clone(),
        DeliveryLane::High,
    )?;
    table.on_command::<ProviderSnapshotBuilt>(op_built, |ctx, env, reply| {
        apply_built_snapshot(ctx, env.payload.snapshot);
        reply.reply(());
    });
    table.on_reply::<ProviderSnapshotBuilt>(
        bus.registry().reply_opcode::<ProviderSnapshotBuilt>(),
        |_, _| {},
    );

    Ok(())
}

pub(super) fn request_provider_sync(ctx: &mut ModuleContext<ModelServiceState>) {
    if ctx.state.config_sync_in_flight || ctx.state.shutting_down {
        return;
    }

    let env = Envelope::new(TraceContext::new(), ConfigGetProviders);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => {
            ctx.state.config_sync_in_flight = true;
        }
        Err(err) => {
            warn!(error = %err, "failed to dispatch ConfigGetProviders");
            fail_pending_sync_waiters(ctx, &SystemError::BusError(err));
        }
    }
}

fn handle_providers_reply(
    ctx: &mut ModuleContext<ModelServiceState>,
    reply: Result<Result<ProviderSnapshot, SystemError>, BusError>,
) {
    let provider_snapshot = match reply {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            ctx.state.config_sync_in_flight = false;
            warn!(error = %err, "ConfigGetProviders returned error");
            fail_pending_sync_waiters(ctx, &err);
            return;
        }
        Err(bus_err) => {
            ctx.state.config_sync_in_flight = false;
            warn!(error = %bus_err, "ConfigGetProviders bus delivery failed");
            fail_pending_sync_waiters(ctx, &SystemError::BusError(bus_err));
            return;
        }
    };

    let Some(rt_handle) = ctx.state.worker.handle().cloned() else {
        ctx.state.config_sync_in_flight = false;
        fail_pending_sync_waiters(
            ctx,
            &SystemError::model_provider("model worker runtime unavailable during config sync"),
        );
        return;
    };

    let prev = ctx.state.snapshot.load_full();
    let module_cfg = ctx.state.config.clone();
    let bus = ctx.bus.clone();
    let mailbox = ctx.mailbox.clone();

    rt_handle.spawn_blocking(move || {
        let built = ProviderRegistrySnapshot::build(provider_snapshot, &module_cfg, Some(&prev));
        match built {
            Ok(snapshot) => {
                let env = Envelope::new(TraceContext::new(), ProviderSnapshotBuilt { snapshot });
                let _ = bus.send_command(&mailbox, env);
            }
            Err(err) => {
                warn!(error = %err, "failed rebuilding provider HTTP pool snapshot; keeping previous");
                let snapshot = (*prev).clone();
                let env = Envelope::new(TraceContext::new(), ProviderSnapshotBuilt { snapshot });
                let _ = bus.send_command(&mailbox, env);
            }
        }
    });
}

fn apply_built_snapshot(
    ctx: &mut ModuleContext<ModelServiceState>,
    snapshot: ProviderRegistrySnapshot,
) {
    ctx.state.config_sync_in_flight = false;
    let rev = snapshot.revision;
    let count = snapshot.providers.len();
    ctx.state.snapshot.store(Arc::new(snapshot));
    ctx.state.metrics.set_snapshot_meta(rev, count);
    crate::search::publish_backends(&ctx.bus, &ctx.mailbox, &ctx.state);
    debug!(
        revision = rev,
        providers = count,
        "activated provider snapshot"
    );

    let pending = std::mem::take(&mut ctx.state.pending_sync_generates);
    ctx.state.metrics.set_pending_sync(0);
    for item in pending {
        if ctx.state.shutting_down {
            item.reply.reply(Err(SystemError::model_provider(
                "model module is shutting down",
            )));
            continue;
        }
        if item.request.cancellation.is_cancelled() {
            item.reply
                .reply(Err(SystemError::model_provider("model request cancelled")));
            continue;
        }
        generate::dispatch_generate(ctx, item.trace, item.request, item.reply);
    }
}

fn fail_pending_sync_waiters(ctx: &mut ModuleContext<ModelServiceState>, err: &SystemError) {
    let pending = std::mem::take(&mut ctx.state.pending_sync_generates);
    ctx.state.metrics.set_pending_sync(0);
    for item in pending {
        item.reply.reply(Err(err.clone()));
    }
}
