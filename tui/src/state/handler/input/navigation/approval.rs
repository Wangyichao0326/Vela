//! approval input region reducers.

use std::time::Instant;

use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::{ApprovalDecision, SessionId};

use crate::contracts::ApprovalEvent;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::{
    ActiveOverlay, AppStore, ApprovalChoice, ApprovalPromptState, DetailSource, SessionActivity,
    format_approval_scope,
};

use super::super::super::sync_active_approval_prompt;
use super::super::wrap_index;

struct ApprovalTarget {
    session_id: SessionId,
    approval: PendingApprovalItem,
}

pub(in crate::state::handler::input) fn handle_approval(
    store: &mut AppStore,
    event: ApprovalEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(session_id) = store.sessions.active_session_id.clone() else {
        return;
    };
    let Some(approval) = store
        .sessions
        .session_states
        .get(&session_id)
        .and_then(|ws| match &ws.activity {
            SessionActivity::WaitingApproval { approval, .. } => Some(approval.clone()),
            _ => None,
        })
    else {
        return;
    };

    let target = ApprovalTarget {
        session_id,
        approval,
    };
    match event {
        ApprovalEvent::AllowOnce => {
            submit_approval_decision(store, target, ApprovalDecision::AllowOnce, now, effects);
        }
        ApprovalEvent::Deny => {
            submit_approval_decision(
                store,
                target,
                ApprovalDecision::Deny { reason: None },
                now,
                effects,
            );
        }
        ApprovalEvent::AllowForSession => {
            let Some(scope) = target.approval.suggested_scopes.first().cloned() else {
                return;
            };
            submit_approval_decision(
                store,
                target,
                ApprovalDecision::AllowForSession { scope },
                now,
                effects,
            );
        }
        ApprovalEvent::InspectDetail => open_approval_detail(store, &target.approval),
        ApprovalEvent::SelectPrev | ApprovalEvent::SelectNext => {
            let delta = if event == ApprovalEvent::SelectPrev {
                -1
            } else {
                1
            };
            let choices =
                ApprovalPromptState::choices(!target.approval.suggested_scopes.is_empty());
            store
                .ui_view
                .approval_prompt
                .sync_for(Some(&target.approval));
            store.ui_view.approval_prompt.selected =
                wrap_index(store.ui_view.approval_prompt.selected, choices.len(), delta);
        }
        ApprovalEvent::ConfirmSelected => {
            confirm_selected_approval(store, &target.approval, now, effects);
        }
        _ => handle_approval_note_event(store, target, event, now, effects),
    }
}

fn confirm_selected_approval(
    store: &mut AppStore,
    approval: &PendingApprovalItem,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let choices = ApprovalPromptState::choices(!approval.suggested_scopes.is_empty());
    let idx = store.ui_view.approval_prompt.resolved_selected(approval);
    let Some(&choice) = choices.get(idx) else {
        return;
    };
    let ev = match choice {
        ApprovalChoice::AllowOnce => ApprovalEvent::AllowOnce,
        ApprovalChoice::AllowForSession => ApprovalEvent::AllowForSession,
        ApprovalChoice::Deny => ApprovalEvent::Deny,
        ApprovalChoice::DenyWithNote => ApprovalEvent::BeginDenyNote,
        ApprovalChoice::InspectDetail => ApprovalEvent::InspectDetail,
    };
    handle_approval(store, ev, now, effects);
}

fn handle_approval_note_event(
    store: &mut AppStore,
    target: ApprovalTarget,
    event: ApprovalEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if event == ApprovalEvent::BeginDenyNote {
        if matches!(
            store.ui_view.overlay,
            Some(ActiveOverlay::DetailPreview {
                source: DetailSource::PendingApproval { .. },
                ..
            })
        ) {
            store.ui_view.overlay = None;
        }
        store
            .ui_view
            .approval_prompt
            .sync_for(Some(&target.approval));
        store.ui_view.approval_prompt.editing_note = true;
        store.ui_view.approval_prompt.note_buffer.clear();
        return;
    }

    if !store
        .ui_view
        .approval_prompt
        .is_editing_note_for(&target.approval)
    {
        return;
    }

    match event {
        ApprovalEvent::NoteChar(ch) => store.ui_view.approval_prompt.note_buffer.insert_char(ch),
        ApprovalEvent::NoteBackspace => {
            let _ = store.ui_view.approval_prompt.note_buffer.backspace();
        }
        ApprovalEvent::NoteDelete => {
            let _ = store.ui_view.approval_prompt.note_buffer.delete();
        }
        ApprovalEvent::NoteCursor { left } => {
            let buf = &mut store.ui_view.approval_prompt.note_buffer;
            let _ = if left {
                buf.move_left()
            } else {
                buf.move_right()
            };
        }
        ApprovalEvent::NoteEdge { start } => {
            let buf = &mut store.ui_view.approval_prompt.note_buffer;
            let _ = if start {
                buf.move_line_start()
            } else {
                buf.move_line_end()
            };
        }
        ApprovalEvent::CancelDenyNote => {
            store.ui_view.approval_prompt.editing_note = false;
            store.ui_view.approval_prompt.note_buffer.clear();
        }
        ApprovalEvent::SubmitDenyNote => {
            let trimmed = store
                .ui_view
                .approval_prompt
                .note_buffer
                .as_str()
                .trim()
                .to_owned();
            let reason = (!trimmed.is_empty()).then_some(trimmed);
            submit_approval_decision(
                store,
                target,
                ApprovalDecision::Deny { reason },
                now,
                effects,
            );
        }
        _ => {}
    }
}

fn submit_approval_decision(
    store: &mut AppStore,
    target: ApprovalTarget,
    decision: ApprovalDecision,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let ApprovalTarget {
        session_id,
        approval,
    } = target;
    let Some(ws) = store.sessions.session_states.get_mut(&session_id) else {
        return;
    };
    let unlocked = ws.advance_approval();
    ws.sync_approval_pause(now);
    if unlocked {
        store.composer.restore_after_approval();
    }
    if matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::DetailPreview {
            source: DetailSource::PendingApproval { .. },
            ..
        })
    ) {
        store.ui_view.overlay = None;
    }
    sync_active_approval_prompt(store);
    effects.push(StateEffect::SubmitApproval {
        session_id,
        approval_id: approval.approval_id,
        decision,
    });
}

fn open_approval_detail(store: &mut AppStore, approval: &PendingApprovalItem) {
    let scope = approval
        .suggested_scopes
        .first()
        .map_or_else(|| "-".to_owned(), format_approval_scope);
    store.ui_view.overlay = Some(ActiveOverlay::DetailPreview {
        title: UiText::with_args("detail-approval-title", [("tool", &approval.tool_name)]),
        source: DetailSource::PendingApproval {
            tool_name: approval.tool_name.clone(),
        },
        content: UiText::with_args(
            "detail-approval-body",
            [
                ("risk", format!("{:?}", approval.risk_level)),
                ("reason", approval.reason.clone()),
                ("scope", scope),
                ("args", approval.args_summary.clone()),
            ],
        ),
        scroll_offset: 0,
    });
}
