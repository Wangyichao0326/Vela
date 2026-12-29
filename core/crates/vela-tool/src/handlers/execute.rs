//! `ToolExecute` entry validation and Mode A/B dispatch routing handler.

use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::tool::ToolExecute;
use vela_protocol::{
    BusError, Envelope, JsonValue, ModelFacingError, SystemError, ToolCallId, ToolFilter,
    ToolOutcome, ToolResult, TraceContext,
};

use crate::dispatch::{BusEndpoints, StartedNotice, publish_started};
use crate::registry::ToolBackend;
use crate::service::ToolServiceState;

use super::{mode_a, mode_b};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<ToolServiceState>>,
) -> Result<(), BusError> {
    use vela_protocol::contracts::skill::ReadSkillPage;
    let op =
        bus.register_command::<ReadSkillPage>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ReadSkillPage>(op, |ctx, env, reply| {
        let Some(worker) = ctx
            .state
            .worker
            .handle()
            .filter(|_| !ctx.state.shutting_down)
        else {
            reply.reply(Err(SystemError::SkillActivation(
                "tool worker unavailable".into(),
            )));
            return;
        };
        let limits = ctx.state.config.limits;
        worker.spawn_blocking(move || {
            reply.reply(crate::builtin::skill_read::read(&env.payload, limits));
        });
    });
    let op_exec =
        bus.register_command::<ToolExecute>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ToolExecute>(op_exec, |ctx, env, reply| {
        handle_execute(&mut ctx.state, &ctx.bus, &ctx.mailbox, env, reply);
    });
    Ok(())
}

pub(crate) struct DispatchMeta {
    pub(crate) trace: TraceContext,
    pub(crate) call_id: ToolCallId,
    pub(crate) tool_name: String,
    pub(crate) args: JsonValue,
    pub(crate) allowlist: ToolFilter,
    pub(crate) caller_model_id: Option<String>,
    pub(crate) cancellation: CancellationToken,
    pub(crate) timeout_ms: u64,
}

fn handle_execute(
    state: &mut ToolServiceState,
    bus: &BusHandle,
    mailbox: &MailboxSender,
    env: Envelope<ToolExecute>,
    reply: ReplyHandle<Result<ToolResult, SystemError>>,
) {
    let trace = env.meta.trace;
    let cmd = env.payload;
    let call_id = cmd.tool_call.id.clone();
    let tool_name = cmd.tool_call.name.clone();

    if state.shutting_down {
        let err = ModelFacingError::tool_cancelled("tool module is shutting down");
        reply.reply(Ok(ToolResult::from_error(call_id, tool_name, err)));
        return;
    }

    let (entry, args) = match state
        .registry
        .validate_execution(&cmd.tool_call, &cmd.tool_allowlist)
    {
        Ok(valid) => valid,
        Err(err) => {
            let outcome = ToolOutcome::from(err).for_tool(&tool_name);
            state.metrics.record_outcome(&tool_name, &outcome, 0);
            reply.reply(Ok(ToolResult {
                tool_call_id: call_id,
                tool_name,
                outcome,
            }));
            return;
        }
    };

    if !extension_matches(entry, cmd.expected_extension.as_deref()) {
        let err = ModelFacingError::tool_not_found(
            "extension changed during approval, discover it again",
        );
        reply.reply(Ok(ToolResult::from_error(call_id, tool_name, err)));
        return;
    }

    let timeout_ms = state
        .registry
        .effective_timeout_ms(entry, cmd.timeout_override_ms);
    let risk_level = entry.summary.risk_level;
    let backend = entry.backend.clone();

    publish_started(
        bus,
        &StartedNotice {
            trace: &trace,
            call_id: &call_id,
            tool_name: &tool_name,
            risk_level,
            args: &args,
        },
    );

    let meta = DispatchMeta {
        trace,
        call_id,
        tool_name,
        args,
        allowlist: cmd.tool_allowlist,
        caller_model_id: cmd.caller_model_id,
        cancellation: cmd.cancellation,
        timeout_ms,
    };

    let endpoints = BusEndpoints { bus, mailbox };
    dispatch_backend(state, &endpoints, meta, backend, reply);
}

/// An approved extension must still resolve to the same registered definition.
fn extension_matches(
    entry: &crate::registry::RegisteredTool,
    expected: Option<&vela_protocol::contracts::tool::ToolDescriptorSummary>,
) -> bool {
    expected.is_none_or(|expected| {
        entry.summary.exposure == vela_protocol::ToolExposure::Extension
            && *expected == entry.summary
    })
}

fn dispatch_backend(
    state: &mut ToolServiceState,
    endpoints: &BusEndpoints<'_>,
    meta: DispatchMeta,
    backend: ToolBackend,
    reply: ReplyHandle<Result<ToolResult, SystemError>>,
) {
    match backend {
        ToolBackend::ModeA(handler) => mode_a::start(state, endpoints, meta, handler, reply),
        ToolBackend::WebSearch {
            model,
            target_opcode,
        } => {
            // Supply the trusted route only after public argument validation and event emission.
            let mut meta = meta;
            let Some(selected) = model
                .or_else(|| meta.caller_model_id.take())
                .filter(|m| !m.trim().is_empty())
            else {
                let err = ModelFacingError::tool_exec_failed(
                    "web search requires a configured model or active session model",
                    false,
                );
                reply.reply(Ok(ToolResult::from_error(
                    meta.call_id,
                    meta.tool_name,
                    err,
                )));
                return;
            };
            meta.args["model"] = selected.into();
            mode_b::start(state, endpoints, meta, target_opcode, reply);
        }
        ToolBackend::ModeB { target_opcode, .. } => {
            mode_b::start(state, endpoints, meta, target_opcode, reply);
        }
        ToolBackend::NonDirect => {
            let err = ModelFacingError::tool_not_found(format!(
                "tool `{}` cannot be executed via ToolExecute",
                meta.tool_name
            ));
            reply.reply(Ok(ToolResult::from_error(
                meta.call_id,
                meta.tool_name,
                err,
            )));
        }
    }
}
