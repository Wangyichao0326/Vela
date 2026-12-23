//! `ApprovalEvent`, `QueueEvent`, `SidebarEvent`, and `TimelineEvent` reducers.
//!
//! Each input region gets its own module; this one keeps the queue drain that
//! spans regions plus the re-exports the dispatch layer calls.

mod approval;
mod sidebar;
mod timeline;

pub(super) use approval::handle_approval;
pub(super) use sidebar::handle_sidebar;
pub(super) use timeline::handle_timeline;

use std::time::Instant;

use crate::contracts::QueueEvent;
use crate::state::effect::StateEffect;
use crate::state::store::AppStore;

use super::super::try_drain_next_queued_turn;

pub(super) fn handle_queue(
    store: &mut AppStore,
    event: QueueEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(session_id) = store.sessions.active_session_id.clone() else {
        return;
    };
    if store.ui_view.sidebar.pending.contains(&session_id) {
        return;
    }
    let Some(ws) = store.sessions.session_states.get_mut(&session_id) else {
        return;
    };
    match event {
        QueueEvent::ResumePaused => {
            ws.queue.paused = false;
            try_drain_next_queued_turn(store, &session_id, now, effects);
        }
        QueueEvent::ClearPaused => {
            ws.queue.pending.clear();
            ws.queue.paused = false;
        }
    }
}
