//! Step pre-tool progression (`AppendingUserInput` -> `AssemblingContext` -> `GeneratingModel` -> `CheckingPolicy`).

use std::time::SystemTime;

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::context::{ContextAssemble, ModelInput};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::StepStarted;
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply};
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionAppendUserMessage, SessionFinishRun,
};
use vela_protocol::{
    BusError, ConversationMessage, Envelope, FinishReason, MessageId, ModelVisibility, RunId,
    StepRecord, StepStatus, SystemError,
};

use crate::handlers::{settlement, tool_exec};
use crate::run::phase::{CommitOutcomeIntent, StepPhase};
use crate::run::subagent::partition_tool_calls;
use crate::service::{OrchestratorServiceState, ReplyTargetRoute};

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) {
    let op_append = bus.registry().reply_opcode::<SessionAppendUserMessage>();
    table.on_reply::<SessionAppendUserMessage>(op_append, |ctx, env| {
        handle_append_user_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_ctx = bus.registry().reply_opcode::<ContextAssemble>();
    table.on_reply::<ContextAssemble>(op_ctx, |ctx, env| {
        handle_context_assemble_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_model = bus.registry().reply_opcode::<ModelGenerate>();
    table.on_reply::<ModelGenerate>(op_model, |ctx, env| {
        handle_model_generate_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_policy = bus.registry().reply_opcode::<PolicyCheck>();
    table.on_reply::<PolicyCheck>(op_policy, |ctx, env| {
        handle_policy_check_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_finish = bus.registry().reply_opcode::<SessionFinishRun>();
    table.on_reply::<SessionFinishRun>(op_finish, |ctx, env| {
        settlement::handle_finish_run_reply(ctx, env.meta.correlation_id, env.payload);
    });
}

pub(crate) fn send_append_user_message(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    message: ConversationMessage,
) {
    let Some(run) = ctx.state.runs.get(run_id) else {
        return;
    };
    let trace = run.trace_run();
    let req = SessionAppendUserMessage {
        session_id: run.session_id.clone(),
        run_id: run.run_id.clone(),
        parent_run_id: run.parent_run_id.clone(),
        message,
    };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(msg_id) => ctx
            .state
            .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone())),
        Err(bus_err) => super::run_start::reject_claim(ctx, run_id, SystemError::BusError(bus_err)),
    }
}

fn handle_append_user_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<u64, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let seq = match flatten_reply(payload) {
        Ok(seq) => seq,
        Err(err) => {
            super::run_start::reject_claim(ctx, &run_id, err);
            return;
        }
    };
    super::run_start::acknowledge_claim(ctx, &run_id);
    let Some(run) = ctx.state.runs.get_mut(&run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, &run_id);
        return;
    }

    let StepPhase::AppendingUserInput(message) =
        std::mem::replace(&mut run.phase, StepPhase::AssemblingContext)
    else {
        return;
    };

    let input = run.parent_run_id.is_none().then(|| message.display_text());
    run.expected_seq = seq;
    run.working_state.goal_seq = seq;
    run.committed_delta = Some(HistoryEntry {
        seq,
        item: HistoryItem::UserMessage {
            run_id: run.run_id.clone(),
            message,
            created_at: SystemTime::now(),
        },
    });
    if ctx.state.config.prepare_skills {
        run.phase = StepPhase::PreparingSkills;
        super::skills::prepare(ctx, &run_id, input);
    } else {
        enter_assembling_context(ctx, &run_id);
    }
}

pub(crate) fn enter_assembling_context(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, run_id);
        return;
    }

    run.phase = StepPhase::AssemblingContext;
    run.prepare_step();
    let trace = run.trace_step();
    let is_final_step = run.is_final_step();

    ctx.bus.publish_event(&Envelope::new(
        trace.clone(),
        StepStarted {
            step_index: run.step_index,
            max_steps: run.max_steps(),
        },
    ));

    for (skill, _) in &run.working_state.skills.active {
        run.working_state
            .skill_positions
            .entry(skill.name.clone())
            .or_insert(run.expected_seq);
    }
    let req = ContextAssemble {
        session_id: run.session_id.clone(),
        profile: run.profile.clone(),
        expected_seq: run.expected_seq,
        committed_delta: run.committed_delta.take(),
        working_state: Some(run.working_state.clone()),
        last_usage: run.last_usage,
        last_usage_seq: run.last_usage_seq,
        is_final_step,
        role: run.role,
        allow_write: run.allow_write,
        cancellation: run.cancellation.clone(),
    };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(msg_id) => ctx
            .state
            .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone())),
        Err(bus_err) => settlement::fail_run(ctx, run_id, SystemError::BusError(bus_err)),
    }
}

fn handle_context_assemble_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<ModelInput, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let Some(run) = ctx.state.runs.get_mut(&run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, &run_id);
        return;
    }

    let mut model_input = match flatten_reply(payload) {
        Ok(input) => input,
        Err(err) => {
            settlement::fail_run(ctx, &run_id, err);
            return;
        }
    };

    // Keep normal report requests cacheable. After an empty reply, take away
    // tools for just this request without changing the session's saved prefix.
    if run.retrying_worker_report() {
        model_input.tools.clear();
        model_input.allow_hosted_web_search = false;
    }
    run.headroom = model_input.remaining_input_tokens;
    run.native_tools = model_input.tools.iter().map(|s| s.name.clone()).collect();
    run.extensions = model_input.extensions;
    run.pages.prune();
    run.phase = StepPhase::GeneratingModel;
    let trace = run.trace_step();
    let req = ModelGenerate {
        model_id: model_input.model_id,
        expected_config_revision: run.profile.config_revision,
        system_prompt: Some(model_input.system_prompt),
        messages: model_input.messages,
        tools: model_input.tools,
        allow_hosted_web_search: model_input.allow_hosted_web_search,
        cache_hints: Some(model_input.cache_hints),
        visibility: ModelVisibility::UserFacing,
        options: model_input.options,
        cancellation: run.cancellation.clone(),
    };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(msg_id) => ctx.state.track_reply(msg_id, ReplyTargetRoute::Run(run_id)),
        Err(bus_err) => settlement::fail_run(ctx, &run_id, SystemError::BusError(bus_err)),
    }
}

fn handle_model_generate_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<ModelGenerateReply, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let Some(run) = ctx.state.runs.get_mut(&run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, &run_id);
        return;
    }

    let reply = match flatten_reply(payload) {
        Ok(rep) => rep,
        Err(err) => {
            settlement::fail_run(ctx, &run_id, err);
            return;
        }
    };

    run.total_usage.accumulate(&reply.usage);
    dispatch_model_output(ctx, &run_id, reply);
}

fn dispatch_model_output(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    reply: ModelGenerateReply,
) {
    if reply.assistant_message.tool_calls.is_empty() {
        handle_text_only_output(ctx, run_id, reply);
        return;
    }

    if matches!(
        reply.finish_reason,
        FinishReason::ContentFilter | FinishReason::Other(_)
    ) {
        settlement::fail_run(
            ctx,
            run_id,
            SystemError::model_provider(format!(
                "model stopped with non-terminal finish reason {:?}",
                reply.finish_reason
            )),
        );
        return;
    }

    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if run.is_final_step() {
        let max_steps = run.max_steps();
        settlement::fail_run(ctx, run_id, SystemError::MaxStepsExceeded { max_steps });
        return;
    }

    let calls = &reply.assistant_message.tool_calls;
    if run.slot_limit(reply.usage, calls.len()) < 128 {
        // Refuse before asking for approval or dispatching anything, including subagents.
        let tool_results = crate::run::pages::budget_errors(calls);
        let trace = run.trace_step();
        for (call, result) in calls.iter().zip(&tool_results) {
            tool_exec::workspace_finished(&ctx.bus, &trace, call, result);
        }
        let record = StepRecord {
            run_id: run_id.clone(),
            step_index: run.step_index,
            tool_results,
            assistant_message: reply.assistant_message,
            usage: reply.usage,
            status: StepStatus::Complete,
        };
        tool_exec::send_final_step_commit(
            ctx,
            run_id,
            record,
            CommitOutcomeIntent::ContinueNextStep,
        );
        return;
    }

    let (normal_indices, subagent_indices) = partition_tool_calls(calls);
    if normal_indices.is_empty() {
        tool_exec::enter_executing_tools(
            ctx,
            run_id,
            tool_exec::ExecutingToolsInit {
                assistant_msg: reply.assistant_message,
                usage: reply.usage,
                normal_indices: &normal_indices,
                verdicts: Vec::new(),
                subagent_indices: &subagent_indices,
            },
        );
        return;
    }

    send_policy_check(ctx, run_id, reply, normal_indices, subagent_indices);
}

fn send_policy_check(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    reply: ModelGenerateReply,
    normal_indices: Vec<usize>,
    subagent_indices: Vec<usize>,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let normal_calls: Vec<_> = normal_indices
        .iter()
        .map(|&idx| {
            crate::run::extensions::for_policy(
                &reply.assistant_message.tool_calls[idx],
                &run.native_tools,
                &run.extensions,
                &run.profile.tool_allowlist,
            )
        })
        .collect();
    let trace = run.trace_step();
    let req = PolicyCheck {
        policy_mode: run.policy_mode,
        expected_config_revision: run.profile.config_revision,
        working_directory: run.working_directory.clone(),
        tool_calls: normal_calls,
        cancellation: run.cancellation.clone(),
    };
    run.phase = StepPhase::CheckingPolicy {
        assistant_msg: reply.assistant_message,
        usage: reply.usage,
        normal_indices,
        subagent_indices,
    };

    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(trace, req))
    {
        Ok(msg_id) => ctx
            .state
            .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone())),
        Err(bus_err) => settlement::fail_run(ctx, run_id, SystemError::BusError(bus_err)),
    }
}

fn handle_text_only_output(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    reply: ModelGenerateReply,
) {
    let mut intent = match &reply.finish_reason {
        FinishReason::Stop => CommitOutcomeIntent::CompleteRun { truncated: false },
        FinishReason::Length => CommitOutcomeIntent::CompleteRun { truncated: true },
        FinishReason::PauseTurn => CommitOutcomeIntent::ContinueNextStep,
        FinishReason::ToolCalls => {
            settlement::fail_run(
                ctx,
                run_id,
                SystemError::model_provider(
                    "model returned FinishReason::ToolCalls with empty tool_calls",
                ),
            );
            return;
        }
        FinishReason::ContentFilter | FinishReason::Other(_) => {
            settlement::fail_run(
                ctx,
                run_id,
                SystemError::model_provider(format!(
                    "model stopped with non-terminal finish reason {:?}",
                    reply.finish_reason
                )),
            );
            return;
        }
    };

    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if matches!(intent, CommitOutcomeIntent::ContinueNextStep) && run.is_final_step() {
        let max_steps = run.max_steps();
        settlement::fail_run(ctx, run_id, SystemError::MaxStepsExceeded { max_steps });
        return;
    }
    if run.role.is_child()
        && matches!(intent, CommitOutcomeIntent::CompleteRun { .. })
        && !reply.assistant_message.has_text()
    {
        if !run.retry_empty_worker_report() {
            // A write worker may already have applied changes before going silent.
            let message = if run.allow_write {
                "worker returned no visible report. Coverage is unknown. Changes may already have been applied; inspect the workspace before retrying."
            } else {
                "worker returned no visible report. Coverage is unknown."
            };
            settlement::fail_run(ctx, run_id, SystemError::model_provider(message));
            return;
        }
        intent = CommitOutcomeIntent::ContinueNextStep;
    }
    let mut text = reply.assistant_message.plain_text();
    if run.role.is_child() && !text.trim().is_empty() {
        if reply.finish_reason == FinishReason::Length {
            text.insert_str(
                0,
                "[Truncated worker report. Check coverage before relying on it.]\n",
            );
        } else if run.retrying_worker_report() {
            text.insert_str(
                0,
                "[Report recovered after an empty reply. Check coverage.]\n",
            );
        } else if run.is_final_step() {
            text.insert_str(0, "[Worker budget reached. Check coverage and any gaps.]\n");
        }
    }
    run.last_assistant_text = Some(text);
    let record = StepRecord {
        run_id: run.run_id.clone(),
        step_index: run.step_index,
        assistant_message: reply.assistant_message,
        tool_results: Vec::new(),
        usage: reply.usage,
        status: StepStatus::Complete,
    };
    tool_exec::send_final_step_commit(ctx, run_id, record, intent);
}

fn handle_policy_check_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<PolicyCheckReply, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let Some(run) = ctx.state.runs.get_mut(&run_id) else {
        return;
    };
    if run.is_settling() {
        settlement::send_finish_run(ctx, &run_id);
        return;
    }

    let check_reply = match flatten_reply(payload) {
        Ok(rep) => rep,
        Err(err) => {
            settlement::fail_run(ctx, &run_id, err);
            return;
        }
    };

    let StepPhase::CheckingPolicy {
        assistant_msg,
        usage,
        normal_indices,
        subagent_indices,
    } = std::mem::replace(&mut run.phase, StepPhase::FinishingRun)
    else {
        return;
    };

    if check_reply.verdicts.len() != normal_indices.len() {
        settlement::fail_run(
            ctx,
            &run_id,
            SystemError::model_provider("policy verdict count mismatch"),
        );
        return;
    }

    if ctx
        .state
        .runs
        .get(&run_id)
        .is_none_or(crate::run::RunState::is_settling)
    {
        return;
    }

    tool_exec::enter_executing_tools(
        ctx,
        &run_id,
        tool_exec::ExecutingToolsInit {
            assistant_msg,
            usage,
            normal_indices: &normal_indices,
            verdicts: check_reply.verdicts,
            subagent_indices: &subagent_indices,
        },
    );
}

fn flatten_reply<T>(payload: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}
