//! Serial ordinary tool dispatch, coalesced `SessionCommitStep`, and step finalization.

use std::collections::VecDeque;

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::policy::ToolCallVerdict;
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem, SessionCommitStep};
use vela_protocol::contracts::tool::{ToolExecute, ToolFinished};
use vela_protocol::{
    BusError, ConversationMessage, Envelope, FinishReason, MessageId, ModelFacingError, RunId,
    StepRecord, StepStatus, SystemError, TokenUsage, ToolCall, ToolResult,
};

use crate::handlers::{settlement, skills, step, subagent};
use crate::run::phase::{CommitOutcomeIntent, ExecutingToolsState, StepPhase, ToolRoute};
use crate::run::settlement::publish_step_finished;
use crate::run::state::TerminalIntent;
use crate::run::subagent::{
    SubagentQueueContext, build_normal_queue, prepare_subagent_queue, validate_worker_serial_call,
};
use crate::run::working_state::update_working_state_from_step;
use crate::service::{OrchestratorServiceState, ReplyTargetRoute};

pub(crate) struct ExecutingToolsInit<'a> {
    pub(crate) assistant_msg: ConversationMessage,
    pub(crate) usage: TokenUsage,
    pub(crate) normal_indices: &'a [usize],
    pub(crate) verdicts: Vec<ToolCallVerdict>,
    pub(crate) subagent_indices: &'a [usize],
}

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) {
    let op_tool = bus.registry().reply_opcode::<ToolExecute>();
    table.on_reply::<ToolExecute>(op_tool, |ctx, env| {
        handle_tool_execute_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_commit = bus.registry().reply_opcode::<SessionCommitStep>();
    table.on_reply::<SessionCommitStep>(op_commit, |ctx, env| {
        handle_commit_step_reply(ctx, env.meta.correlation_id, env.payload);
    });
}

pub(crate) fn enter_executing_tools(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    init: ExecutingToolsInit<'_>,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let pending_normal = build_normal_queue(
        &init.assistant_msg.tool_calls,
        init.normal_indices,
        init.verdicts,
    );
    let mut exec = ExecutingToolsState::new(
        init.assistant_msg,
        init.usage,
        pending_normal,
        VecDeque::new(),
    );
    let calls_len = exec.results.len();
    let step_budget = run.step_budget(exec.usage, calls_len);
    let initial_limit = run.slot_limit(exec.usage, calls_len);
    exec.init_budget(step_budget, initial_limit);
    exec.pending_children = prepare_subagent_queue(
        SubagentQueueContext {
            has_parent: run.parent_run_id.is_some(),
            role: run.role,
            allowlist: &run.profile.tool_allowlist,
        },
        &exec.assistant_msg.tool_calls,
        init.subagent_indices,
        &mut exec.results,
    );
    exec.refresh_slot_limit();
    subagent::publish_delegations(&ctx.bus, &run.trace_step(), &exec, init.subagent_indices);
    run.phase = StepPhase::ExecutingTools(Box::new(exec));

    advance_normal_tools(ctx, run_id);
    subagent::advance_subagent_queue(ctx, run_id);
    maybe_commit_executing_step(ctx, run_id);
}

pub(crate) fn advance_normal_tools(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) {
    let Some(next) = pop_next_allowed_tool(ctx, run_id) else {
        return;
    };
    let Dispatch {
        slot_idx,
        trace,
        req,
        activation,
        resume,
    } = match next {
        NextSerial::Worker { slot_idx, call } => {
            subagent::dispatch_serial_worker_create(ctx, run_id, slot_idx, call);
            return;
        }
        NextSerial::Tool(dispatch) => *dispatch,
    };
    if matches!(req.tool_call.name.as_str(), "files" | "edit") {
        super::filesystem::execute(ctx, trace, req.tool_call, resume);
        return;
    }
    let sent = if let Some(name) = activation {
        let Some(run) = ctx.state.runs.get(run_id) else {
            return;
        };
        let activation = skills::activate(run, name);
        ctx.bus
            .send_command(&ctx.mailbox, Envelope::new(trace, activation))
    } else {
        ctx.bus
            .send_command(&ctx.mailbox, Envelope::new(trace, req))
    };
    match sent {
        Ok(msg_id) => {
            ctx.state
                .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone()));
        }
        Err(bus_err) => {
            record_tool_dispatch_failure(ctx, run_id, slot_idx, &bus_err);
            settlement::fail_run(ctx, run_id, SystemError::BusError(bus_err));
        }
    }
}

pub(super) fn workspace_finished(
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    call: &ToolCall,
    result: &ToolResult,
) {
    if matches!(result.tool_name.as_str(), "files" | "edit") {
        bus.publish_event(&Envelope::new(
            trace.clone(),
            ToolFinished::from_call(call, &result.outcome),
        ));
    }
}

enum NextSerial {
    Tool(Box<Dispatch>),
    Worker {
        slot_idx: usize,
        call: crate::run::subagent::DelegationCall,
    },
}

struct Dispatch {
    slot_idx: usize,
    trace: vela_protocol::TraceContext,
    req: ToolExecute,
    activation: Option<String>,
    resume: Option<crate::run::pages::Stored>,
}

fn check_route(
    route: &ToolRoute,
    name: &str,
    read_only_child: bool,
    filter: &vela_protocol::ToolFilter,
) -> Result<(), ModelFacingError> {
    if read_only_child && name.starts_with("mcp__") {
        return Err(ModelFacingError::policy_denied(
            "MCP tools are unavailable in read-only sub-sessions",
        ));
    }
    if read_only_child && name == "edit" {
        return Err(ModelFacingError::policy_denied(
            "edit is unavailable in read_only mode; ask Manager to resume with mode=\"write\"",
        ));
    }
    if matches!(route, ToolRoute::Filesystem)
        && (!vela_protocol::contracts::filesystem::filesystem_enabled(filter)
            || (name == "edit" && !vela_protocol::contracts::filesystem::edit_enabled(filter)))
    {
        return Err(ModelFacingError::tool_not_found(format!(
            "{name} unavailable in this profile"
        )));
    }
    if let ToolRoute::Ordinary(ToolCallVerdict::Deny { reason }) = route {
        return Err(ModelFacingError::policy_denied(reason.clone()));
    }
    Ok(())
}

/// Consumes a `resume` continuation handle. Only `files` calls carry one.
fn take_page(
    pages: &mut crate::run::pages::Pages,
    call: &ToolCall,
) -> Result<Option<crate::run::pages::Stored>, ModelFacingError> {
    if call.name == "files" {
        pages.take(call)
    } else {
        Ok(None)
    }
}

/// Launch preconditions for one queued serial `worker` call (`mode = "write"` or `resume`).
#[derive(Clone, Copy)]
struct WorkerGate {
    /// `true` when the parent run is itself a sub-session, which forbids nested delegation.
    parent_is_sub_session: bool,
    /// `true` when the run's hybrid snapshot configures a `worker` model.
    has_worker: bool,
    /// `true` when global `max_active_runs` leaves no room for another child run.
    at_cap: bool,
}

/// Pops the next queued serial `worker` call once the parent's serial slot is free.
///
/// At the global run cap a call fails fast rather than queueing forever; while sibling
/// children are still active it waits for them to settle first, since they are the only thing
/// that can free capacity for this run.
fn try_pop_worker(
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    exec: &mut ExecutingToolsState,
    gate: WorkerGate,
    allowlist: &vela_protocol::ToolFilter,
) -> Option<Result<NextSerial, ()>> {
    if gate.at_cap {
        if !exec.active_children.is_empty() {
            return Some(Err(()));
        }
        let item = exec.pending_normal.pop_front()?;
        let original = &exec.assistant_msg.tool_calls[item.slot_idx];
        subagent::publish_worker_started(
            bus,
            trace,
            exec,
            item.slot_idx,
            vela_protocol::ToolRiskLevel::Mutating,
        );
        let resume_id = match &original.arguments {
            vela_protocol::ToolArguments::Valid(val) => val
                .get("resume")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .and_then(|raw| vela_protocol::SessionId::new(raw).ok()),
            vela_protocol::ToolArguments::Malformed { .. } => None,
        };
        let message = crate::run::settlement::prefix_worker_agent_id(
            original,
            resume_id.as_ref(),
            "global max_active_runs limit reached",
        );
        let result = ToolResult::from_error(
            original.id.clone(),
            original.name.clone(),
            ModelFacingError::sub_agent_failed(message, true),
        );
        exec.record_result(item.slot_idx, result, exec.slot_limit);
        subagent::publish_finished(bus, trace, exec, item.slot_idx);
        return None;
    }
    let item = exec.pending_normal.pop_front()?;
    let original = &exec.assistant_msg.tool_calls[item.slot_idx];
    match validate_worker_serial_call(
        gate.parent_is_sub_session,
        gate.has_worker,
        allowlist,
        &original.arguments,
    ) {
        Ok(call) => {
            let risk = match call.mode {
                vela_protocol::contracts::tool::WorkerMode::Write => {
                    vela_protocol::ToolRiskLevel::Mutating
                }
                vela_protocol::contracts::tool::WorkerMode::ReadOnly => {
                    vela_protocol::ToolRiskLevel::ReadOnly
                }
            };
            subagent::publish_worker_started(bus, trace, exec, item.slot_idx, risk);
            exec.in_flight_normal = Some(item.slot_idx);
            exec.in_flight_limit = exec.refresh_slot_limit();
            Some(Ok(NextSerial::Worker {
                slot_idx: item.slot_idx,
                call,
            }))
        }
        Err(error) => {
            subagent::publish_worker_started(
                bus,
                trace,
                exec,
                item.slot_idx,
                vela_protocol::ToolRiskLevel::Mutating,
            );
            let result = ToolResult::from_error(original.id.clone(), original.name.clone(), error);
            exec.record_result(item.slot_idx, result, exec.slot_limit);
            subagent::publish_finished(bus, trace, exec, item.slot_idx);
            None
        }
    }
}

fn pop_next_allowed_tool(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) -> Option<NextSerial> {
    loop {
        let at_cap = ctx.state.active_and_pending_count()
            >= ctx.state.config.max_active_runs.max(1) as usize;
        let run = ctx.state.runs.get_mut(run_id)?;
        if run.is_settling() {
            return None;
        }
        let trace = run.trace_step();
        let allowlist = run.profile.tool_allowlist.with_baseline_tools();
        let worker_gate = WorkerGate {
            parent_is_sub_session: run.parent_run_id.is_some(),
            has_worker: run.has_worker(),
            at_cap,
        };
        let read_only_child = run.parent_run_id.is_some() && !run.allow_write;
        let StepPhase::ExecutingTools(exec) = &mut run.phase else {
            return None;
        };
        if exec.in_flight_normal.is_some() || waits_for_checkpoint(exec) {
            return None;
        }
        if matches!(
            exec.pending_normal.front().map(|i| &i.route),
            Some(ToolRoute::WorkerSerial)
        ) {
            match try_pop_worker(&ctx.bus, &trace, exec, worker_gate, &allowlist) {
                Some(Ok(worker)) => return Some(worker),
                Some(Err(())) => return None,
                None => continue,
            }
        }
        let item = exec.pending_normal.pop_front()?;
        let Some((call, binding)) = resolve_and_check(
            &item.route,
            read_only_child,
            &run.native_tools,
            &run.extensions,
            &allowlist,
            &ctx.bus,
            &trace,
            exec,
            item.slot_idx,
        ) else {
            continue;
        };
        let Some((activation, resume)) = prepare_serial_tool(
            &mut run.pages,
            &call,
            &allowlist,
            &run.working_state.skills,
            &ctx.bus,
            &trace,
            exec,
            item.slot_idx,
        ) else {
            continue;
        };
        exec.in_flight_normal = Some(item.slot_idx);
        exec.in_flight_limit = exec.refresh_slot_limit();
        let allowlist = dispatch_allowlist(&call.name, &run.extensions.eligible, allowlist);
        return Some(NextSerial::Tool(Box::new(Dispatch {
            slot_idx: item.slot_idx,
            trace,
            req: ToolExecute {
                expected_extension: binding.cloned().map(Box::new),
                tool_call: call,
                tool_allowlist: allowlist,
                timeout_override_ms: None,
                caller_model_id: Some(run.profile.model_id.clone()),
                cancellation: run.cancellation.clone(),
            },
            activation,
            resume,
        })));
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_and_check<'a>(
    route: &ToolRoute,
    read_only_child: bool,
    native_tools: &[String],
    extensions: &'a vela_protocol::contracts::context::ExtensionRoutes,
    allowlist: &vela_protocol::ToolFilter,
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    exec: &mut ExecutingToolsState,
    slot_idx: usize,
) -> Option<(
    ToolCall,
    Option<&'a vela_protocol::contracts::tool::ToolDescriptorSummary>,
)> {
    let original = exec.assistant_msg.tool_calls[slot_idx].clone();
    let (call, binding) =
        match crate::run::extensions::resolve(&original, native_tools, extensions, allowlist) {
            Ok(resolved) => resolved,
            Err(error) => {
                exec.record_result(
                    slot_idx,
                    ToolResult::from_error(original.id, &original.name, error),
                    exec.slot_limit,
                );
                return None;
            }
        };
    if let Err(error) = check_route(route, &call.name, read_only_child, allowlist) {
        record_failed_slot(
            exec,
            bus,
            trace,
            slot_idx,
            ToolResult::from_error(call.id.clone(), call.name.clone(), error),
        );
        return None;
    }
    Some((call, binding))
}

#[allow(clippy::too_many_arguments)]
fn prepare_serial_tool(
    pages: &mut crate::run::pages::Pages,
    call: &ToolCall,
    allowlist: &vela_protocol::ToolFilter,
    skills_state: &vela_protocol::contracts::skill::RunSkills,
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    exec: &mut ExecutingToolsState,
    slot_idx: usize,
) -> Option<(Option<String>, Option<crate::run::pages::Stored>)> {
    let activation = if matches!(call.name.as_str(), "activate_skill" | "discover_skills") {
        match skills::dispatch(call, allowlist, skills_state) {
            skills::SkillDispatch::Activate(name) => Some(name),
            skills::SkillDispatch::Ready(result) => {
                exec.record_result(slot_idx, result, exec.slot_limit);
                return None;
            }
        }
    } else {
        None
    };
    let resume = match take_page(pages, call) {
        Ok(page) => page,
        Err(error) => {
            record_failed_slot(
                exec,
                bus,
                trace,
                slot_idx,
                ToolResult::from_error(call.id.clone(), call.name.clone(), error),
            );
            return None;
        }
    };
    Some((activation, resume))
}

/// A crash after a rename must leave a recoverable edit slot in the session.
fn waits_for_checkpoint(exec: &ExecutingToolsState) -> bool {
    !exec.checkpointed
        && exec
            .pending_normal
            .front()
            .is_some_and(|item| exec.assistant_msg.tool_calls[item.slot_idx].name == "edit")
}

/// Records a failed slot and closes any filesystem card it opened.
fn record_failed_slot(
    exec: &mut ExecutingToolsState,
    bus: &BusHandle,
    trace: &vela_protocol::TraceContext,
    slot_idx: usize,
    result: ToolResult,
) {
    workspace_finished(
        bus,
        trace,
        &exec.assistant_msg.tool_calls[slot_idx],
        &result,
    );
    exec.record_result(slot_idx, result, exec.slot_limit);
}

/// `discover_tools` may see the eligible extension names plus itself.
fn dispatch_allowlist(
    name: &str,
    eligible: &[String],
    allowlist: vela_protocol::ToolFilter,
) -> vela_protocol::ToolFilter {
    if name != "discover_tools" {
        return allowlist;
    }
    let mut names = eligible.to_vec();
    names.push(name.to_owned());
    vela_protocol::ToolFilter::Allow(names)
}

fn record_tool_dispatch_failure(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    slot_idx: usize,
    bus_err: &BusError,
) {
    if let Some(run) = ctx.state.runs.get_mut(run_id)
        && let StepPhase::ExecutingTools(exec) = &mut run.phase
    {
        exec.in_flight_normal = None;
        let call = &exec.assistant_msg.tool_calls[slot_idx];
        let limit = exec.in_flight_limit;
        let result = ToolResult::from_error(
            call.id.clone(),
            call.name.clone(),
            ModelFacingError::tool_exec_failed(
                format!("bus error dispatching tool: {bus_err}"),
                true,
            ),
        );
        exec.record_result(slot_idx, result, limit);
    }
}

fn handle_tool_execute_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<ToolResult, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    finish_tool(ctx, &run_id, payload.unwrap_or_else(|e| Err(e.into())));
}

pub(super) fn finish_tool(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    mut outcome: Result<ToolResult, SystemError>,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let trace = run.trace_step();
    if let Ok(result) = &outcome
        && result.tool_name == "shell"
        && !run.is_settling()
    {
        super::filesystem::capture_shell(run, &mut outcome);
    }
    let StepPhase::ExecutingTools(exec) = &mut run.phase else {
        return;
    };
    let Some(slot_idx) = exec.in_flight_normal.take() else {
        return;
    };
    let limit = exec.in_flight_limit;

    match outcome {
        Ok(result) => {
            // Include search calls in run cost, but keep the main model's context usage separate.
            if result.tool_name == vela_protocol::contracts::tool::WEB_SEARCH
                && let vela_protocol::ToolOutcome::Success {
                    metadata: Some(data),
                    ..
                } = &result.outcome
                && let Ok(usage) = serde_json::from_value::<TokenUsage>(data["usage"].clone())
            {
                run.total_usage.accumulate(&usage);
            }
            let call = &exec.assistant_msg.tool_calls[slot_idx];
            workspace_finished(&ctx.bus, &trace, call, &result);
            let result = if call.name == "discover_tools" {
                crate::run::extensions::fit_discovery(
                    call,
                    result,
                    &run.extensions,
                    &exec.results,
                    limit,
                )
            } else {
                result
            };
            exec.record_result(slot_idx, result, limit);
        }
        Err(sys_err) => {
            let call = &exec.assistant_msg.tool_calls[slot_idx];
            let result = ToolResult::from_error(
                call.id.clone(),
                call.name.clone(),
                if call.name == "edit" {
                    ModelFacingError::tool_interrupted(
                        vela_protocol::contracts::filesystem::EDIT_UNKNOWN,
                    )
                } else {
                    ModelFacingError::tool_exec_failed(sys_err.to_string(), false)
                },
            );
            workspace_finished(&ctx.bus, &trace, call, &result);
            exec.record_result(slot_idx, result, limit);
            settlement::fail_run(ctx, run_id, sys_err);
            return;
        }
    }

    if run.is_settling() {
        settlement::try_settle_executing_cancel(ctx, run_id);
        return;
    }
    advance_normal_tools(ctx, run_id);
    maybe_commit_executing_step(ctx, run_id);
}

pub(crate) fn maybe_commit_executing_step(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::try_settle_executing_cancel(ctx, run_id);
        return;
    }

    let StepPhase::ExecutingTools(exec) = &mut run.phase else {
        return;
    };
    if exec.commit_in_flight {
        exec.commit_dirty = true;
        return;
    }
    if exec.all_slots_resolved() {
        let final_record =
            exec.build_step_record(&run.run_id, run.step_index, StepStatus::Complete);
        update_working_state_from_step(
            &mut run.working_state,
            &final_record.assistant_message.tool_calls,
            &final_record.tool_results,
            ctx.state.config.working_state_max_active_files,
        );
        send_final_step_commit(
            ctx,
            run_id,
            final_record,
            CommitOutcomeIntent::ContinueNextStep,
        );
        return;
    }

    exec.commit_in_flight = true;
    exec.commit_dirty = false;
    let in_progress = exec.build_step_record(&run.run_id, run.step_index, StepStatus::InProgress);
    let session_id = run.session_id.clone();
    let trace = run.trace_step();

    match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            trace,
            SessionCommitStep {
                session_id,
                step: in_progress,
            },
        ),
    ) {
        Ok(msg_id) => ctx
            .state
            .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone())),
        Err(bus_err) => {
            if let Some(r) = ctx.state.runs.get_mut(run_id)
                && let StepPhase::ExecutingTools(ex) = &mut r.phase
            {
                ex.commit_in_flight = false;
            }
            settlement::fail_run(ctx, run_id, SystemError::BusError(bus_err));
        }
    }
}

pub(crate) fn send_final_step_commit(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    record: StepRecord,
    intent: CommitOutcomeIntent,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let session_id = run.session_id.clone();
    let trace = run.trace_step();
    run.phase = StepPhase::CommittingStep {
        step_record: record.clone(),
        intent,
    };

    match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            trace,
            SessionCommitStep {
                session_id,
                step: record,
            },
        ),
    ) {
        Ok(msg_id) => ctx
            .state
            .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone())),
        Err(bus_err) => settlement::fail_run(ctx, run_id, SystemError::BusError(bus_err)),
    }
}

fn handle_commit_step_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<u64, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let seq_res = match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    };

    if matches!(
        ctx.state.runs.get(&run_id).map(|r| &r.phase),
        Some(StepPhase::ExecutingTools(_))
    ) {
        handle_in_progress_commit_ack(ctx, &run_id, seq_res);
        return;
    }

    handle_final_commit_ack(ctx, &run_id, seq_res);
}

fn handle_final_commit_ack(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    seq_res: Result<u64, SystemError>,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let StepPhase::CommittingStep {
        step_record,
        intent,
    } = std::mem::replace(&mut run.phase, StepPhase::FinishingRun)
    else {
        return;
    };

    let seq = match seq_res {
        Ok(seq) => seq,
        Err(err) => {
            if run.is_settling() {
                settlement::send_finish_run(ctx, run_id);
            } else {
                settlement::fail_run(ctx, run_id, err);
            }
            return;
        }
    };

    ctx.state.metrics.record_step_committed();
    run.last_usage = Some(step_record.usage);
    run.last_usage_seq = Some(seq);
    run.expected_seq = seq;

    let has_tools = !step_record.assistant_message.tool_calls.is_empty();
    let status = match &intent {
        CommitOutcomeIntent::CancelRun => StepStatus::Cancelled,
        _ => StepStatus::Complete,
    };
    publish_step_finished(&ctx.bus, run, has_tools, step_record.usage, status);

    match intent {
        CommitOutcomeIntent::CancelRun => settlement::send_finish_run(ctx, run_id),
        CommitOutcomeIntent::CompleteRun { truncated } => {
            // An interrupt may have arrived while the final step was being committed.
            run.terminal_intent
                .get_or_insert(TerminalIntent::Completed {
                    finish_reason: if truncated {
                        FinishReason::Length
                    } else {
                        FinishReason::Stop
                    },
                    truncated,
                });
            settlement::send_finish_run(ctx, run_id);
        }
        CommitOutcomeIntent::ContinueNextStep => {
            advance_after_commit(ctx, run_id, seq, step_record);
        }
    }
}

fn advance_after_commit(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    seq: u64,
    step_record: StepRecord,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, run_id);
        return;
    }
    let Some(next_step) = run.step_index.next() else {
        let max_steps = run.profile.max_steps;
        settlement::fail_run(ctx, run_id, SystemError::MaxStepsExceeded { max_steps });
        return;
    };
    run.step_index = next_step;
    run.committed_delta = Some(HistoryEntry {
        seq,
        item: HistoryItem::Step(step_record),
    });
    super::filesystem::invalidate(ctx, run_id);
    step::enter_assembling_context(ctx, run_id);
}

fn handle_in_progress_commit_ack(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    seq_res: Result<u64, SystemError>,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let is_settling = run.is_settling();
    let StepPhase::ExecutingTools(exec) = &mut run.phase else {
        return;
    };
    exec.commit_in_flight = false;

    if let Err(err) = seq_res {
        settlement::fail_run(ctx, run_id, err);
        return;
    }
    if is_settling {
        settlement::try_settle_executing_cancel(ctx, run_id);
        return;
    }
    exec.checkpointed = true;
    if exec.in_flight_normal.is_none() && !exec.pending_normal.is_empty() {
        let dirty = exec.commit_dirty;
        advance_normal_tools(ctx, run_id);
        if dirty
            || ctx.state.runs.get(run_id).is_some_and(
                |run| matches!(&run.phase, StepPhase::ExecutingTools(e) if e.all_slots_resolved()),
            )
        {
            maybe_commit_executing_step(ctx, run_id);
        }
        return;
    }
    if exec.all_slots_resolved() || exec.commit_dirty {
        exec.commit_dirty = false;
        maybe_commit_executing_step(ctx, run_id);
    }
}
