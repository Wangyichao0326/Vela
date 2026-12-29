//! Approval request and withdrawal reducers.

use std::time::Instant;

use vela_protocol::contracts::policy::{ApprovalRequired, PendingApprovalItem};
use vela_protocol::{ApprovalId, SessionId, TraceContext};

use crate::state::handler::sync_active_approval_prompt;
use crate::state::store::{ActiveOverlay, AppStore, DetailSource, SessionActivity};

pub(super) fn on_approval_required(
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
        sync_active_approval_prompt(store);
    }
}

pub(super) fn on_approval_withdrawn(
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
            sync_active_approval_prompt(store);
        }
    }
}
