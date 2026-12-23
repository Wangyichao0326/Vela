//! Sidebar session actions and recycle-bin catalog updates.

mod empty_trash;

use std::cmp::Reverse;
use std::time::Instant;

use vela_protocol::SessionId;
use vela_protocol::contracts::session::SessionMeta;

use crate::contracts::{FocusArea, OverlayEvent, SessionChoice, SidebarTab};
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::ui_view::{
    SessionDialog, SessionDialogMode, SessionDialogTarget, TrashListStatus, TrashSidebar,
};
use crate::state::store::{
    ActiveOverlay, AppStore, SceneState, ToastLevel, same_working_directory,
};

use super::{push_toast, reveal_sidebar_cursor};
pub(super) use empty_trash::{apply_emptied_trash, open_empty_trash};

pub(super) fn select_tab(store: &mut AppStore, tab: SidebarTab, effects: &mut Vec<StateEffect>) {
    if !store.ui_view.sidebar.open {
        return;
    }
    store.ui_view.focus = FocusArea::Sidebar;
    store.composer.completion = None;
    let sidebar = &mut store.ui_view.sidebar;
    if sidebar.tab != tab || sidebar.trash.status == TrashListStatus::Failed {
        sidebar.tab = tab;
        if tab == SidebarTab::Trash {
            refresh_trash(store, effects);
        }
    }
    reveal_sidebar_cursor(store);
}

fn refresh_trash(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    let trash = &mut store.ui_view.sidebar.trash;
    trash.request_id += 1;
    trash.status = TrashListStatus::Loading;
    effects.push(StateEffect::ListTrashedSessions {
        request_id: trash.request_id,
    });
}

pub(super) fn reset_workspace_scope(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    let sidebar = &mut store.ui_view.sidebar;
    sidebar.selected_index = 0;
    sidebar.scroll_offset = 0;
    sidebar.trash = TrashSidebar {
        request_id: sidebar.trash.request_id,
        ..TrashSidebar::default()
    };
    if matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::SessionActions(_))
    ) {
        store.ui_view.overlay = None;
    }
    if sidebar.open && sidebar.tab == SidebarTab::Trash {
        refresh_trash(store, effects);
    }
}

pub(super) fn apply_trash_list(
    store: &mut AppStore,
    request_id: u64,
    mut outcome: Result<Vec<SessionMeta>, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let trash = &store.ui_view.sidebar.trash;
    if trash.request_id != request_id || trash.status != TrashListStatus::Loading {
        return;
    }
    if let Ok(entries) = &mut outcome {
        let root = store.effective_working_directory();
        entries.retain(|meta| same_working_directory(&meta.working_directory, root));
    }
    let trash = &mut store.ui_view.sidebar.trash;
    match outcome {
        Ok(mut entries) => {
            let selected = trash
                .entries
                .get(trash.selected_index)
                .map(|meta| &meta.session_id);
            entries.sort_by_key(|meta| Reverse(meta.deleted_at));
            trash.selected_index = index_for(&entries, selected, trash.selected_index);
            trash.entries = entries;
            trash.status = TrashListStatus::Ready;
            reveal_trash_cursor(store);
        }
        Err(error) => {
            trash.status = TrashListStatus::Failed;
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("session-trash-load-failed", [("error", error)]),
                now,
                effects,
            );
        }
    }
}

fn open_confirmation(store: &mut AppStore, session_id: SessionId, mode: SessionDialogMode) {
    store.ui_view.focus = FocusArea::Sidebar;
    store.composer.completion = None;
    store.ui_view.overlay = Some(ActiveOverlay::SessionActions(SessionDialog {
        target: SessionDialogTarget::Single { session_id, mode },
        selected: 0,
    }));
}

pub(super) fn use_selected(
    store: &mut AppStore,
    choice: SessionChoice,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let sidebar = &store.ui_view.sidebar;
    if !sidebar.open {
        return;
    }
    let Some(meta) = sidebar.selected_session(store) else {
        return;
    };
    apply_choice(store, choice, meta.session_id.clone(), now, effects);
}

pub(super) fn handle_dialog(
    store: &mut AppStore,
    event: OverlayEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(ActiveOverlay::SessionActions(dialog)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let choices = dialog.choices();
    let choice = match event {
        OverlayEvent::Close => Some(SessionChoice::Cancel),
        OverlayEvent::Confirm => choices.get(dialog.selected).copied(),
        OverlayEvent::SessionChoice(id, choice)
            if choices.contains(&choice)
                && matches!(&dialog.target, SessionDialogTarget::Single { session_id, .. } if session_id == &id) =>
        {
            Some(choice)
        }
        OverlayEvent::EmptyTrashChoice(choice)
            if choices.contains(&choice)
                && matches!(&dialog.target, SessionDialogTarget::EmptyTrash { .. }) =>
        {
            Some(choice)
        }
        OverlayEvent::SelectPrev
        | OverlayEvent::Cursor { left: true }
        | OverlayEvent::Tab { backward: true } => {
            dialog.selected = (dialog.selected + choices.len() - 1) % choices.len();
            None
        }
        OverlayEvent::SelectNext
        | OverlayEvent::Cursor { left: false }
        | OverlayEvent::Tab { backward: false } => {
            dialog.selected = (dialog.selected + 1) % choices.len();
            None
        }
        _ => None,
    };
    if let Some(choice) = choice
        && let Some(ActiveOverlay::SessionActions(dialog)) = store.ui_view.overlay.take()
    {
        match dialog.target {
            SessionDialogTarget::Single { session_id, .. } => {
                apply_choice(store, choice, session_id, now, effects);
            }
            SessionDialogTarget::EmptyTrash { sessions } if choice == SessionChoice::EmptyTrash => {
                empty_trash::confirm_empty_trash(store, sessions, effects);
            }
            SessionDialogTarget::EmptyTrash { .. } => {}
        }
    }
}

fn apply_choice(
    store: &mut AppStore,
    choice: SessionChoice,
    session_id: SessionId,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let sidebar = &store.ui_view.sidebar;
    if sidebar.pending.contains(&session_id) {
        return;
    }
    let effect = match choice {
        SessionChoice::Cancel | SessionChoice::EmptyTrash => return,
        SessionChoice::RequestPurge => {
            open_confirmation(store, session_id, SessionDialogMode::Purge);
            return;
        }
        SessionChoice::Trash | SessionChoice::Discard => {
            if store
                .sessions
                .session_states
                .get(&session_id)
                .is_some_and(|ws| ws.activity.is_busy())
            {
                push_toast(
                    store,
                    ToastLevel::Warn,
                    UiText::key("session-trash-busy"),
                    now,
                    effects,
                );
                return;
            }
            if choice == SessionChoice::Trash
                && store
                    .sessions
                    .session_states
                    .get(&session_id)
                    .is_some_and(|ws| ws.unsaved)
            {
                open_confirmation(store, session_id, SessionDialogMode::Discard);
                return;
            }
            StateEffect::TrashSession {
                session_id: session_id.clone(),
            }
        }
        SessionChoice::Restore | SessionChoice::Purge => {
            if !sidebar
                .trash
                .entries
                .iter()
                .any(|meta| meta.session_id == session_id)
            {
                return;
            }
            match choice {
                SessionChoice::Restore => StateEffect::RestoreSession {
                    session_id: session_id.clone(),
                },
                _ => StateEffect::PurgeSession {
                    session_id: session_id.clone(),
                },
            }
        }
    };
    store.ui_view.sidebar.pending.insert(session_id);
    effects.push(effect);
}

pub(super) fn apply_trashed(
    store: &mut AppStore,
    session_id: &SessionId,
    outcome: Result<(), UiText>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    store.ui_view.sidebar.pending.remove(session_id);
    if let Err(message) = outcome {
        push_toast(store, ToastLevel::Error, message, now, effects);
        return;
    }
    let unsaved = store
        .sessions
        .session_states
        .get(session_id)
        .is_some_and(|ws| ws.unsaved);
    if let Some(changes) = &mut store.sessions.startup_changes {
        changes.insert(session_id.clone());
    }
    remove_trashed_session(store, session_id, effects);
    let message = if unsaved {
        "session-draft-discarded"
    } else {
        "session-trashed"
    };
    push_toast(store, ToastLevel::Info, UiText::key(message), now, effects);
}

pub(super) fn remove_trashed_session(
    store: &mut AppStore,
    session_id: &SessionId,
    effects: &mut Vec<StateEffect>,
) {
    let cursor = store.ui_view.sidebar.selected_index;
    let selected = store
        .working_directory_sessions()
        .nth(cursor)
        .filter(|meta| &meta.session_id != session_id)
        .map(|meta| meta.session_id.clone());
    store
        .sessions
        .summaries
        .retain(|meta| &meta.session_id != session_id);
    store.sessions.session_states.remove(session_id);
    if store.sessions.active_session_id.as_ref() == Some(session_id) {
        store.sessions.active_session_id = None;
        store.ui_view.sidebar.awaiting_selection = store.ui_view.sidebar.open;
        if store.ui_view.sidebar.open {
            store.ui_view.scene = SceneState::Workspace;
        } else {
            store.ui_view.scene = SceneState::Welcome;
        }
        store.ui_view.follow_timeline();
        store.composer.completion = None;
    }
    store.ui_view.sidebar.selected_index = index_for(
        store.working_directory_sessions(),
        selected.as_ref(),
        cursor,
    );
    if store.ui_view.sidebar.tab == SidebarTab::Trash {
        refresh_trash(store, effects);
    } else {
        reveal_sidebar_cursor(store);
    }
}

pub(super) fn apply_restored(
    store: &mut AppStore,
    session_id: SessionId,
    outcome: Result<SessionMeta, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    store.ui_view.sidebar.pending.remove(&session_id);
    match outcome {
        Ok(meta) => {
            let returned_to_root = meta.folder_id.is_none()
                && store
                    .ui_view
                    .sidebar
                    .trash
                    .entries
                    .iter()
                    .any(|entry| entry.session_id == session_id && entry.folder_id.is_some());
            remove_from_trash(store, |id| id == &session_id, effects);

            let cursor = store.ui_view.sidebar.selected_index;
            let selected = store
                .working_directory_sessions()
                .nth(cursor)
                .map(|entry| entry.session_id.clone());
            store
                .sessions
                .summaries
                .retain(|entry| entry.session_id != session_id);
            store.sessions.summaries.insert(0, meta);
            store.ui_view.sidebar.selected_index = index_for(
                store.working_directory_sessions(),
                selected.as_ref(),
                cursor,
            );
            if let Some(changes) = &mut store.sessions.startup_changes {
                changes.insert(session_id);
            }
            if store.ui_view.sidebar.tab == SidebarTab::Sessions {
                reveal_sidebar_cursor(store);
            }

            let message = if returned_to_root {
                "session-restored-to-root"
            } else {
                "session-restored"
            };
            push_toast(store, ToastLevel::Info, UiText::key(message), now, effects);
        }
        Err(error) => push_toast(
            store,
            ToastLevel::Error,
            UiText::with_args("session-restore-failed", [("error", error)]),
            now,
            effects,
        ),
    }
}

pub(super) fn apply_purged(
    store: &mut AppStore,
    session_id: &SessionId,
    outcome: Result<(), String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    store.ui_view.sidebar.pending.remove(session_id);
    match outcome {
        Ok(()) => {
            remove_from_trash(store, |id| id == session_id, effects);
            push_toast(
                store,
                ToastLevel::Info,
                UiText::key("session-purged"),
                now,
                effects,
            );
        }
        Err(error) => push_toast(
            store,
            ToastLevel::Error,
            UiText::with_args("session-purge-failed", [("error", error)]),
            now,
            effects,
        ),
    }
}

fn remove_from_trash(
    store: &mut AppStore,
    removed: impl Fn(&SessionId) -> bool,
    effects: &mut Vec<StateEffect>,
) {
    let sidebar = &mut store.ui_view.sidebar;
    let trash = &mut sidebar.trash;
    let selected = trash
        .entries
        .get(trash.selected_index)
        .map(|meta| meta.session_id.clone());
    trash.entries.retain(|meta| !removed(&meta.session_id));
    trash.selected_index = index_for(&trash.entries, selected.as_ref(), trash.selected_index);

    // Replace any in-flight list snapshot that could still contain this row.
    if trash.status == TrashListStatus::Loading {
        refresh_trash(store, effects);
    }
    reveal_trash_cursor(store);
}

pub(super) fn reveal_trash_cursor(store: &mut AppStore) {
    let sidebar = &mut store.ui_view.sidebar;
    if sidebar.tab != SidebarTab::Trash || sidebar.trash.entries.is_empty() {
        return;
    }
    let row = sidebar.trash.selected_index * 2;
    sidebar.scroll_to_row(Some(row));
    if sidebar.visible_rows >= 2 {
        sidebar.scroll_to_row(Some(row + 1));
    }
}

pub(super) fn index_for<'a>(
    entries: impl IntoIterator<Item = &'a SessionMeta>,
    id: Option<&SessionId>,
    fallback: usize,
) -> usize {
    let mut len = 0_usize;
    for meta in entries {
        if Some(&meta.session_id) == id {
            return len;
        }
        len += 1;
    }
    fallback.min(len.saturating_sub(1))
}
