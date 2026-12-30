//! Atomic hot-reload command and completion handlers for `Config`.

use std::sync::Arc;
use std::time::SystemTime;

use tracing::{debug, info, warn};
use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::config::{
    ConfigEditModels, ConfigReload, ConfigReloadError, ConfigReloadReply, ConfigSection,
    ConfigSetPolicyMode, ConfigUpdated, ConfiguredModels,
};
use vela_protocol::{BusError, Envelope, TraceContext};

use crate::pipeline::reload_err;
use crate::service::{ConfigServiceState, EditWaiter, PolicyModeWaiter, ReloadLifecycle};
use crate::state::ConfigState;
use crate::worker::{ApplyReloadResult, ConfigOperation};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) -> Result<(), BusError> {
    let op_reload =
        bus.register_command::<ConfigReload>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigReload>(op_reload, |ctx, _env, reply| {
        handle_reload(&mut ctx.state, reply);
    });
    let op_edit =
        bus.register_command::<ConfigEditModels>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigEditModels>(op_edit, |ctx, env, reply| {
        handle_edit(&mut ctx.state, env.payload, reply);
    });
    let op_policy = bus.register_command::<ConfigSetPolicyMode>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigSetPolicyMode>(op_policy, |ctx, env, reply| {
        if ctx.state.shutting_down {
            reply.reply(Err(reload_err("config", "config module is shutting down")));
        } else if matches!(ctx.state.reload, ReloadLifecycle::Idle) {
            start_policy_edit(&mut ctx.state, env.payload.policy_mode, reply);
        } else {
            ctx.state
                .queued_policy_modes
                .push_back((env.payload.policy_mode, reply));
        }
    });

    let op_apply =
        bus.register_command::<ApplyReloadResult>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ApplyReloadResult>(op_apply, |ctx, env, reply| {
        let should_stop = handle_apply_reload(&mut ctx.state, &ctx.bus, env.payload);
        reply.reply(());
        if should_stop {
            ctx.request_stop();
        }
    });

    let op_apply_reply = bus.registry().reply_opcode::<ApplyReloadResult>();
    table.on_reply::<ApplyReloadResult>(op_apply_reply, |_ctx, _env| {});

    Ok(())
}

fn handle_edit(
    state: &mut ConfigServiceState,
    command: ConfigEditModels,
    reply: ReplyHandle<Result<ConfiguredModels, ConfigReloadError>>,
) {
    if state.shutting_down || !matches!(state.reload, ReloadLifecycle::Idle) {
        reply.reply(Err(reload_err(
            "config",
            "another configuration operation is in progress",
        )));
        return;
    }
    // A policy save can finish before the picker receives its next full snapshot.
    if !(state.model_revision..=state.snapshot.revision).contains(&command.revision) {
        reply.reply(Err(reload_err(
            "config",
            "model configuration changed; review it and retry",
        )));
        return;
    }
    let operation = ConfigOperation::EditModels(command.edit, Arc::clone(&state.presets));
    if let Err(reason) = state.worker.trigger(operation) {
        reply.reply(Err(reload_err("config", reason)));
        return;
    }
    state.reload = ReloadLifecycle::InFlight {
        active_waiters: Vec::new(),
        edit_waiter: Some(EditWaiter::Models(reply)),
        queued_waiters: Vec::new(),
        rerun_requested: false,
    };
}

fn start_policy_edit(
    state: &mut ConfigServiceState,
    mode: vela_protocol::PolicyMode,
    reply: PolicyModeWaiter,
) {
    if let Err(reason) = state.worker.trigger(ConfigOperation::SetPolicyMode(mode)) {
        reply.reply(Err(reload_err("core.policy_mode", reason)));
        return;
    }
    state.reload = ReloadLifecycle::InFlight {
        active_waiters: Vec::new(),
        edit_waiter: Some(EditWaiter::PolicyMode(reply)),
        queued_waiters: Vec::new(),
        rerun_requested: false,
    };
}

fn handle_reload(
    state: &mut ConfigServiceState,
    reply: ReplyHandle<Result<ConfigReloadReply, ConfigReloadError>>,
) {
    if state.shutting_down {
        reply.reply(Err(reload_err("config", "config module is shutting down")));
        return;
    }

    match &mut state.reload {
        ReloadLifecycle::Idle => {
            if let Err(reason) = state.worker.trigger(ConfigOperation::Reload) {
                reply.reply(Err(reload_err("config", reason)));
                return;
            }
            state.reload = ReloadLifecycle::InFlight {
                active_waiters: vec![reply],
                edit_waiter: None,
                queued_waiters: Vec::new(),
                rerun_requested: false,
            };
        }
        ReloadLifecycle::InFlight {
            queued_waiters,
            rerun_requested,
            ..
        } => {
            queued_waiters.push(reply);
            *rerun_requested = true;
        }
    }
}

fn handle_apply_reload(
    state: &mut ConfigServiceState,
    bus: &BusHandle,
    outcome: ApplyReloadResult,
) -> bool {
    let ReloadLifecycle::InFlight {
        active_waiters,
        edit_waiter,
        queued_waiters,
        rerun_requested,
    } = std::mem::take(&mut state.reload)
    else {
        return false;
    };

    let reply_payload = apply_reload_outcome(state, bus, outcome.result);
    if let Some(data) = outcome.presets {
        state.install_presets(data, false);
    }
    for waiter in active_waiters {
        waiter.reply(reply_payload.clone());
    }
    match edit_waiter {
        Some(EditWaiter::Models(waiter)) => {
            waiter.reply(reply_payload.map(|_| state.models()));
        }
        Some(EditWaiter::PolicyMode(waiter)) => {
            waiter.reply(reply_payload.map(|_| state.snapshot.global_policy_mode()));
        }
        None => {}
    }

    if state.shutting_down {
        for waiter in queued_waiters {
            waiter.reply(Err(reload_err("config", "config module is shutting down")));
        }
    } else if rerun_requested {
        start_queued_reload(state, queued_waiters);
    }

    while matches!(state.reload, ReloadLifecycle::Idle)
        && let Some((mode, waiter)) = state.queued_policy_modes.pop_front()
    {
        start_policy_edit(state, mode, waiter);
    }
    if state.shutting_down && matches!(state.reload, ReloadLifecycle::Idle) {
        state.worker.stop_accepting();
        return true;
    }
    false
}

pub(super) fn apply_reload_outcome(
    state: &mut ConfigServiceState,
    bus: &BusHandle,
    result: Result<ConfigState, ConfigReloadError>,
) -> Result<ConfigReloadReply, ConfigReloadError> {
    let mut candidate = match result {
        Ok(candidate) => candidate,
        Err(err) => {
            state.metrics.update(|m| {
                m.reload_failure_count = m.reload_failure_count.saturating_add(1);
            });
            warn!(
                location = %err.location,
                message = %err.message,
                "config reload rejected; keeping active snapshot"
            );
            return Err(err);
        }
    };

    let changed = state.snapshot.diff_sections(&candidate);
    if !state.snapshot.has_effective_changes(&candidate) {
        if state.snapshot.model_settings != candidate.model_settings {
            candidate.set_revision(state.snapshot.revision);
            state.snapshot = Arc::new(candidate);
        }
        state.metrics.update(|m| {
            m.reload_success_count = m.reload_success_count.saturating_add(1);
        });
        debug!(
            revision = state.snapshot.revision,
            "config reload produced no changes"
        );
        return Ok(ConfigReloadReply {
            revision: state.snapshot.revision,
            changed_sections: Vec::new(),
        });
    }

    let next_rev = state.snapshot.revision.saturating_add(1);
    if affects_model_revision(&changed, &state.snapshot, &candidate) {
        state.model_revision = next_rev;
    }
    let policy_mode_changed = state.snapshot.core.policy_mode != candidate.core.policy_mode;
    candidate.set_revision(next_rev);
    let profile_count = candidate.profiles.len();
    let provider_count = candidate.providers.len();
    state.snapshot = Arc::new(candidate);

    state.metrics.update(|m| {
        m.revision = next_rev;
        m.profile_count = profile_count;
        m.provider_count = provider_count;
        m.reload_success_count = m.reload_success_count.saturating_add(1);
        m.last_reload_at = Some(SystemTime::now());
        for section in &changed {
            let count = m.section_broadcast_counts.entry(*section).or_insert(0);
            *count = count.saturating_add(1);
        }
    });

    info!(
        revision = next_rev,
        ?changed,
        "config reloaded and activated"
    );
    if !changed.is_empty() {
        let evt = Envelope::new(
            TraceContext::new(),
            ConfigUpdated {
                revision: next_rev,
                changed_sections: changed.clone(),
            },
        );
        bus.publish_event(&evt);
    }
    if policy_mode_changed {
        bus.publish_event(&Envelope::new(
            TraceContext::new(),
            state.snapshot.global_policy_mode(),
        ));
    }

    Ok(ConfigReloadReply {
        revision: next_rev,
        changed_sections: changed,
    })
}

fn affects_model_revision(
    changed: &[ConfigSection],
    prev: &ConfigState,
    next: &ConfigState,
) -> bool {
    changed.iter().any(|section| {
        matches!(
            section,
            ConfigSection::Providers | ConfigSection::Profiles | ConfigSection::Hybrid
        )
    }) || prev.core.default_profile != next.core.default_profile
}

fn start_queued_reload(
    state: &mut ConfigServiceState,
    queued_waiters: Vec<ReplyHandle<Result<ConfigReloadReply, ConfigReloadError>>>,
) {
    if state.worker.trigger(ConfigOperation::Reload).is_ok() {
        state.reload = ReloadLifecycle::InFlight {
            active_waiters: queued_waiters,
            edit_waiter: None,
            queued_waiters: Vec::new(),
            rerun_requested: false,
        };
    } else {
        for waiter in queued_waiters {
            waiter.reply(Err(reload_err("config", "reload worker is unavailable")));
        }
    }
}
