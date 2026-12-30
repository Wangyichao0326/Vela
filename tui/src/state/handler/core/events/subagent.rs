//! Sub-agent progress and terminal approval cleanup reducers.

use std::time::Instant;

use vela_core::VelaEventKind;
use vela_protocol::contracts::tool::is_delegate_tool;
use vela_protocol::{RunId, SessionId, TraceContext};

use crate::state::handler::sync_active_approval_prompt;
use crate::state::store::sessions::shows_tool_call;
use crate::state::store::{
    AppStore, ChildPhase, ChildProgress, SessionActivity, SessionState, TimelineItem,
    ToolCardStatus,
};

pub(super) fn is_child_event(trace: &TraceContext, root_session_id: &SessionId) -> bool {
    trace.parent_run_id.is_some()
        || trace
            .session_id
            .as_ref()
            .is_some_and(|id| id != root_session_id)
}

/// Only update the matching parent card. Never route a child's stream or step usage
/// through the root reducers, even if the two runs reuse a tool call ID.
pub(super) fn update_child_progress(
    ws: &mut SessionState,
    trace: &TraceContext,
    kind: VelaEventKind,
) -> bool {
    let (Some(parent), Some(child_id)) = (&trace.parent_run_id, &trace.run_id) else {
        return false;
    };
    let Some(step_index) = ws
        .stream
        .as_ref()
        .filter(|s| &s.run_id == parent)
        .map(|s| s.step_index)
    else {
        return false;
    };
    for item in ws.timeline_mut().iter_mut().rev() {
        let TimelineItem::ToolCallCard {
            run_id,
            step_index: card_step_index,
            tool_call_id,
            tool_name,
            status: ToolCardStatus::Running { child, .. },
            ..
        } = item
        else {
            continue;
        };
        if run_id != parent
            || !is_delegate_tool(tool_name)
            || step_index.is_some_and(|idx| idx != *card_step_index)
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

pub(super) fn on_child_run_terminal(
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
        sync_active_approval_prompt(store);
    }
}
