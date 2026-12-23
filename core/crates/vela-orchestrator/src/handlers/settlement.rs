//! Side-effect-bounded run settlement (`Completed` / `Failed` / `Cancelled`).

use tracing::{debug, warn};
use vela_bus::ModuleContext;
use vela_protocol::contracts::context::ContextAssemble;
use vela_protocol::contracts::control::RunCancelNotice;
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::contracts::policy::PolicyCheck;
use vela_protocol::contracts::session::{SessionCommitStep, SessionFinishRun};
use vela_protocol::contracts::tool::ToolExecute;
use vela_protocol::{
    BusError, CancelReason, Envelope, MessageId, RunId, RunOutcome, StepStatus, SystemError,
};

use crate::handlers::subagent;
use crate::run::phase::{CommitOutcomeIntent, StepPhase};
use crate::run::settlement::{
    pad_remaining_slots_for_cancel, phase_requires_cancel_commit, publish_terminal_event,
    terminal_intent_for_interrupt,
};
use crate::run::state::TerminalIntent;
use crate::service::{OrchestratorServiceState, ReplyTargetRoute};

/// Initiates cancellation interruption on `run_id` (idempotent if already settling).
pub(crate) fn begin_interrupt_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    reason: CancelReason,
) -> bool {
    interrupt_with_intent(ctx, run_id, reason, terminal_intent_for_interrupt(reason))
}

/// A parent's deadline cancels the child, even though the parent itself fails with `RunTimeout`.
pub(super) fn interrupt_with_intent(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    reason: CancelReason,
    intent: TerminalIntent,
) -> bool {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return false;
    };
    if run.is_settling() {
        return false;
    }

    run.terminal_intent = Some(intent);
    run.cancellation.cancel();
    run.had_side_effects_on_cancel = phase_requires_cancel_commit(&run.phase);
    let trace = run.trace_run();

    propagate_cancel_notice(ctx, trace, run_id.clone(), reason);

    let in_executing = matches!(
        ctx.state.runs.get(run_id).map(|r| &r.phase),
        Some(StepPhase::ExecutingTools(_))
    );
    if in_executing {
        subagent::cancel_executing_children(ctx, run_id, reason);
        try_settle_executing_cancel(ctx, run_id);
        return true;
    }

    let in_flight_storage = matches!(
        ctx.state.runs.get(run_id).map(|r| &r.phase),
        Some(
            StepPhase::AppendingUserInput(_)
                | StepPhase::CommittingStep { .. }
                | StepPhase::FinishingRun
        )
    );
    if !in_flight_storage {
        // Pre-tool phases (`AssemblingContext`, `GeneratingModel`, `CheckingPolicy`) have zero
        // external tool side effects: discard the partial draft and finish cleanly.
        send_finish_run(ctx, run_id);
    }

    true
}

/// Transitions a run into Tier 2 failure settlement immediately when no tool side effects exist
/// or after in-flight step commits finish.
pub(crate) fn fail_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
    error: SystemError,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if run.is_settling() {
        // A failed tool or commit reply can be the last outstanding operation.
        try_settle_executing_cancel(ctx, run_id);
        return;
    }
    let intent = TerminalIntent::Failed { error };
    if matches!(run.phase, StepPhase::ExecutingTools(_)) {
        interrupt_with_intent(ctx, run_id, CancelReason::SystemError, intent);
        return;
    }
    run.terminal_intent = Some(intent);
    run.cancellation.cancel();
    send_finish_run(ctx, run_id);
}

/// Checks if a settling `ExecutingTools` phase has drained all in-flight tools/children and can
/// now commit `StepRecord(Cancelled)` to `Session`.
pub(crate) fn try_settle_executing_cancel(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    if !run.is_settling() {
        return;
    }
    let StepPhase::ExecutingTools(exec) = &mut run.phase else {
        return;
    };
    if exec.has_in_flight_work() {
        return;
    }

    let queued: Vec<_> = exec
        .results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.is_none().then_some(i))
        .collect();
    pad_remaining_slots_for_cancel(exec);
    let record = exec.build_step_record(&run.run_id, run.step_index, StepStatus::Cancelled);
    let session_id = run.session_id.clone();
    let trace = run.trace_step();
    for i in queued {
        super::tool_exec::workspace_finished(
            &ctx.bus,
            &trace,
            &record.assistant_message.tool_calls[i],
            &record.tool_results[i],
        );
    }
    run.phase = StepPhase::CommittingStep {
        step_record: record.clone(),
        intent: CommitOutcomeIntent::CancelRun,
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
        Ok(msg_id) => {
            ctx.state
                .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone()));
        }
        Err(bus_err) => {
            warn!(run_id = %run_id, error = %bus_err, "failed to send cancel SessionCommitStep");
            send_finish_run(ctx, run_id);
        }
    }
}

/// Persists `SessionFinishRun` before releasing the session lock and publishing terminal events.
pub(crate) fn send_finish_run(ctx: &mut ModuleContext<OrchestratorServiceState>, run_id: &RunId) {
    let Some(run) = ctx.state.runs.get_mut(run_id) else {
        return;
    };
    let Some(outcome) = run.build_outcome() else {
        return;
    };
    run.phase = StepPhase::FinishingRun;
    let session_id = run.session_id.clone();
    let trace = run.trace_run();

    match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            trace,
            SessionFinishRun {
                session_id,
                run_id: run_id.clone(),
                outcome,
            },
        ),
    ) {
        Ok(msg_id) => {
            ctx.state
                .track_reply(msg_id, ReplyTargetRoute::Run(run_id.clone()));
        }
        Err(bus_err) => {
            warn!(run_id = %run_id, error = %bus_err, "failed to dispatch SessionFinishRun");
            run.terminal_intent = Some(TerminalIntent::Failed {
                error: SystemError::BusError(bus_err),
            });
            finalize_and_cleanup_run(ctx, run_id);
        }
    }
}

pub(crate) fn handle_finish_run_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<(), SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Run(run_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    if let Err(err) = match payload {
        Ok(inner) => inner,
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    } {
        warn!(run_id = %run_id, error = %err, "session outcome was not persisted");
        if let Some(run) = ctx.state.runs.get_mut(&run_id) {
            run.terminal_intent = Some(TerminalIntent::Failed { error: err });
        }
    }
    finalize_and_cleanup_run(ctx, &run_id);
}

pub(crate) fn finalize_and_cleanup_run(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    run_id: &RunId,
) {
    super::filesystem::invalidate(ctx, run_id);
    let Some(run) = ctx.state.runs.remove(run_id) else {
        return;
    };
    ctx.state
        .locks
        .release_active_if_matches(&run.session_id, run_id);

    let duration_ms = u64::try_from(run.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = run.build_outcome().unwrap_or(RunOutcome::Failed {
        error: SystemError::StorageError("missing terminal outcome".to_owned()),
        total_steps: run.step_index.as_u32(),
    });

    record_terminal_metrics(
        &ctx.state,
        &outcome,
        duration_ms,
        run.had_side_effects_on_cancel,
    );
    ctx.state.sync_counts();

    debug!(run_id = %run.run_id, session_id = %run.session_id, "orchestrator settled run and released lock");
    publish_terminal_event(&ctx.bus, &run, &outcome);

    if let Some((parent_run_id, slot_idx)) = run.parent_link {
        subagent::on_child_run_settled(
            ctx,
            &subagent::ChildSettlementInfo {
                parent_run_id,
                slot_idx,
                child_run_id: run.run_id.clone(),
                outcome: &outcome,
                final_text: run.last_assistant_text.as_deref(),
            },
        );
    }

    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}

fn propagate_cancel_notice(
    ctx: &ModuleContext<OrchestratorServiceState>,
    trace: vela_protocol::TraceContext,
    run_id: RunId,
    reason: CancelReason,
) {
    let notice = RunCancelNotice { run_id, reason };
    let _ = ctx
        .bus
        .send_control_to_command_owner::<ContextAssemble, _>(Envelope::new(
            trace.clone(),
            notice.clone(),
        ));
    let _ = ctx
        .bus
        .send_control_to_command_owner::<ModelGenerate, _>(Envelope::new(
            trace.clone(),
            notice.clone(),
        ));
    let _ = ctx
        .bus
        .send_control_to_command_owner::<PolicyCheck, _>(Envelope::new(
            trace.clone(),
            notice.clone(),
        ));
    let _ = ctx
        .bus
        .send_control_to_command_owner::<ToolExecute, _>(Envelope::new(trace, notice));
}

fn record_terminal_metrics(
    state: &OrchestratorServiceState,
    outcome: &RunOutcome,
    duration_ms: u64,
    had_side_effects: bool,
) {
    match outcome {
        RunOutcome::Completed { .. } => state.metrics.record_completed(duration_ms),
        RunOutcome::Failed { error, .. } => state.metrics.record_failed(
            duration_ms,
            matches!(error, SystemError::MaxStepsExceeded { .. }),
        ),
        RunOutcome::Cancelled { .. } => {
            state
                .metrics
                .record_cancelled(duration_ms, had_side_effects);
        }
    }
}
