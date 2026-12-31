//! Tool call card lifecycle reducers for started, finished, and exception events.

use std::time::Instant;

use vela_protocol::contracts::tool::{ToolException, ToolFinished, ToolStarted, is_delegate_tool};
use vela_protocol::{ModelErrorCode, RunId, SessionId, StepIndex, TraceContext};

use crate::contracts::TimelineItemId;
use crate::state::local_exec::plain_shell_output;
use crate::state::store::sessions::{shows_tool_call, starts_collapsed};
use crate::state::store::{
    AgentPhase, AppStore, ChildOutcome, SessionActivity, TimelineItem, ToolCardStatus,
};

use super::stream::flush_stream_to_timeline;

pub(super) fn on_tool_started(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: ToolStarted,
    now: Instant,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if let Some(stream) = ws.stream.as_ref()
        && (trace.run_id.as_ref().is_some_and(|id| id != &stream.run_id)
            || trace
                .step_index
                .zip(stream.step_index)
                .is_some_and(|(event, current)| event != current))
    {
        return;
    }
    if let SessionActivity::AgentRunning { phase, .. } = &mut ws.activity {
        *phase = AgentPhase::ToolExecuting;
    }
    // Keep the completed model output ahead of the tool card, as it is in loaded history.
    flush_stream_to_timeline(ws, false, now);
    if !shows_tool_call(&ev.tool_name) {
        return;
    }
    let Some(stream) = ws.stream.as_ref() else {
        return;
    };
    let step_index = trace
        .step_index
        .or(stream.step_index)
        .unwrap_or(StepIndex::FIRST);
    let run_id = stream.run_id.clone();
    ws.timeline_mut().push(TimelineItem::ToolCallCard {
        id: TimelineItemId::next(),
        run_id,
        step_index,
        tool_call_id: ev.tool_call_id,
        tool_name: ev.tool_name,
        risk_level: ev.risk_level,
        args_summary: ev.args_summary,
        command: ev.command.map(Into::into),
        task: ev.task.map(Into::into),
        detail_output: None,
        status: ToolCardStatus::Running {
            started_at: Some(now),
            child: None,
        },
        collapsed: true,
    });
}

pub(super) fn on_tool_finished(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: ToolFinished,
    now: Instant,
) {
    if !shows_tool_call(&ev.tool_name) {
        return;
    }
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    for item in ws.timeline_mut().iter_mut().rev() {
        if let TimelineItem::ToolCallCard {
            tool_call_id,
            run_id,
            step_index,
            detail_output,
            status,
            collapsed,
            ..
        } = item
            && let ToolCardStatus::Running { started_at, child } = status
            && tool_call_id == &ev.tool_call_id
            && trace.run_id.as_ref().is_none_or(|id| id == run_id)
            && trace.step_index.is_none_or(|idx| idx == *step_index)
        {
            let output_summary = if ev.tool_name == "shell" {
                plain_shell_output(ev.output_summary)
            } else {
                ev.output_summary
            };
            let output_summary = if let Some(details) = detail_output.take() {
                format!("{details}\n\n{output_summary}")
            } else {
                output_summary
            };
            *detail_output = Some(output_summary.clone());
            if ev.report.is_some() {
                *collapsed = starts_collapsed(ev.report.as_deref());
            }
            let mut child = child.take();
            if let Some(progress) = child.as_mut()
                && is_delegate_tool(&ev.tool_name)
            {
                let outcome = if ev.success {
                    ChildOutcome::Completed
                } else if ev.error_code == Some(ModelErrorCode::ToolCancelled) {
                    ChildOutcome::Cancelled
                } else {
                    ChildOutcome::Failed
                };
                progress.settle(outcome, now);
            }
            *status = ToolCardStatus::Finished {
                success: ev.success,
                duration: started_at.map(|start| now.saturating_duration_since(start)),
                report: ev.report,
                output_summary,
                error_code: ev.error_code,
                advisory: ev.advisory,
                child,
            };
            return;
        }
    }
    // Preflight rejection, cancellation while queued, or a missed start event.
    if ev.report.is_some()
        && let Some(stream) = ws.stream.as_ref()
        && let (Some(run_id), Some(step_index)) = (&trace.run_id, trace.step_index)
        && &stream.run_id == run_id
        && stream.step_index.is_none_or(|step| step == step_index)
    {
        flush_stream_to_timeline(ws, false, now);
        ws.timeline_mut()
            .push(workspace_card(run_id, step_index, ev));
    }
}

pub(super) fn on_tool_exception(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: &ToolException,
) {
    if ev.tool_name != "shell" {
        return;
    }
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if let Some(stream) = ws.stream.as_ref()
        && (trace.run_id.as_ref().is_some_and(|id| id != &stream.run_id)
            || trace
                .step_index
                .zip(stream.step_index)
                .is_some_and(|(event, current)| event != current))
    {
        return;
    }
    for item in ws.timeline_mut().iter_mut().rev() {
        if let TimelineItem::ToolCallCard {
            tool_call_id,
            run_id,
            step_index,
            detail_output,
            ..
        } = item
            && tool_call_id == &ev.tool_call_id
            && trace.run_id.as_ref().is_none_or(|id| id == run_id)
            && trace.step_index.is_none_or(|idx| idx == *step_index)
        {
            *detail_output = Some(format!(
                "Watchdog observation for execution {}\n{}",
                ev.execution_id, ev.details
            ));
            return;
        }
    }
}

pub(in crate::state::handler::core) fn workspace_card(
    run_id: &RunId,
    step_index: StepIndex,
    ev: ToolFinished,
) -> TimelineItem {
    let pending = ev.error_code == Some(vela_protocol::ModelErrorCode::ToolPending);
    let collapsed = pending || starts_collapsed(ev.report.as_deref());
    TimelineItem::ToolCallCard {
        id: TimelineItemId::next(),
        run_id: run_id.clone(),
        step_index,
        tool_call_id: ev.tool_call_id,
        risk_level: if ev.tool_name == "files" {
            vela_protocol::ToolRiskLevel::ReadOnly
        } else {
            vela_protocol::ToolRiskLevel::Mutating
        },
        args_summary: vela_protocol::contracts::tool::summarize_tool_arguments(
            &ev.tool_name,
            &vela_protocol::JsonValue::Null,
        ),
        tool_name: ev.tool_name,
        command: None,
        task: None,
        detail_output: (!pending).then(|| ev.output_summary.clone()),
        status: if pending {
            ToolCardStatus::Running {
                started_at: None,
                child: None,
            }
        } else {
            ToolCardStatus::Finished {
                success: ev.success,
                duration: None,
                report: ev.report,
                output_summary: ev.output_summary,
                error_code: ev.error_code,
                advisory: ev.advisory,
                child: None,
            }
        },
        collapsed,
    }
}
