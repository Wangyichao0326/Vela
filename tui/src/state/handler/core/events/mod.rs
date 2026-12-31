//! `VelaEvent` streaming delta, tool lifecycle, approval, and run-terminal reducers.

mod approval;
mod stream;
mod subagent;
mod tools;

use std::time::Instant;

use vela_core::{VelaEvent, VelaEventKind};
use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunFinished, StepFinished};
use vela_protocol::{RunId, RunOutcome, SessionId, StepIndex, TraceContext};

use crate::contracts::TimelineItemId;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::handler::command::push_system_notice;
use crate::state::handler::{track_change, try_drain_next_queued_turn};
use crate::state::store::{
    ActiveStreamBuffer, AgentPhase, AppStore, DividerNotice, NoticeLevel, SessionActivity,
    TimelineItem,
};

use approval::{on_approval_required, on_approval_withdrawn};
use stream::{
    current_stream, flush_stream_to_timeline, on_text_delta, on_thinking_delta, on_tool_call_delta,
    on_web_search, reset_stream,
};
use subagent::{is_child_event, on_child_run_terminal, update_child_progress};
pub(super) use tools::workspace_card;
use tools::{on_tool_exception, on_tool_finished, on_tool_started};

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
        if let VelaEventKind::ModelRequestFinished(e) = &evt.kind {
            ws.record_child_model_request(evt.trace.parent_run_id.as_ref(), e);
            return false;
        }
        return update_child_progress(ws, &evt.trace, evt.kind, now);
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
        on_child_run_terminal(store, session_id, run_id, &outcome, now);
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
                ws.timeline_mut().push(TimelineItem::RunMetrics {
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
