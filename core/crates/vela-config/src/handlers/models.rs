//! Coalesce network refreshes and activate validated catalog and runtime changes together.
use crate::{
    service::ConfigServiceState,
    worker::{ApplyPresetResult, ConfigOperation, PresetData},
};
use std::sync::Arc;
use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;
use vela_protocol::contracts::config::{ConfigRefreshPresets, PresetError};

pub(super) fn register(
    bus: &BusHandle,
    id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) -> Result<(), BusError> {
    let op =
        bus.register_command::<ConfigRefreshPresets>(id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigRefreshPresets>(op, |ctx, _, reply| {
        let state = &mut ctx.state;
        if state.shutting_down || state.refresh_waiters.len() >= 32 {
            reply.reply(Err(PresetError("config is busy or shutting down".into())));
            return;
        }
        if !state.sync_status.refreshing {
            if let Err(error) = state.worker.trigger(ConfigOperation::Refresh) {
                reply.reply(Err(PresetError(error.into())));
                return;
            }
            state.sync_status.refreshing = true;
            state.notify_presets();
        }
        state.refresh_waiters.push(reply);
    });
    table.on_reply::<ConfigRefreshPresets>(
        bus.registry().reply_opcode::<ConfigRefreshPresets>(),
        |_, _| {},
    );
    let op = bus.register_command::<ApplyPresetResult>(id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ApplyPresetResult>(op, |ctx, env, reply| {
        let state = &mut ctx.state;

        let result = match env.payload.0 {
            Ok((data, candidate)) => {
                if state.snapshot.has_effective_changes(&candidate) {
                    let _ = super::reload::apply_reload_outcome(state, &ctx.bus, Ok(candidate));
                } else {
                    Arc::make_mut(&mut state.snapshot).catalog = candidate.catalog;
                }
                state.install_presets(data, true);
                match &state.sync_status.last_error {
                    Some(error) => Err(error.clone()),
                    None => Ok(state.sync_status.clone()),
                }
            }
            Err(error) => {
                state.sync_status.refreshing = false;
                state.sync_status.last_error = Some(error.clone());
                state.notify_presets();
                Err(error)
            }
        };
        for waiter in state.refresh_waiters.drain(..) {
            waiter.reply(result.clone());
        }
        reply.reply(());
    });
    table.on_reply::<ApplyPresetResult>(
        bus.registry().reply_opcode::<ApplyPresetResult>(),
        |_, _| {},
    );
    Ok(())
}

impl ConfigServiceState {
    pub(crate) fn install_presets(&mut self, mut data: PresetData, completed: bool) {
        let status = &mut self.sync_status;
        let previous = status.clone();
        if completed {
            status.refreshing = false;
        }
        status.auto_update = data.auto_update;
        status.checked_at = data.checked_at;
        status.last_error = data.error;
        let changed = self.presets.revision == 0
            || self.presets.providers != data.templates.providers
            || self.presets.metadata != data.templates.metadata;
        if changed {
            data.templates.revision = self.presets.revision.saturating_add(1);
            self.presets = Arc::new(data.templates);
            status.providers = self.presets.providers.len();
            status.models = self.presets.providers.iter().map(|p| p.models.len()).sum();
            status.deprecated = self
                .presets
                .metadata
                .values()
                .flat_map(|m| m.values())
                .filter(|m| m.deprecated)
                .count();
        }
        if changed || *status != previous {
            self.notify_presets();
        }
    }

    fn notify_presets(&mut self) {
        self.sync_status.revision = self.sync_status.revision.saturating_add(1);
        self.preset_changes.send_replace(());
    }
}
