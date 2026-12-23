//! Confirmation and reconciliation for the current workspace's recycle bin.

use std::collections::HashSet;
use std::time::Instant;

use vela_protocol::SessionId;

use crate::contracts::{FocusArea, SidebarTab};
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::ui_view::{SessionDialog, SessionDialogTarget, TrashListStatus};
use crate::state::store::{ActiveOverlay, AppStore, ToastLevel};

use super::{push_toast, refresh_trash, remove_from_trash};

pub(in crate::state::handler) fn open_empty_trash(store: &mut AppStore) {
    let sidebar = &store.ui_view.sidebar;
    if !sidebar.can_empty_trash() {
        return;
    }
    let sessions: Vec<_> = sidebar
        .trash
        .entries
        .iter()
        .map(|meta| meta.session_id.clone())
        .collect();
    store.ui_view.focus = FocusArea::Sidebar;
    store.composer.completion = None;
    store.ui_view.overlay = Some(ActiveOverlay::SessionActions(SessionDialog {
        target: SessionDialogTarget::EmptyTrash { sessions },
        selected: 0,
    }));
}

pub(super) fn confirm_empty_trash(
    store: &mut AppStore,
    mut sessions: Vec<SessionId>,
    effects: &mut Vec<StateEffect>,
) {
    let sidebar = &mut store.ui_view.sidebar;
    if sidebar.tab != SidebarTab::Trash || sidebar.trash.status != TrashListStatus::Ready {
        return;
    }
    let current: HashSet<_> = sidebar
        .trash
        .entries
        .iter()
        .map(|meta| &meta.session_id)
        .collect();
    sessions.retain(|id| current.contains(id) && !sidebar.pending.contains(id));
    if !sessions.is_empty() {
        sidebar.pending.extend(sessions.iter().cloned());
        effects.push(StateEffect::EmptySessionTrash { sessions });
    }
}

pub(in crate::state::handler) fn apply_emptied_trash(
    store: &mut AppStore,
    outcomes: Vec<(SessionId, Result<(), String>)>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let mut removed = HashSet::new();
    let mut failed = 0;
    let mut first_error = None;
    for (id, outcome) in outcomes {
        store.ui_view.sidebar.pending.remove(&id);
        match outcome {
            Ok(()) => {
                removed.insert(id);
            }
            Err(error) => {
                failed += 1;
                first_error.get_or_insert(error);
            }
        }
    }
    remove_from_trash(store, |id| removed.contains(id), effects);
    if store.ui_view.sidebar.tab == SidebarTab::Trash
        && store.ui_view.sidebar.trash.status != TrashListStatus::Loading
    {
        refresh_trash(store, effects);
    }
    let count = removed.len().to_string();
    let (level, message) = if let Some(error) = first_error {
        (
            ToastLevel::Warn,
            UiText::with_args(
                "session-trash-clear-partial",
                [
                    ("count", count),
                    ("failed", failed.to_string()),
                    ("error", error),
                ],
            ),
        )
    } else {
        (
            ToastLevel::Info,
            UiText::with_args("session-trash-cleared", [("count", count)]),
        )
    };
    push_toast(store, level, message, now, effects);
}
