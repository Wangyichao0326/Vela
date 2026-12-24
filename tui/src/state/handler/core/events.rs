//! `VelaEvent` streaming delta, tool lifecycle, approval, and run-terminal reducers.

use std::time::Instant;

use vela_core::{VelaEvent, VelaEventKind};
use vela_protocol::contracts::model::{ModelToolCallDelta, ModelWebSearch};
use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunFinished, StepFinished};
use vela_protocol::contracts::policy::{ApprovalRequired, PendingApprovalItem};
use vela_protocol::contracts::tool::{ToolException, ToolFinished, ToolStarted};
use vela_protocol::{ApprovalId, RunId, RunOutcome, SessionId, StepIndex, TraceContext};

use crate::contracts::TimelineItemId;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::local_exec::plain_shell_output;
use crate::state::store::sessions::{shows_tool_call, starts_collapsed};
use crate::state::store::{
    ActiveOverlay, ActiveStreamBuffer, AgentPhase, AppStore, ChildPhase, ChildProgress,
    DetailSource, DividerNotice, InFlightToolCall, NoticeLevel, SessionActivity, SessionState,
    TimelineItem, ToolCardStatus,
};

use super::super::command::push_system_notice;
use super::super::{track_change, try_drain_next_queued_turn};

pub(in crate::state::handler) fn handle_core_event(
    store: &mut AppStore,
    evt: VelaEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) -> bool {
    let Some(session_id) = evt.trace.effective_root_session_id() else {
        return false;
    };
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return false;
    };
    if is_child_event(&evt.trace, session_id)
        && !matches!(
            evt.kind,
            VelaEventKind::ApprovalRequired(_)
                | VelaEventKind::ApprovalWithdrawn(_)
                | VelaEventKind::RunFinished(_)
                | VelaEventKind::RunFailed(_)
                | VelaEventKind::RunCancelled(_)
        )
    {
        return update_child_progress(ws, &evt.trace, evt.kind);
    }

    match evt.kind {
        VelaEventKind::ModelThinkingDelta(e) => on_thinking_delta(ws, e.attempt, &e.delta, now),
        VelaEventKind::ModelTextDelta(e) => on_text_delta(ws, e.attempt, &e.delta),
        VelaEventKind::ModelCitations(e) => {
            current_stream(ws, &evt.trace, e.attempt).is_some_and(|stream| {
                stream.citations = e.citations;
                true
            })
        }
        VelaEventKind::ModelWebSearch(e) => on_web_search(ws, &evt.trace, e),
        VelaEventKind::ModelToolCallDelta(e) => on_tool_call_delta(ws, e),
        VelaEventKind::ModelStreamReset(e) => ws
            .stream
            .as_mut()
            .is_some_and(|stream| reset_stream(stream, e.next_attempt)),
        kind => track_change(store, |store| match kind {
            VelaEventKind::ApprovalRequired(e) => {
                on_approval_required(store, session_id, &evt.trace, e, now);
            }
            VelaEventKind::ApprovalWithdrawn(e) => {
                on_approval_withdrawn(store, session_id, &e.approval_id, now);
            }
            VelaEventKind::RunFinished(RunFinished { outcome })
            | VelaEventKind::RunFailed(RunFailed { outcome })
            | VelaEventKind::RunCancelled(RunCancelled { outcome }) => {
                on_run_terminal(store, &evt.trace, outcome, now, effects);
            }
            VelaEventKind::RunStarted(e) => {
                on_run_started(store, &e.root_session_id, e.run_id, now);
            }
            VelaEventKind::StepStarted(e) => {
                if let Some(ws) = store.sessions.session_states.get_mut(session_id) {
                    ws.unsaved = false;
                }
                store.sessions.remember_session(session_id);
                on_step_started(store, session_id, e.step_index, e.max_steps);
            }
            VelaEventKind::ToolStarted(e) => on_tool_started(store, session_id, &evt.trace, e, now),
            VelaEventKind::ToolFinished(e) => {
                on_tool_finished(store, session_id, &evt.trace, e, now);
            }
            VelaEventKind::ToolException(e) => {
                on_tool_exception(store, session_id, &evt.trace, &e);
            }
            VelaEventKind::ModelRequestFinished(e) => {
                on_model_request_finished(store, session_id, &evt.trace, &e);
            }
            VelaEventKind::StepFinished(e) => {
                on_step_finished(store, session_id, &evt.trace, e, now);
            }
            VelaEventKind::ModelThinkingDelta(_)
            | VelaEventKind::ModelTextDelta(_)
            | VelaEventKind::ModelCitations(_)
            | VelaEventKind::ModelWebSearch(_)
            | VelaEventKind::ModelToolCallDelta(_)
            | VelaEventKind::ModelStreamReset(_) => {}
        }),
    }
}

fn is_child_event(trace: &TraceContext, root_session_id: &SessionId) -> bool {
    trace.parent_run_id.is_some()
        || trace
            .session_id
            .as_ref()
            .is_some_and(|id| id != root_session_id)
}

/// Only update the matching parent card. Never route a child's stream or step usage
/// through the root reducers, even if the two runs reuse a tool call ID.
fn update_child_progress(ws: &mut SessionState, trace: &TraceContext, kind: VelaEventKind) -> bool {
    let (Some(parent), Some(child_id)) = (&trace.parent_run_id, &trace.run_id) else {
        return false;
    };
    let Some(stream) = ws.stream.as_ref().filter(|s| &s.run_id == parent) else {
        return false;
    };
    for item in ws.timeline.iter_mut().rev() {
        let TimelineItem::ToolCallCard {
            run_id,
            step_index,
            tool_call_id,
            tool_name,
            status: ToolCardStatus::Running { child, .. },
            ..
        } = item
        else {
            continue;
        };
        if run_id != parent
            || tool_name != "delegate_task"
            || stream.step_index.is_some_and(|idx| idx != *step_index)
        {
            continue;
        }
        if let VelaEventKind::RunStarted(started) = &kind {
            if started.parent_tool_call_id.as_ref() != Some(tool_call_id) || child.is_some() {
                continue;
            }
            *child = Some(ChildProgress {
                run_id: child_id.clone(),
                step_index: None,
                phase: ChildPhase::Running,
            });
            return true;
        }
        if let Some(progress) = child
            && &progress.run_id == child_id
        {
            return update_child_phase(progress, kind);
        }
    }
    false
}

fn update_child_phase(progress: &mut ChildProgress, kind: VelaEventKind) -> bool {
    let mut changed = false;
    let phase = match kind {
        VelaEventKind::StepStarted(step) => {
            changed = progress.step_index != Some(step.step_index);
            progress.step_index = Some(step.step_index);
            ChildPhase::Thinking
        }
        VelaEventKind::ModelThinkingDelta(_) | VelaEventKind::ModelStreamReset(_) => {
            ChildPhase::Thinking
        }
        VelaEventKind::ModelTextDelta(_) => ChildPhase::Writing,
        VelaEventKind::ModelWebSearch(_) => ChildPhase::WebSearch,
        VelaEventKind::ToolStarted(tool) if shows_tool_call(&tool.tool_name) => {
            ChildPhase::Tool(tool.tool_name)
        }
        VelaEventKind::ToolFinished(_)
        | VelaEventKind::StepFinished(_)
        | VelaEventKind::ModelToolCallDelta(_) => ChildPhase::Running,
        _ => return false,
    };
    changed |= progress.phase != phase;
    progress.phase = phase;
    changed
}

fn on_run_started(store: &mut AppStore, session_id: &SessionId, run_id: RunId, now: Instant) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    ws.bind_run_metrics(&run_id, now);
    if matches!(&ws.activity,
        SessionActivity::AgentRunning { run_id: active, .. }
        | SessionActivity::WaitingApproval { run_id: active, .. }
        if active == &run_id)
    {
        ws.stream
            .get_or_insert_with(|| ActiveStreamBuffer::new(run_id));
        return;
    }
    ws.divider_notice = None;
    ws.queued_approvals.clear();
    ws.activity = SessionActivity::AgentRunning {
        run_id: run_id.clone(),
        step_index: None,
        max_steps: None,
        phase: AgentPhase::Thinking,
    };
    ws.stream = Some(ActiveStreamBuffer::new(run_id));
}

fn on_step_started(store: &mut AppStore, session_id: &SessionId, idx: StepIndex, ceiling: u32) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if let SessionActivity::AgentRunning {
        step_index,
        max_steps,
        phase,
        ..
    } = &mut ws.activity
    {
        *step_index = Some(idx);
        *max_steps = Some(ceiling);
        *phase = AgentPhase::Thinking;
    }
    if let Some(stream) = ws.stream.as_mut() {
        stream.reset_for_attempt(1);
        stream.step_index = Some(idx);
    }
}

fn on_thinking_delta(ws: &mut SessionState, attempt: u32, delta: &str, now: Instant) -> bool {
    let mut changed = update_agent_phase(&mut ws.activity, AgentPhase::Thinking);
    if let Some(stream) = ws.stream.as_mut()
        && attempt >= stream.attempt
    {
        changed |= stream.thinking_started_at.is_none() || !delta.is_empty();
        stream.thinking_started_at.get_or_insert(now);
        stream.thinking_text.push_str(delta);
    }
    changed
}

fn on_text_delta(ws: &mut SessionState, attempt: u32, delta: &str) -> bool {
    let mut changed = update_agent_phase(&mut ws.activity, AgentPhase::Streaming);
    if let Some(stream) = ws.stream.as_mut()
        && attempt >= stream.attempt
    {
        changed |= !delta.is_empty();
        stream.assistant_text.push_str(delta);
    }
    changed
}

fn update_agent_phase(activity: &mut SessionActivity, next_phase: AgentPhase) -> bool {
    if let SessionActivity::AgentRunning { phase, .. } = activity {
        let changed = *phase != next_phase;
        *phase = next_phase;
        return changed;
    }
    false
}

fn reset_stream(stream: &mut ActiveStreamBuffer, next_attempt: u32) -> bool {
    let changed = stream.attempt != next_attempt
        || stream.thinking_started_at.is_some()
        || !stream.thinking_text.is_empty()
        || !stream.assistant_text.is_empty()
        || !stream.citations.is_empty()
        || !stream.web_searches.is_empty()
        || !stream.tool_calls_in_flight.is_empty();
    stream.reset_for_attempt(next_attempt);
    changed
}

fn current_stream<'a>(
    ws: &'a mut SessionState,
    trace: &TraceContext,
    attempt: u32,
) -> Option<&'a mut ActiveStreamBuffer> {
    ws.stream.as_mut().filter(|stream| {
        attempt >= stream.attempt
            && trace.run_id.as_ref().is_none_or(|id| id == &stream.run_id)
            && trace
                .step_index
                .zip(stream.step_index)
                .is_none_or(|(event, current)| event == current)
    })
}

fn on_web_search(ws: &mut SessionState, trace: &TraceContext, event: ModelWebSearch) -> bool {
    let Some(stream) = current_stream(ws, trace, event.attempt) else {
        return false;
    };
    if let Some(call) = stream
        .web_searches
        .iter_mut()
        .find(|c| c.id == event.call.id)
    {
        if *call == event.call {
            return false;
        }
        *call = event.call;
    } else {
        stream.web_searches.push(event.call);
    }
    true
}

fn on_tool_call_delta(ws: &mut SessionState, ev: ModelToolCallDelta) -> bool {
    let Some(stream) = ws.stream.as_mut() else {
        return false;
    };
    if ev.attempt < stream.attempt {
        return false;
    }
    if let Some(existing) = stream
        .tool_calls_in_flight
        .iter_mut()
        .find(|tc| tc.index == ev.index)
    {
        let mut changed = !ev.arguments_delta.is_empty();
        if ev.tool_call_id.is_some() && existing.tool_call_id != ev.tool_call_id {
            existing.tool_call_id = ev.tool_call_id;
            changed = true;
        }
        if ev.tool_name.is_some() && existing.tool_name != ev.tool_name {
            existing.tool_name = ev.tool_name;
            changed = true;
        }
        existing.arguments_buf.push_str(&ev.arguments_delta);
        return changed;
    }
    stream.tool_calls_in_flight.push(InFlightToolCall {
        index: ev.index,
        tool_call_id: ev.tool_call_id,
        tool_name: ev.tool_name,
        arguments_buf: ev.arguments_delta,
    });
    true
}

fn on_approval_required(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: ApprovalRequired,
    now: Instant,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    let approval_run_id = trace
        .run_id
        .clone()
        .or_else(|| ws.stream.as_ref().map(|s| s.run_id.clone()))
        .or_else(|| match &ws.activity {
            SessionActivity::AgentRunning { run_id, .. } => Some(run_id.clone()),
            _ => None,
        });
    let Some(approval_run_id) = approval_run_id else {
        return;
    };
    let run_id = trace
        .parent_run_id
        .as_ref()
        .unwrap_or(&approval_run_id)
        .clone();
    let approval = PendingApprovalItem {
        approval_id: ev.approval_id,
        session_id: trace
            .session_id
            .clone()
            .unwrap_or_else(|| session_id.clone()),
        run_id: approval_run_id,
        tool_call_id: ev.tool_call_id,
        tool_name: ev.tool_name,
        risk_level: ev.risk_level,
        reason: ev.reason,
        args_summary: ev.args_summary,
        suggested_scopes: ev.suggested_scopes,
    };
    let step_index = match &ws.activity {
        SessionActivity::WaitingApproval {
            run_id: active,
            approval: current,
            ..
        } if active == &run_id => {
            if current.approval_id != approval.approval_id
                && !ws
                    .queued_approvals
                    .iter()
                    .any(|queued| queued.approval_id == approval.approval_id)
            {
                ws.queued_approvals.push_back(approval);
            }
            return;
        }
        SessionActivity::AgentRunning {
            run_id: active,
            step_index,
            ..
        } if active == &run_id => {
            if trace.parent_run_id.is_some() {
                *step_index
            } else {
                trace.step_index.or(*step_index)
            }
        }
        SessionActivity::Idle if trace.parent_run_id.is_none() => trace.step_index,
        _ => return,
    };
    ws.activity = SessionActivity::WaitingApproval {
        run_id,
        step_index,
        approval,
    };
    ws.sync_approval_pause(now);
    if store.sessions.active_session_id.as_ref() == Some(session_id) {
        store.composer.stash_for_approval();
        super::super::sync_active_approval_prompt(store);
    }
}

fn on_approval_withdrawn(
    store: &mut AppStore,
    session_id: &SessionId,
    approval_id: &ApprovalId,
    now: Instant,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    ws.queued_approvals
        .retain(|approval| &approval.approval_id != approval_id);
    if matches!(&ws.activity, SessionActivity::WaitingApproval { approval, .. }
        if &approval.approval_id == approval_id)
    {
        let unlocked = ws.advance_approval();
        ws.sync_approval_pause(now);
        if store.sessions.active_session_id.as_ref() == Some(session_id) {
            if unlocked {
                store.composer.restore_after_approval();
            }
            if matches!(
                &store.ui_view.overlay,
                Some(ActiveOverlay::DetailPreview {
                    source: DetailSource::PendingApproval { .. },
                    ..
                })
            ) {
                store.ui_view.overlay = None;
            }
            super::super::sync_active_approval_prompt(store);
        }
    }
}

fn on_child_run_terminal(
    store: &mut AppStore,
    session_id: &SessionId,
    run_id: &RunId,
    now: Instant,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    ws.queued_approvals
        .retain(|approval| &approval.run_id != run_id);
    if matches!(&ws.activity, SessionActivity::WaitingApproval { approval, .. }
        if &approval.run_id == run_id)
    {
        let unlocked = ws.advance_approval();
        ws.sync_approval_pause(now);
        if unlocked && store.sessions.active_session_id.as_ref() == Some(session_id) {
            store.composer.restore_after_approval();
        }
    }
    if store.sessions.active_session_id.as_ref() == Some(session_id) {
        super::super::sync_active_approval_prompt(store);
    }
}

fn on_tool_started(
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
    ws.timeline.push(TimelineItem::ToolCallCard {
        id: TimelineItemId::next(),
        run_id: stream.run_id.clone(),
        step_index,
        tool_call_id: ev.tool_call_id,
        tool_name: ev.tool_name,
        risk_level: ev.risk_level,
        args_summary: ev.args_summary,
        command: ev.command.map(Into::into),
        detail_output: None,
        status: ToolCardStatus::Running {
            started_at: Some(now),
            child: None,
        },
        collapsed: true,
    });
}

fn on_tool_finished(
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
    for item in ws.timeline.iter_mut().rev() {
        if let TimelineItem::ToolCallCard {
            tool_call_id,
            run_id,
            step_index,
            detail_output,
            status,
            collapsed,
            ..
        } = item
            && let ToolCardStatus::Running { started_at, .. } = status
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
            *status = ToolCardStatus::Finished {
                success: ev.success,
                duration: started_at.map(|start| now.saturating_duration_since(start)),
                report: ev.report,
                output_summary,
                error_code: ev.error_code,
                advisory: ev.advisory,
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
        ws.timeline.push(workspace_card(run_id, step_index, ev));
    }
}

fn on_tool_exception(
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
    for item in ws.timeline.iter_mut().rev() {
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

pub(super) fn workspace_card(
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
            }
        },
        collapsed,
    }
}

fn on_model_request_finished(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: &vela_protocol::contracts::model::ModelRequestFinished,
) {
    if let Some(ws) = store.sessions.session_states.get_mut(session_id) {
        ws.record_model_request(trace.run_id.as_ref(), ev);
    }
}

fn on_step_finished(
    store: &mut AppStore,
    session_id: &SessionId,
    trace: &TraceContext,
    ev: StepFinished,
    now: Instant,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    flush_stream_to_timeline(ws, false, now);
    ws.usage.last_step = Some(ev.usage);
    ws.usage.cumulative.accumulate(&ev.usage);
    ws.record_step_usage(trace.run_id.as_ref(), &ev.usage);
}

fn on_run_terminal(
    store: &mut AppStore,
    trace: &TraceContext,
    outcome: RunOutcome,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some((session_id, run_id)) = trace.effective_root_session_id().zip(trace.run_id.as_ref())
    else {
        return;
    };
    if is_child_event(trace, session_id) {
        on_child_run_terminal(store, session_id, run_id, now);
        return;
    }
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if !matches!(&ws.activity,
        SessionActivity::AgentRunning { run_id: active, .. }
        | SessionActivity::WaitingApproval { run_id: active, .. }
        if active == run_id)
    {
        return;
    }
    let truncated = matches!(
        outcome,
        RunOutcome::Completed {
            truncated: true,
            ..
        }
    );
    flush_stream_to_timeline(ws, truncated, now);
    let metrics = ws.finish_run_metrics(run_id, now);
    ws.stream = None;
    ws.activity = SessionActivity::Idle;
    ws.queued_approvals.clear();
    match outcome {
        RunOutcome::Completed { .. } => {
            if let Some(metrics) = metrics {
                ws.timeline.push(TimelineItem::RunMetrics {
                    id: TimelineItemId::next(),
                    run_id: run_id.clone(),
                    metrics,
                });
            }
        }
        RunOutcome::Failed { error, .. } => {
            let msg = UiText::with_args("run-failed-detail", [("error", error.to_string())]);
            push_system_notice(ws, NoticeLevel::Error, msg);
            ws.divider_notice = Some(DividerNotice::Error { at: now });
        }
        RunOutcome::Cancelled { .. } => {
            push_system_notice(ws, NoticeLevel::Info, UiText::key("run-interrupted"));
            ws.divider_notice = Some(DividerNotice::Cancelled { at: now });
        }
    }
    if store.sessions.active_session_id.as_ref() == Some(session_id) {
        store.composer.restore_after_approval();
    }
    try_drain_next_queued_turn(store, session_id, now, effects);
    // Agent tool calls edit files, so the footer branch badge may be stale now.
    store.repo.invalidate();
}

fn flush_stream_to_timeline(ws: &mut SessionState, truncated: bool, now: Instant) {
    let Some(stream) = ws.stream.as_mut() else {
        return;
    };
    let step_index = stream.step_index.unwrap_or(StepIndex::FIRST);
    if !stream.thinking_text.is_empty() {
        let duration_ms = stream.thinking_started_at.map(|start| {
            u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
        });
        ws.timeline.push(TimelineItem::ThinkingBlock {
            id: TimelineItemId::next(),
            run_id: stream.run_id.clone(),
            step_index,
            text: std::mem::take(&mut stream.thinking_text),
            duration_ms,
            collapsed: true,
        });
    }
    stream.thinking_started_at = None;
    if !stream.web_searches.is_empty() {
        ws.timeline.push(TimelineItem::web_search(
            &stream.run_id,
            std::mem::take(&mut stream.web_searches),
        ));
    }
    if !stream.assistant_text.is_empty() || !stream.citations.is_empty() {
        ws.timeline.push(TimelineItem::AssistantTurn {
            id: std::mem::replace(&mut stream.assistant_id, TimelineItemId::next()),
            run_id: stream.run_id.clone(),
            step_index,
            text: std::mem::take(&mut stream.assistant_text),
            citations: std::mem::take(&mut stream.citations),
            truncated,
        });
    }
    stream.tool_calls_in_flight.clear();
}
