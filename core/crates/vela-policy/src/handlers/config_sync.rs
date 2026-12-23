//! `ConfigUpdated` subscription, `ConfigGetPolicyRules` reconciliation, and `ToolList` lazy refresh.

use std::sync::Arc;

use tracing::{debug, warn};
use vela_bus::{BusHandle, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::config::{
    ConfigGetPolicyRules, ConfigSection, ConfigUpdated, PolicyStaticConfig,
};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolList, ToolRegistryChanged};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::cache::ToolRiskCache;
use crate::rules::StaticRules;
use crate::service::{PolicyServiceState, ToolSync};

use super::check;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) {
    let changed = bus.subscribe_event::<ToolRegistryChanged>(module_id, mailbox.clone());
    table.on_event::<ToolRegistryChanged>(changed, |ctx, _| {
        super::filesystem::invalidate(ctx);
        ctx.state.tool_sync.invalidate();
        ctx.state.tool_risk_cache = Arc::new(ToolRiskCache::new());
        request_tool_list(ctx);
    });

    let op_updated = bus.subscribe_event::<ConfigUpdated>(module_id, mailbox.clone());
    table.on_event::<ConfigUpdated>(op_updated, |ctx, env| {
        if ctx.state.shutting_down {
            return;
        }
        let sections = &env.payload.changed_sections;
        if sections.contains(&ConfigSection::Profiles) {
            ctx.state.filesystem_profile_revision = ctx
                .state
                .filesystem_profile_revision
                .max(env.payload.revision);
        }
        if sections.contains(&ConfigSection::Profiles) || sections.contains(&ConfigSection::Policy)
        {
            super::filesystem::invalidate(ctx);
        }
        if sections.contains(&ConfigSection::Policy) {
            debug!(
                revision = env.payload.revision,
                "policy noticed config update"
            );
            ctx.state.required_policy_revision =
                ctx.state.required_policy_revision.max(env.payload.revision);
            request_policy_sync(ctx);
        }
    });

    let op_policy_reply = bus.registry().reply_opcode::<ConfigGetPolicyRules>();
    table.on_reply::<ConfigGetPolicyRules>(op_policy_reply, |ctx, env| {
        handle_policy_rules_reply(ctx, env.payload);
    });

    let op_tool_reply = bus.registry().reply_opcode::<ToolList>();
    table.on_reply::<ToolList>(op_tool_reply, |ctx, env| {
        handle_tool_list_reply(ctx, env.payload);
    });
}

pub(crate) fn request_tool_list_warmup(
    bus: &BusHandle,
    mailbox: &MailboxSender,
    state: &mut PolicyServiceState,
) {
    if state.tool_sync != ToolSync::Idle || state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ToolList { filter: None });
    if bus.send_command(mailbox, env).is_ok() {
        state.tool_sync = ToolSync::Loading;
    }
}

pub(super) fn request_policy_sync(ctx: &mut ModuleContext<PolicyServiceState>) {
    if ctx.state.config_sync_in_flight.is_some() || ctx.state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ConfigGetPolicyRules);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => {
            ctx.state.config_sync_in_flight = Some(ctx.state.required_policy_revision);
        }
        Err(err) => {
            warn!(error = %err, "failed to dispatch ConfigGetPolicyRules");
            let ready = ctx
                .state
                .pending_metadata
                .on_config_failed(&SystemError::BusError(err));
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
            for batch in ready {
                check::evaluate_or_defer(
                    ctx,
                    batch.trace,
                    batch.request,
                    batch.reply,
                    batch.tools_refreshed,
                );
            }
        }
    }
}

pub(super) fn request_tool_list(ctx: &mut ModuleContext<PolicyServiceState>) {
    if ctx.state.tool_sync != ToolSync::Idle || ctx.state.shutting_down {
        return;
    }
    let env = Envelope::new(TraceContext::new(), ToolList { filter: None });
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(_) => {
            ctx.state.tool_sync = ToolSync::Loading;
        }
        Err(err) => {
            warn!(error = %err, "failed to dispatch ToolList");
            ctx.state
                .pending_metadata
                .on_tools_failed(&SystemError::BusError(err));
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
        }
    }
}

fn handle_policy_rules_reply(
    ctx: &mut ModuleContext<PolicyServiceState>,
    reply: Result<Result<PolicyStaticConfig, SystemError>, BusError>,
) {
    let requested = ctx.state.config_sync_in_flight.take();
    let policy_cfg = match reply {
        Ok(Ok(cfg)) => cfg,
        Ok(Err(err)) => {
            warn!(error = %err, "ConfigGetPolicyRules returned error");
            let _ = ctx.state.pending_metadata.on_config_failed(&err);
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
            return;
        }
        Err(bus_err) => {
            warn!(error = %bus_err, "ConfigGetPolicyRules bus delivery failed");
            let _ = ctx
                .state
                .pending_metadata
                .on_config_failed(&SystemError::BusError(bus_err));
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
            return;
        }
    };

    let revision = policy_cfg.revision;
    if revision < ctx.state.required_policy_revision || revision < ctx.state.static_rules.revision()
    {
        if requested.is_some_and(|r| r < ctx.state.required_policy_revision) {
            request_policy_sync(ctx);
        } else {
            let err = SystemError::StorageError("policy revision unavailable".into());
            let _ = ctx.state.pending_metadata.on_config_failed(&err);
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
        }
        return;
    }
    if revision != ctx.state.static_rules.revision() {
        super::filesystem::invalidate(ctx);
    }
    ctx.state.static_rules = Arc::new(StaticRules::compile(policy_cfg));
    ctx.state.metrics.set_config_revision(revision);
    ctx.state.metrics.record_config_reload();
    debug!(revision, "activated updated static policy rules");

    let ready = ctx.state.pending_metadata.on_config_synced(revision);
    ctx.state
        .metrics
        .set_pending_metadata_batches(ctx.state.pending_metadata.len());
    for batch in ready {
        check::evaluate_or_defer(
            ctx,
            batch.trace,
            batch.request,
            batch.reply,
            batch.tools_refreshed,
        );
    }
}

fn handle_tool_list_reply(
    ctx: &mut ModuleContext<PolicyServiceState>,
    reply: Result<Result<Vec<ToolDescriptorSummary>, SystemError>, BusError>,
) {
    if ctx.state.tool_sync.needs_retry() && !ctx.state.shutting_down {
        request_tool_list(ctx);
        return;
    }
    let descriptors = match reply {
        Ok(Ok(list)) => list,
        Ok(Err(err)) => {
            debug!(error = %err, "ToolList returned error");
            ctx.state.pending_metadata.on_tools_failed(&err);
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
            return;
        }
        Err(bus_err) => {
            debug!(error = %bus_err, "ToolList bus delivery failed");
            ctx.state
                .pending_metadata
                .on_tools_failed(&SystemError::BusError(bus_err));
            ctx.state
                .metrics
                .set_pending_metadata_batches(ctx.state.pending_metadata.len());
            return;
        }
    };

    let mut next_cache = ToolRiskCache::new();
    next_cache.replace_from_descriptors(&descriptors);
    ctx.state.metrics.set_cached_tool_count(next_cache.len());
    ctx.state.tool_risk_cache = Arc::new(next_cache);

    let ready = ctx.state.pending_metadata.on_tools_refreshed();
    ctx.state
        .metrics
        .set_pending_metadata_batches(ctx.state.pending_metadata.len());
    for batch in ready {
        check::evaluate_or_defer(
            ctx,
            batch.trace,
            batch.request,
            batch.reply,
            batch.tools_refreshed,
        );
    }
}
