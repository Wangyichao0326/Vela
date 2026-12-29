//! Only an approved plan reaches the private execution route.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::BusError;
use vela_protocol::contracts::filesystem::{AdmitFilesystem, CompileFilesystem, stale_filesystem};

use crate::builtin::filesystem;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::dispatch::{BusEndpoints, StartedNotice, publish_started};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use vela_protocol::contracts::filesystem::ExecuteFilesystem;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use vela_protocol::{JsonValue, ToolResult, ToolRiskLevel};

use crate::service::ToolServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    register_execution(bus, module_id, mailbox, table)?;
    let op = bus.register_command::<CompileFilesystem>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<CompileFilesystem>(op, |ctx, env, reply| {
        let request = env.payload;
        if ctx.state.shutting_down
            || request.scope.working_directory != ctx.state.config.working_directory
        {
            reply.reply(Ok(Err(stale_filesystem())));
            return;
        }
        if let Some(worker) = ctx.state.worker.handle() {
            worker.spawn(async move {
                reply.reply(Ok(filesystem::compile_filesystem(&env.meta.trace, request)));
            });
        } else {
            reply.reply(Ok(Err(stale_filesystem())));
        }
    });

    let op =
        bus.register_command::<AdmitFilesystem>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<AdmitFilesystem>(op, |ctx, env, reply| {
        let AdmitFilesystem {
            plan,
            permit,
            scope,
        } = env.payload;
        if ctx.state.shutting_down || scope.working_directory != ctx.state.config.working_directory
        {
            reply.reply(Ok(Err(stale_filesystem())));
            return;
        }
        reply.reply(Ok(permit.consume(&plan, &env.meta.trace, &scope)));
    });
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn register_execution(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    let op = bus.register_command::<ExecuteFilesystem>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    let slots = Arc::new(tokio::sync::Semaphore::new(2));
    table.on_command::<ExecuteFilesystem>(op, move |ctx, env, reply| {
        let AdmitFilesystem {
            plan,
            permit,
            scope,
        } = env.payload.0;
        let trace = env.meta.trace;
        let state = &mut ctx.state;
        let call_id = plan.call_id().clone();
        let name = plan.name().to_owned();
        if state.shutting_down || scope.working_directory != state.config.working_directory {
            reply.reply(Ok(ToolResult::from_error(
                call_id,
                name,
                stale_filesystem(),
            )));
            return;
        }
        let lease = match permit.into_execution(&plan, &trace, &scope) {
            Ok(lease) => lease,
            Err(error) => {
                reply.reply(Ok(ToolResult::from_error(call_id, name, error)));
                return;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            reply.reply(Ok(ToolResult::from_error(
                call_id,
                name,
                vela_protocol::ModelFacingError::tool_exec_failed(
                    "filesystem_busy: retry later",
                    true,
                ),
            )));
            return;
        };
        announce(&ctx.bus, &trace, &call_id, &name);
        let meta = super::execute::DispatchMeta {
            trace,
            call_id,
            tool_name: name,
            args: JsonValue::Null,
            allowlist: scope.filter,
            caller_model_id: None,
            cancellation: plan.cancellation().clone(),
            timeout_ms: state
                .config
                .default_timeout_ms
                .min(state.config.max_timeout_ms)
                .min(30_000),
        };
        let endpoints = BusEndpoints {
            bus: &ctx.bus,
            mailbox: &ctx.mailbox,
        };
        super::mode_a::start(
            state,
            &endpoints,
            meta,
            Arc::new(filesystem::PlanHandler {
                lease: Arc::new(lease),
                page: env.payload.1,
                _slot: slot,
            }),
            reply,
        );
    });
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn announce(
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    call_id: &vela_protocol::ToolCallId,
    name: &str,
) {
    publish_started(
        bus,
        &StartedNotice {
            trace,
            call_id,
            tool_name: name,
            args: &JsonValue::Null,
            risk_level: if name == "edit" {
                ToolRiskLevel::Mutating
            } else {
                ToolRiskLevel::ReadOnly
            },
        },
    );
}
