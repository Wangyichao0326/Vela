//! Shared run-scoped preflight for probes and serialized model filesystem slots.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::filesystem::{
    AdmitFilesystem, AuthorizeFilesystem, CompileFilesystem, ExecuteFilesystem, FilesystemPermit,
    FilesystemReply, FilesystemScope, PreflightFilesystem, stale_filesystem,
};
use vela_protocol::{
    BusError, Command, Envelope, MessageId, ModelFacingError, RunId, SystemError, ToolCall,
    ToolResult, TraceContext,
};

use crate::run::{
    RunState,
    pages::{Source, Stored},
    phase::StepPhase,
};
use crate::service::{FilesystemTarget, OrchestratorServiceState, PendingFilesystem};
use std::sync::{Arc, OnceLock};
use vela_protocol::contracts::filesystem::{FilesystemPage, FilesystemPlan};

type Context = ModuleContext<OrchestratorServiceState>;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<Context>,
) -> Result<(), BusError> {
    let op = bus.register_command::<PreflightFilesystem>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<PreflightFilesystem>(op, |ctx, env, reply| {
        if !matches!(env.payload.0.name.as_str(), "files" | "edit") {
            reply.reply(Ok(Err(stale_filesystem())));
            return;
        }
        begin(
            ctx,
            env.meta.trace,
            env.payload.0,
            FilesystemTarget::Probe(reply),
            None,
        );
    });
    table.on_reply::<ExecuteFilesystem>(
        bus.registry().reply_opcode::<ExecuteFilesystem>(),
        |ctx, env| {
            let Some(pending) = env
                .meta
                .correlation_id
                .and_then(|id| ctx.state.filesystems.remove(&id))
            else {
                return;
            };
            complete(ctx, pending, env.payload.unwrap_or_else(|e| Err(e.into())));
        },
    );
    on_result::<CompileFilesystem, _>(bus, table, |ctx, mut pending, plan| {
        pending.plan = Some(plan.clone());
        dispatch(ctx, pending, AuthorizeFilesystem(plan));
    });
    on_result::<AuthorizeFilesystem, _>(bus, table, |ctx, mut pending, permit| {
        let Some(run) = current_run(&ctx.state, &pending.trace) else {
            fail(ctx, pending, Ok(stale_filesystem()));
            return;
        };
        let Some(plan) = pending.plan.take() else {
            fail(ctx, pending, Ok(stale_filesystem()));
            return;
        };
        if plan.workspace_add().is_some() {
            let has_parent = run.parent_run_id.is_some();
            authorize_workspace_add(ctx, pending, &plan, permit, has_parent);
            return;
        }
        pending.revoked = Some(permit.revocation());
        if pending.source.is_none() {
            pending.source = Some(Source::new(plan.clone(), permit.revocation()));
        }
        let admission = AdmitFilesystem {
            plan,
            permit,
            scope: scope(run),
        };
        match pending.target {
            FilesystemTarget::Probe(_) => dispatch(ctx, pending, admission),
            FilesystemTarget::Model(..) => {
                let page = pending.page.clone();
                dispatch(ctx, pending, ExecuteFilesystem(admission, page));
            }
        }
    });
    on_result::<AdmitFilesystem, _>(bus, table, |_, pending, revision| {
        if let FilesystemTarget::Probe(reply) = pending.target {
            reply.reply(Ok(Ok(revision)));
        }
    });
    Ok(())
}

fn authorize_workspace_add(
    ctx: &mut Context,
    pending: PendingFilesystem,
    plan: &FilesystemPlan,
    permit: FilesystemPermit,
    has_parent: bool,
) {
    if has_parent {
        fail(
            ctx,
            pending,
            Ok(ModelFacingError::policy_denied(
                "sub-sessions cannot add workspace roots",
            )),
        );
        return;
    }
    let Some(run) = current_run(&ctx.state, &pending.trace) else {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    };
    let run_scope = scope(run);
    add_workspace_root(ctx, pending, plan, &run_scope, permit);
}

fn add_workspace_root(
    ctx: &mut Context,
    pending: PendingFilesystem,
    plan: &FilesystemPlan,
    scope: &FilesystemScope,
    permit: FilesystemPermit,
) {
    let Some((id, path, description)) = plan.workspace_add() else {
        return;
    };
    if let FilesystemTarget::Probe(reply) = pending.target {
        reply.reply(Ok(permit.consume(plan, &pending.trace, scope)));
        return;
    }
    if let Err(err) = permit.consume(plan, &pending.trace, scope) {
        fail(ctx, pending, Ok(err));
        return;
    }
    let requested = std::path::Path::new(path);
    let canonical = match std::fs::canonicalize(if requested.is_absolute() {
        requested.to_owned()
    } else {
        scope.working_directory.join(requested)
    }) {
        Ok(path) if path.is_dir() => path,
        _ => {
            fail(
                ctx,
                pending,
                Ok(vela_protocol::ModelFacingError::tool_exec_failed(
                    "workspace_add_failed: path is not an existing directory",
                    true,
                )),
            );
            return;
        }
    };
    let root = vela_protocol::contracts::filesystem::WorkspaceRoot {
        id: id.to_owned(),
        path: canonical,
        description: description.map(str::to_owned),
    };
    let Some(run_id) = pending.trace.run_id.clone() else {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    };
    let root_id = root.id.clone();
    let Some(run_mut) = ctx.state.runs.get_mut(&run_id) else {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    };
    match run_mut.workspace_roots.with_added(root) {
        Ok(roots) => run_mut.workspace_roots = roots,
        Err(reason) => {
            fail(
                ctx,
                pending,
                Ok(vela_protocol::ModelFacingError::invalid_tool_args(reason)),
            );
            return;
        }
    }
    if let FilesystemTarget::Model(id, name) = pending.target {
        super::tool_exec::finish_tool(
            ctx,
            &run_id,
            Ok(ToolResult {
                tool_call_id: id,
                tool_name: name,
                outcome: vela_protocol::ToolOutcome::Success {
                    report: Some(std::sync::Arc::new(
                        vela_protocol::FilesystemReport::WorkspaceAdded,
                    )),
                    content: format!(
                        "workspace root `{root_id}` added. It is available from the next tool call."
                    ),
                    metadata: None,
                },
            }),
        );
    }
}

fn complete(
    ctx: &mut Context,
    mut pending: PendingFilesystem,
    mut result: Result<ToolResult, SystemError>,
) {
    // A dispatched write may already have committed. Never substitute a stale-read error.
    if writing(&pending) {
        if let Some(id) = pending.trace.run_id {
            super::tool_exec::finish_tool(ctx, &id, result);
        }
        return;
    }
    if pending
        .revoked
        .as_ref()
        .is_none_or(vela_protocol::CancellationToken::is_cancelled)
        || pending.source.as_ref().is_none_or(|s| !s.valid())
        || pending.cancellation.is_cancelled()
        || current_run(&ctx.state, &pending.trace).is_none()
    {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    }
    let Some(id) = pending.trace.run_id else {
        return;
    };
    if let Ok(ToolResult {
        outcome: vela_protocol::ToolOutcome::Success { content, .. },
        ..
    }) = &mut result
        && let Some(snapshot) = pending.page.remainder.get()
        && let Some(source) = pending.source.take()
        && let Some(run) = ctx.state.runs.get_mut(&id)
    {
        run.pages.attach(source, snapshot.clone(), content);
    }
    super::tool_exec::finish_tool(ctx, &id, result);
}

pub(super) fn capture_shell(run: &mut RunState, outcome: &mut Result<ToolResult, SystemError>) {
    let StepPhase::ExecutingTools(exec) = &run.phase else {
        return;
    };
    let Some(call) = exec
        .in_flight_normal
        .and_then(|i| exec.assistant_msg.tool_calls.get(i))
    else {
        return;
    };
    let limit = exec.in_flight_limit;
    let Ok(result) = outcome else { return };
    if limit == usize::MAX
        || call.name != "shell"
        || call.id != result.tool_call_id
        || !run
            .profile
            .tool_allowlist
            .with_baseline_tools()
            .allows("shell")
        || crate::run::pages::body(&mut result.outcome).len() <= limit
    {
        return;
    }
    let vela_protocol::ToolArguments::Valid(args) = &call.arguments else {
        return;
    };
    if !matches!(
        result.outcome,
        vela_protocol::ToolOutcome::Success { .. }
            | vela_protocol::ToolOutcome::Error {
                code: vela_protocol::ModelErrorCode::ToolExecFailed
                    | vela_protocol::ModelErrorCode::ToolTimedOut,
                ..
            }
    ) || args["command"].as_str().is_none_or(|s| s.len() > 65536)
        || args.as_object().is_none_or(|obj| {
            obj.iter().any(|(key, value)| match key.as_str() {
                "command" => false,
                "working_dir" => !value.is_null() && value.as_str().is_none_or(|s| s.len() > 4096),
                "allow_nonzero" => !value.is_null() && !value.is_boolean(),
                "timeout_ms" | "max_output_bytes" | "head_lines" | "tail_lines" => {
                    !value.is_null() && !value.is_u64()
                }
                _ => true,
            })
        })
    {
        return;
    }
    let plan = FilesystemPlan::captured_shell(
        run.trace_step(),
        CompileFilesystem {
            call: call.clone(),
            scope: scope(run),
            cancellation: run.cancellation.child_token(),
        },
    );
    run.pages.shell(plan, &mut result.outcome, limit);
}

pub(super) fn execute(
    ctx: &mut Context,
    trace: TraceContext,
    call: ToolCall,
    resume: Option<Stored>,
) {
    let target = FilesystemTarget::Model(call.id.clone(), call.name.clone());
    begin(ctx, trace, call, target, resume);
}

fn begin(
    ctx: &mut Context,
    trace: TraceContext,
    call: ToolCall,
    target: FilesystemTarget,
    resume: Option<Stored>,
) {
    let run = current_run(&ctx.state, &trace);
    let limit = run.map_or(0, |r| match &r.phase {
        StepPhase::ExecutingTools(exec) => exec.in_flight_limit,
        _ => 0,
    });
    let mut pending = PendingFilesystem {
        source: None,
        page: Arc::new(FilesystemPage {
            version_salt: run.map_or([0; 16], |r| r.pages.version_salt()),
            limit,
            remainder: OnceLock::new(),
        }),
        cancellation: run.map_or_else(vela_protocol::CancellationToken::new, |r| {
            r.cancellation.child_token()
        }),
        trace,
        target,
        plan: None,
        revoked: None,
    };
    let Some(run) = run else {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    };
    if ctx
        .state
        .filesystems
        .values()
        .any(|p| p.trace.run_id == pending.trace.run_id)
    {
        fail(ctx, pending, Ok(stale_filesystem()));
        return;
    }
    let cmd = CompileFilesystem {
        call,
        scope: scope(run),
        cancellation: pending.cancellation.clone(),
    };
    if let Some(stored) = resume {
        match stored
            .source
            .plan
            .resume(pending.trace.clone(), cmd, stored.snapshot)
        {
            Ok(plan) => {
                pending.source = Some(stored.source);
                pending.plan = Some(plan.clone());
                dispatch(ctx, pending, AuthorizeFilesystem(plan));
            }
            Err(err) => fail(ctx, pending, Ok(err)),
        }
    } else {
        dispatch(ctx, pending, cmd);
    }
}

fn fail(
    ctx: &mut Context,
    pending: PendingFilesystem,
    error: Result<ModelFacingError, SystemError>,
) {
    match pending.target {
        FilesystemTarget::Probe(reply) => reply.reply(error.map(Err)),
        FilesystemTarget::Model(id, name) => {
            if let Some(run) = pending.trace.run_id {
                let result = error.map(|err| ToolResult::from_error(id, name, err));
                super::tool_exec::finish_tool(ctx, &run, result);
            }
        }
    }
}

fn scope(run: &RunState) -> FilesystemScope {
    FilesystemScope {
        working_directory: run.working_directory.clone(),
        workspace_roots: run.workspace_roots.clone(),
        mode: run.policy_mode,
        filter: run.profile.tool_allowlist.with_baseline_tools(),
        expected_revision: run.profile.config_revision,
    }
}

fn current_run<'a>(
    state: &'a OrchestratorServiceState,
    trace: &TraceContext,
) -> Option<&'a RunState> {
    let run = state.runs.get(trace.run_id.as_ref()?)?;
    (!state.shutting_down && !run.is_settling() && run.trace_step() == *trace).then_some(run)
}

fn dispatch<C: Command>(ctx: &mut Context, pending: PendingFilesystem, cmd: C) {
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(pending.trace.clone(), cmd))
    {
        Ok(id) => {
            ctx.state.filesystems.insert(id, pending);
        }
        Err(err) => fail(ctx, pending, Err(err.into())),
    }
}

fn on_result<C, T>(
    bus: &BusHandle,
    table: &mut DispatchTable<Context>,
    next: fn(&mut Context, PendingFilesystem, T),
) where
    C: Command<Reply = FilesystemReply<T>>,
    T: Send + Sync + 'static,
{
    table.on_reply::<C>(bus.registry().reply_opcode::<C>(), move |ctx, env| {
        let Some(pending) = env
            .meta
            .correlation_id
            .and_then(|id| ctx.state.filesystems.remove(&id))
        else {
            return;
        };
        if current_run(&ctx.state, &pending.trace).is_none()
            || pending.cancellation.is_cancelled()
            || pending.source.as_ref().is_some_and(|s| !s.valid())
        {
            pending.cancellation.cancel();
            fail(ctx, pending, Ok(stale_filesystem()));
            return;
        }
        match env.payload {
            Ok(Ok(Ok(result))) => next(ctx, pending, result),
            Ok(Ok(Err(err))) => fail(ctx, pending, Ok(err)),
            Ok(Err(err)) => fail(ctx, pending, Err(err)),
            Err(err) => fail(ctx, pending, Err(err.into())),
        }
    });
}

fn writing(pending: &PendingFilesystem) -> bool {
    pending.revoked.is_some()
        && matches!(&pending.target, FilesystemTarget::Model(_, name) if name == "edit")
}

pub(super) fn invalidate(ctx: &mut Context, run_id: &RunId) {
    let state = &mut ctx.state;
    let id: Option<MessageId> = state
        .filesystems
        .iter()
        .find_map(|(id, p)| (p.trace.run_id.as_ref() == Some(run_id)).then_some(*id));
    if let Some(pending) = id
        .and_then(|id| state.filesystems.get(&id))
        .filter(|p| writing(p))
    {
        pending.cancellation.cancel();
        return;
    }
    if let Some(pending) = id.and_then(|id| state.filesystems.remove(&id)) {
        pending.cancellation.cancel();
        let _ = ctx
            .bus
            .send_control_to_command_owner::<AuthorizeFilesystem, _>(Envelope::new(
                pending.trace.clone(),
                vela_protocol::contracts::filesystem::FilesystemCancelled,
            ));
        fail(ctx, pending, Ok(stale_filesystem()));
    }
}
