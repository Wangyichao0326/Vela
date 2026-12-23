//! Merge another terminal's catalog changes without resetting local work or drafts.

use super::super::{push_toast, session_actions};
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::{AppStore, SessionSyncStatus, ToastLevel};
use std::time::Instant;
use vela_protocol::SessionId;
use vela_protocol::contracts::session::SessionMeta;

pub(super) fn refresh(
    store: &mut AppStore,
    mut list: Vec<SessionMeta>,
    removed: Vec<SessionId>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    for id in removed {
        if !store.ui_view.sidebar.pending.contains(&id)
            && store
                .sessions
                .session_states
                .get(&id)
                .is_none_or(|s| !s.unsaved && s.activity.is_idle())
        {
            session_actions::remove_trashed_session(store, &id, effects);
        }
    }
    let cursor = store.ui_view.sidebar.selected_index;
    let selected = store
        .working_directory_sessions()
        .nth(cursor)
        .map(|s| s.session_id.clone());
    let mut notify = false;
    for meta in &list {
        let id = &meta.session_id;
        let Some(ws) = store.sessions.session_states.get_mut(id) else {
            continue;
        };
        if ws.activity.is_busy() || ws.active_run_metrics.is_some() || ws.unsaved {
            continue;
        }
        let active = store.sessions.active_session_id.as_ref() == Some(id);
        notify |= active && meta.busy_elsewhere && !ws.meta.busy_elsewhere;
        let changed =
            meta.next_seq != ws.meta.next_seq || meta.busy_elsewhere != ws.meta.busy_elsewhere;
        let was_peer = ws.meta.busy_elsewhere;
        ws.meta.clone_from(meta);
        if changed && ws.sync_status == SessionSyncStatus::Synced {
            if active {
                // Keep the view read-only until its final peer snapshot arrives.
                ws.meta.busy_elsewhere |= was_peer;
                ws.sync_status = SessionSyncStatus::Refreshing;
                effects.push(StateEffect::LoadSession {
                    session_id: id.clone(),
                });
            } else {
                ws.sync_status = SessionSyncStatus::SummaryOnly;
            }
        }
    }
    // Preserve a local draft or just-created session absent from the earlier query.
    let ids: std::collections::HashSet<_> = list.iter().map(|s| &s.session_id).collect();
    store
        .sessions
        .summaries
        .retain(|s| !ids.contains(&s.session_id));
    store.sessions.summaries.append(&mut list);
    store.ui_view.sidebar.selected_index = session_actions::index_for(
        store.working_directory_sessions(),
        selected.as_ref(),
        cursor,
    );
    if notify {
        push_toast(
            store,
            ToastLevel::Info,
            UiText::key("session-peer-active"),
            now,
            effects,
        );
    }
}
