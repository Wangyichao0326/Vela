//! `ConfigUpdated` subscription, `ConfigGetContextConfig` sync, and `ToolList` / `ModelList` refresh.

use tracing::{debug, warn};
use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::config::{
    ConfigGetContextConfig, ConfigSection, ConfigUpdated, ContextConfig,
};
use vela_protocol::contracts::model::{ModelDescriptor, ModelList};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolList, ToolRegistryChanged};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::service::ContextServiceState;

use super::assemble;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) {
    let changed = bus.subscribe_event::<ToolRegistryChanged>(module_id, mailbox.clone());
    table.on_event::<ToolRegistryChanged>(changed, |ctx, _| {
        ctx.state.tools_stale = true;
        ctx.state.metadata_cache.invalidate_tools();
        request_tool_list(ctx);
    });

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
            ctx.state.models_stale = true;
            ctx.state.metadata_cache.invalidate_models();
            request_model_list(ctx);
        }
        if env
            .payload
            .changed_sections
            .contains(&ConfigSection::Context)
        {
            debug!(
                revision = env.payload.revision,
                "context noticed config update"
            );
            request_config_sync(ctx);
        }
    });

    let op_cfg_reply = bus.registry().reply_opcode::<ConfigGetContextConfig>();
    table.on_reply::<ConfigGetContextConfig>(op_cfg_reply, |ctx, env| {
        handle_context_config_reply(ctx, env.payload);
    });

    let op_tool_reply = bus.registry().reply_opcode::<ToolList>();
    table.on_reply::<ToolList>(op_tool_reply, |ctx, env| {
        handle_tool_list_reply(ctx, env.payload);
    });

    let op_model_reply = bus.registry().reply_opcode::<ModelList>();
    table.on_reply::<ModelList>(op_model_reply, |ctx, env| {
        handle_model_list_reply(ctx, env.payload);
    });
}

pub(crate) fn request_metadata_warmup(
    bus: &BusHandle,
    mailbox: &MailboxSender,
    state: &mut ContextServiceState,
) {
    if state.shutting_down {
        return;
    }
    if !state.sync_in_flight.tools {
        let env = Envelope::new(TraceContext::new(), ToolList { filter: None });
        if bus.send_command(mailbox, env).is_ok() {
            state.sync_in_flight.tools = true;
        }
    }
    if !state.sync_in_flight.models {
        let env = Envelope::new(TraceContext::new(), ModelList);
        if bus.send_command(mailbox, env).is_ok() {
            state.sync_in_flight.models = true;
        }
    }
}

pub(super) fn request_config_sync(ctx: &mut ModuleContext<ContextServiceState>) {
    if ctx.state.sync_in_flight.config || ctx.state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ConfigGetContextConfig);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => ctx.state.sync_in_flight.config = true,
        Err(err) => {
            warn!(error = %err, "failed to dispatch ConfigGetContextConfig");
            let waiters = ctx.state.pending.drain_waiting_config_failed();
            fail_waiters(ctx, waiters, &SystemError::BusError(err));
        }
    }
}

pub(super) fn request_tool_list(ctx: &mut ModuleContext<ContextServiceState>) {
    if ctx.state.sync_in_flight.tools || ctx.state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ToolList { filter: None });
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => {
            ctx.state.tools_stale = false;
            ctx.state.sync_in_flight.tools = true;
        }
        Err(err) => {
            warn!(error = %err, "failed to dispatch ToolList");
            let waiters = ctx.state.pending.drain_waiting_tools_failed();
            fail_waiters(ctx, waiters, &SystemError::BusError(err));
        }
    }
}

pub(super) fn request_model_list(ctx: &mut ModuleContext<ContextServiceState>) {
    if ctx.state.sync_in_flight.models || ctx.state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ModelList);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => {
            ctx.state.models_stale = false;
            ctx.state.sync_in_flight.models = true;
        }
        Err(err) => {
            warn!(error = %err, "failed to dispatch ModelList");
            let waiters = ctx.state.pending.drain_waiting_models_failed();
            fail_waiters(ctx, waiters, &SystemError::BusError(err));
        }
    }
}

fn handle_context_config_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    reply: Result<Result<ContextConfig, SystemError>, BusError>,
) {
    ctx.state.sync_in_flight.config = false;
    let cfg = match unwrap_reply(reply) {
        Ok(cfg) => cfg,
        Err(err) => {
            warn!(error = %err, "ConfigGetContextConfig failed");
            let waiters = ctx.state.pending.drain_waiting_config_failed();
            fail_waiters(ctx, waiters, &err);
            return;
        }
    };

    let revision = cfg.revision;
    let root_cap = cfg.max_cached_sessions.max(1);
    ctx.state.history_cache.set_root_capacity(root_cap);
    ctx.state.calibrator.set_root_capacity(root_cap);
    ctx.state.context_config = cfg;
    ctx.state.metrics.set_config_revision(revision);
    ctx.state.sync_cache_metrics();

    let ready_ids = ctx.state.pending.drain_ready_on_config();
    resume_ready_pending(ctx, ready_ids);
}

fn handle_tool_list_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    reply: Result<Result<Vec<ToolDescriptorSummary>, SystemError>, BusError>,
) {
    ctx.state.sync_in_flight.tools = false;
    if ctx.state.tools_stale && !ctx.state.shutting_down {
        request_tool_list(ctx);
        return;
    }
    let tools = match unwrap_reply(reply) {
        Ok(list) => list,
        Err(err) => {
            debug!(error = %err, "ToolList failed");
            let waiters = ctx.state.pending.drain_waiting_tools_failed();
            fail_waiters(ctx, waiters, &err);
            return;
        }
    };

    let (tool_cnt, model_cnt) = ctx.state.metadata_cache.update_tools(tools);
    ctx.state.metrics.set_metadata_counts(tool_cnt, model_cnt);

    let ready_ids = ctx.state.pending.drain_ready_on_tools();
    resume_ready_pending(ctx, ready_ids);
}

fn handle_model_list_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    reply: Result<Result<Vec<ModelDescriptor>, SystemError>, BusError>,
) {
    ctx.state.sync_in_flight.models = false;
    if ctx.state.models_stale && !ctx.state.shutting_down {
        request_model_list(ctx);
        return;
    }
    let models = match unwrap_reply(reply) {
        Ok(list) => list,
        Err(err) => {
            debug!(error = %err, "ModelList failed");
            let waiters = ctx.state.pending.drain_waiting_models_failed();
            fail_waiters(ctx, waiters, &err);
            return;
        }
    };

    let (tool_cnt, model_cnt) = ctx.state.metadata_cache.update_models(models);
    ctx.state.metrics.set_metadata_counts(tool_cnt, model_cnt);

    let ready_ids = ctx.state.pending.drain_ready_on_models();
    resume_ready_pending(ctx, ready_ids);
}

fn unwrap_reply<T>(reply: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match reply {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(err),
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}

fn resume_ready_pending(ctx: &mut ModuleContext<ContextServiceState>, ready_ids: Vec<u64>) {
    for pending_id in ready_ids {
        assemble::submit_ready_pending(ctx, pending_id);
    }
}

fn fail_waiters(
    ctx: &mut ModuleContext<ContextServiceState>,
    waiters: Vec<crate::pending::PendingAssemble>,
    err: &SystemError,
) {
    for item in waiters {
        item.child_token.cancel();
        ctx.state.metrics.record_assemble_failed();
        item.reply.reply(Err(err.clone()));
    }
    ctx.state.sync_cache_metrics();
}
