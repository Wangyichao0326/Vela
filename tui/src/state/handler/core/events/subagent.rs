//! Sub-agent progress and terminal approval cleanup reducers.

use std::time::Instant;

use vela_core::VelaEventKind;
use vela_protocol::contracts::tool::is_delegate_tool;
use vela_protocol::{
    FilesystemReport, FilesystemStats, ModelErrorCode, RunId, RunOutcome, SessionId, TraceContext,
};

use crate::state::handler::sync_active_approval_prompt;
use crate::state::store::sessions::shows_tool_call;
use crate::state::store::{
    AppStore, ChildActivityDetail, ChildActivityOutcome, ChildFileOperation, ChildOutcome,
    ChildPhase, ChildProgress, SessionActivity, SessionState, TimelineItem, ToolCardStatus,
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
    now: Instant,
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
            status,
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
            if started.parent_tool_call_id.as_ref() != Some(tool_call_id) {
                continue;
            }
            let ToolCardStatus::Running { child, .. } = status else {
                continue;
            };
            if child.is_some() {
                continue;
            }
            *child = Some(Box::new(ChildProgress::new(child_id.clone(), now)));
            return true;
        }
        if let Some(progress) = status.child_mut()
            && &progress.run_id == child_id
        {
            if !progress.is_running() {
                return false;
            }
            return update_child_event(progress, kind, now);
        }
    }
    false
}

fn update_child_event(progress: &mut ChildProgress, kind: VelaEventKind, now: Instant) -> bool {
    match kind {
        VelaEventKind::StepStarted(step) => progress.begin_step(step.step_index, now),
        VelaEventKind::ModelThinkingDelta(_) | VelaEventKind::ModelStreamReset(_) => {
            progress.switch_phase(ChildPhase::Thinking, now)
        }
        VelaEventKind::ModelTextDelta(_) => progress.switch_phase(ChildPhase::Writing, now),
        VelaEventKind::ModelWebSearch(_) => progress.switch_phase(ChildPhase::WebSearch, now),
        VelaEventKind::ToolStarted(tool) if shows_tool_call(&tool.tool_name) => {
            progress.start_tool(tool.tool_call_id, tool.tool_name, now)
        }
        VelaEventKind::ToolFinished(tool) => {
            let visible = shows_tool_call(&tool.tool_name);
            let detail = visible
                .then(|| child_tool_detail(&tool.tool_name, tool.report.as_deref()))
                .flatten();
            let outcome = if tool.success {
                ChildActivityOutcome::Succeeded
            } else if tool.error_code == Some(ModelErrorCode::ToolCancelled) {
                ChildActivityOutcome::Cancelled
            } else {
                ChildActivityOutcome::Failed
            };
            progress.finish_tool(
                &tool.tool_call_id,
                &tool.tool_name,
                detail,
                outcome,
                visible,
                now,
            )
        }
        VelaEventKind::StepFinished(step) => {
            let mut changed = progress.end_step();
            changed |= progress.record_settled_step(&step.usage);
            changed |= progress.switch_phase(ChildPhase::Running, now);
            changed
        }
        VelaEventKind::ModelToolCallDelta(_) => progress.switch_phase(ChildPhase::Running, now),
        _ => false,
    }
}

/// Extracts structured safe detail from workspace report facts only.
fn child_tool_detail(
    tool_name: &str,
    report: Option<&FilesystemReport>,
) -> Option<ChildActivityDetail> {
    match tool_name {
        "files" => match report? {
            FilesystemReport::Operations { ops } => {
                let ops = filesystem_ops_detail(ops);
                (!ops.is_empty()).then_some(ChildActivityDetail::Files(ops))
            }
            FilesystemReport::Edit { ops, failed_at, .. } => {
                Some(edit_detail(ops.len(), failed_at.is_some()))
            }
            FilesystemReport::WorkspaceAdded => Some(ChildActivityDetail::WorkspaceAdded),
            FilesystemReport::Failed => Some(ChildActivityDetail::Failed),
            FilesystemReport::Unknown => Some(ChildActivityDetail::Unknown),
            FilesystemReport::Resume { .. } => Some(ChildActivityDetail::Page),
        },
        "edit" => match report? {
            FilesystemReport::Edit { ops, failed_at, .. } => {
                Some(edit_detail(ops.len(), failed_at.is_some()))
            }
            FilesystemReport::Failed => Some(ChildActivityDetail::Failed),
            FilesystemReport::Unknown => Some(ChildActivityDetail::Unknown),
            _ => None,
        },
        _ => None,
    }
}

fn filesystem_ops_detail(ops: &[vela_protocol::FilesystemResult]) -> Vec<ChildFileOperation> {
    let mut counts = [0_u32; 4];
    for op in ops {
        let slot = match op.stats {
            FilesystemStats::Read { .. } => &mut counts[0],
            FilesystemStats::Search { .. } => &mut counts[1],
            FilesystemStats::List { .. } => &mut counts[2],
            FilesystemStats::Context { .. } => &mut counts[3],
        };
        *slot = slot.saturating_add(1);
    }
    let [read, search, list, context] = counts;
    let mut ops = Vec::new();
    if read > 0 {
        ops.push(ChildFileOperation::Read { count: read });
    }
    if search > 0 {
        ops.push(ChildFileOperation::Search { count: search });
    }
    if list > 0 {
        ops.push(ChildFileOperation::List { count: list });
    }
    if context > 0 {
        ops.push(ChildFileOperation::Context { count: context });
    }
    ops
}

fn edit_detail(count: usize, failed: bool) -> ChildActivityDetail {
    ChildActivityDetail::Edit {
        count: u32::try_from(count).unwrap_or(u32::MAX),
        failed,
    }
}

pub(super) fn on_child_run_terminal(
    store: &mut AppStore,
    session_id: &SessionId,
    run_id: &RunId,
    outcome: &RunOutcome,
    now: Instant,
) {
    let child_outcome = match outcome {
        RunOutcome::Completed { .. } => ChildOutcome::Completed,
        RunOutcome::Failed { .. } => ChildOutcome::Failed,
        RunOutcome::Cancelled { .. } => ChildOutcome::Cancelled,
    };
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    for item in ws.timeline_mut().iter_mut().rev() {
        if let TimelineItem::ToolCallCard {
            tool_name, status, ..
        } = item
            && is_delegate_tool(tool_name)
            && status.child().is_some_and(|child| &child.run_id == run_id)
        {
            if let Some(child) = status.child_mut() {
                child.settle(child_outcome, now);
            }
            break;
        }
    }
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
