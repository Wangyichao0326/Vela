//! sidebar input region reducers.

use std::time::Instant;

use crate::contracts::{FocusArea, SessionChoice, SidebarEvent, SidebarTab};
use crate::state::commands::{CommandId, CommandRegistry};
use crate::state::effect::StateEffect;
use crate::state::store::AppStore;

use super::super::super::{
    command::execute_command, reveal_sidebar_cursor, session_actions, set_session_sidebar_open,
    switch_to_session,
};
use super::super::wrap_index;

pub(in crate::state::handler::input) fn handle_sidebar(
    store: &mut AppStore,
    event: SidebarEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let tab = store.ui_view.sidebar.tab;
    match event {
        SidebarEvent::Close => set_session_sidebar_open(store, false, effects),
        SidebarEvent::ToggleTab => {
            let next = if tab == SidebarTab::Sessions {
                SidebarTab::Trash
            } else {
                SidebarTab::Sessions
            };
            session_actions::select_tab(store, next, effects);
        }
        SidebarEvent::SelectTab(tab) => session_actions::select_tab(store, tab, effects),
        SidebarEvent::RequestEmptyTrash => session_actions::open_empty_trash(store),
        // Shares `/new`'s availability checks and returns to the sessions tab.
        SidebarEvent::NewSession => {
            if let Some(spec) = CommandRegistry::builtin().find_by_id(CommandId::New) {
                execute_command(store, spec, None, now, effects);
            }
        }
        event if tab == SidebarTab::Trash => handle_trash_navigation(store, event, now, effects),
        SidebarEvent::FocusComposer => store.ui_view.focus = FocusArea::Composer,
        SidebarEvent::DeleteSelected => {
            session_actions::use_selected(store, SessionChoice::Trash, now, effects);
        }
        SidebarEvent::SelectPrev => move_sidebar_cursor(store, -1, effects),
        SidebarEvent::SelectNext => move_sidebar_cursor(store, 1, effects),
        SidebarEvent::OpenSelected => {
            let selected = store
                .working_directory_sessions()
                .nth(store.ui_view.sidebar.selected_index)
                .map(|meta| meta.session_id.clone());
            if let Some(session_id) = selected {
                switch_to_session(store, session_id, effects);
                // Confirming a session hands the whole viewport back to the conversation.
                set_session_sidebar_open(store, false, effects);
            }
        }
        SidebarEvent::SelectById(session_id)
            if store
                .working_directory_sessions()
                .any(|meta| meta.session_id == session_id) =>
        {
            switch_to_session(store, session_id, effects);
        }
        _ => {}
    }
}

fn handle_trash_navigation(
    store: &mut AppStore,
    event: SidebarEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match event {
        SidebarEvent::FocusComposer => {
            session_actions::select_tab(store, SidebarTab::Sessions, effects);
        }
        SidebarEvent::DeleteSelected => {
            session_actions::use_selected(store, SessionChoice::RequestPurge, now, effects);
        }
        SidebarEvent::RestoreSelected => {
            session_actions::use_selected(store, SessionChoice::Restore, now, effects);
        }
        SidebarEvent::SelectPrev => move_trash_cursor(store, -1),
        SidebarEvent::SelectNext => move_trash_cursor(store, 1),
        SidebarEvent::SelectTrashedById(session_id) => {
            let trash = &mut store.ui_view.sidebar.trash;
            if let Some(index) = trash
                .entries
                .iter()
                .position(|meta| meta.session_id == session_id)
            {
                trash.selected_index = index;
                store.ui_view.focus = FocusArea::Sidebar;
                reveal_sidebar_cursor(store);
            }
        }
        _ => {}
    }
}

fn move_trash_cursor(store: &mut AppStore, delta: isize) {
    let trash = &mut store.ui_view.sidebar.trash;
    trash.selected_index = wrap_index(trash.selected_index, trash.entries.len(), delta);
    reveal_sidebar_cursor(store);
}

/// Moves the sidebar cursor and previews the newly highlighted session in the reading pane.
fn move_sidebar_cursor(store: &mut AppStore, delta: isize, effects: &mut Vec<StateEffect>) {
    let len = store.working_directory_sessions().count();
    if len == 0 {
        return;
    }
    let next = wrap_index(store.ui_view.sidebar.selected_index, len, delta);
    if next == store.ui_view.sidebar.selected_index {
        return;
    }
    store.ui_view.sidebar.selected_index = next;
    preview_selected_session(store, effects);
    reveal_sidebar_cursor(store);
}

/// Renders the session under the cursor without handing the keyboard back to the composer.
///
/// Cursor movement is a preview gesture: `OpenSelected` stays the only way to promote the
/// highlighted session into the composer, so focus is restored after switching.
fn preview_selected_session(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    // Keep a new draft until the user explicitly opens a session.
    if store.sessions.draft.is_some() {
        return;
    }
    let Some(session_id) = store
        .working_directory_sessions()
        .nth(store.ui_view.sidebar.selected_index)
        .map(|meta| meta.session_id.clone())
    else {
        return;
    };
    if store.sessions.active_session_id.as_ref() == Some(&session_id) {
        return;
    }
    let focus = store.ui_view.focus;
    switch_to_session(store, session_id, effects);
    store.ui_view.focus = focus;
}
