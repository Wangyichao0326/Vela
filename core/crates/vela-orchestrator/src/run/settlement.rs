//! Run termination settlement helpers and child-to-parent result construction.

use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunFinished, StepFinished};
use vela_protocol::{
    CancelReason, Envelope, ModelFacingError, RunOutcome, StepStatus, SystemError, ToolCall,
    ToolResult,
};

use crate::run::phase::{ExecutingToolsState, StepPhase};
use crate::run::state::{RunState, TerminalIntent};

/// Fills any remaining unset slots in `ExecutingToolsState` during cancellation settlement.
pub(crate) fn pad_remaining_slots_for_cancel(exec: &mut ExecutingToolsState) {
    exec.pending_normal.clear();
    exec.pending_children.clear();
    for idx in 0..exec.assistant_msg.tool_calls.len() {
        if exec.results[idx].is_none() {
            let result = cancelled_slot_result(&exec.assistant_msg.tool_calls[idx]);
            exec.record_result(idx, result, exec.slot_limit);
        }
    }
}

/// Builds a Tier 1 result for a child run finishing and waking its parent.
pub(crate) fn build_child_completion_result(
    call: &ToolCall,
    outcome: &RunOutcome,
    final_text: Option<&str>,
    agent_id: Option<&vela_protocol::SessionId>,
) -> ToolResult {
    match outcome {
        RunOutcome::Completed { .. } => {
            let body = final_text.unwrap_or_default();
            let content = if call.name == vela_protocol::contracts::tool::WORKER_TOOL
                && let Some(id) = agent_id
            {
                if body.is_empty() {
                    format!("[agent_id={id}]")
                } else {
                    format!("[agent_id={id}]\n{body}")
                }
            } else {
                body.to_owned()
            };
            ToolResult::success(call.id.clone(), call.name.clone(), content, None)
        }
        RunOutcome::Failed { error, .. } => ToolResult::from_error(
            call.id.clone(),
            call.name.clone(),
            ModelFacingError::sub_agent_failed(format!("sub-agent failed: {error}"), false),
        ),
        RunOutcome::Cancelled { reason, .. } => ToolResult::from_error(
            call.id.clone(),
            call.name.clone(),
            ModelFacingError::tool_cancelled(format!("sub-agent cancelled ({reason:?})")),
        ),
    }
}

/// Publishes the terminal run event (`RunFinished` / `RunFailed` / `RunCancelled`) after locks release.
pub(crate) fn publish_terminal_event(
    bus: &vela_bus::BusHandle,
    run: &RunState,
    outcome: &RunOutcome,
) {
    let trace = run.trace_run();
    match outcome {
        RunOutcome::Completed { .. } => {
            bus.publish_event(&Envelope::new(
                trace,
                RunFinished {
                    outcome: outcome.clone(),
                },
            ));
        }
        RunOutcome::Failed { .. } => {
            bus.publish_event(&Envelope::new(
                trace,
                RunFailed {
                    outcome: outcome.clone(),
                },
            ));
        }
        RunOutcome::Cancelled { .. } => {
            bus.publish_event(&Envelope::new(
                trace,
                RunCancelled {
                    outcome: outcome.clone(),
                },
            ));
        }
    }
}

/// Publishes `StepFinished` for a finalized (`Complete` or `Cancelled`) step.
pub(crate) fn publish_step_finished(
    bus: &vela_bus::BusHandle,
    run: &RunState,
    has_tool_calls: bool,
    usage: vela_protocol::TokenUsage,
    status: StepStatus,
) {
    bus.publish_event(&Envelope::new(
        run.trace_step(),
        StepFinished {
            step_index: run.step_index,
            has_tool_calls,
            usage,
            status,
        },
    ));
}

/// Maps a cancellation or timeout signal into the appropriate `TerminalIntent`.
pub(crate) fn terminal_intent_for_interrupt(reason: CancelReason) -> TerminalIntent {
    match reason {
        CancelReason::Timeout => TerminalIntent::Failed {
            error: SystemError::RunTimeout("run execution timeout exceeded".to_owned()),
        },
        other => TerminalIntent::Cancelled { reason: other },
    }
}

/// Returns whether a run settling from cancellation entered `ExecutingTools`.
pub(crate) const fn phase_requires_cancel_commit(phase: &StepPhase) -> bool {
    matches!(phase, StepPhase::ExecutingTools(_))
}

fn cancelled_slot_result(call: &ToolCall) -> ToolResult {
    let err = if vela_protocol::contracts::tool::is_delegate_tool(&call.name) {
        ModelFacingError::tool_cancelled("sub-agent cancelled before completion")
    } else {
        ModelFacingError::tool_cancelled("tool execution cancelled before running")
    };
    ToolResult::from_error(call.id.clone(), call.name.clone(), err)
}
