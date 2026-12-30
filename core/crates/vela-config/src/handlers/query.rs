//! Snapshot query command handlers for `Config`.

use std::time::Instant;

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::config::{
    ConfigGetContextConfig, ConfigGetHybrid, ConfigGetModels, ConfigGetPolicyRules,
    ConfigGetProfile, ConfigGetProviders, ConfigGetSkillDirs, ConfigListProfiles,
};
use vela_protocol::contracts::mcp::ConfigGetMcpServers;
use vela_protocol::{BusError, ProfileSnapshot, SystemError};

use crate::service::ConfigServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ConfigServiceState>>,
) -> Result<(), BusError> {
    let op_get_profile =
        bus.register_command::<ConfigGetProfile>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigGetProfile>(op_get_profile, |ctx, env, reply| {
        handle_get_profile(&ctx.state, &env.payload, reply);
    });

    let op_get_providers = bus.register_command::<ConfigGetProviders>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigGetProviders>(op_get_providers, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.snapshot.provider_snapshot()));
    });

    let op_list_profiles = bus.register_command::<ConfigListProfiles>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigListProfiles>(op_list_profiles, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.snapshot.list_profile_summaries()));
    });

    let op_configured_models =
        bus.register_command::<ConfigGetModels>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigGetModels>(op_configured_models, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.models()));
    });

    let op_get_policy = bus.register_command::<ConfigGetPolicyRules>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigGetPolicyRules>(op_get_policy, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.snapshot.policy.clone()));
    });

    let op = bus.register_command::<ConfigGetSkillDirs>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigGetSkillDirs>(op, |ctx, _, reply| {
        reply.reply(ctx.state.snapshot.extensions.skill_dirs.clone());
    });

    let op = bus.register_command::<ConfigGetMcpServers>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigGetMcpServers>(op, |ctx, _, reply| {
        let config = &ctx.state.snapshot;
        reply.reply((config.revision, config.extensions.mcp_servers.clone()));
    });

    let op_get_context = bus.register_command::<ConfigGetContextConfig>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<ConfigGetContextConfig>(op_get_context, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.snapshot.context.clone()));
    });

    let op_get_hybrid =
        bus.register_command::<ConfigGetHybrid>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ConfigGetHybrid>(op_get_hybrid, |ctx, _env, reply| {
        reply.reply(Ok(ctx.state.snapshot.hybrid.clone()));
    });

    Ok(())
}

fn handle_get_profile(
    state: &ConfigServiceState,
    cmd: &ConfigGetProfile,
    reply: ReplyHandle<Result<ProfileSnapshot, SystemError>>,
) {
    let started = Instant::now();
    let res = state.snapshot.resolve_profile(cmd.profile_id.as_ref());
    let elapsed_nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    state.metrics.update(|m| {
        m.get_profile_requests = m.get_profile_requests.saturating_add(1);
        m.get_profile_total_nanos = m.get_profile_total_nanos.saturating_add(elapsed_nanos);
    });
    reply.reply(res);
}
