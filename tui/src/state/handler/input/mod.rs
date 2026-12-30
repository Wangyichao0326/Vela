//! `InputEvent` reducers (`System`, `Global`, `Overlay`, `Approval`, `Completion`, `Queue`,
//! `Sidebar`, `Timeline`, and `Composer`).

mod composer;
pub(in crate::state::handler) mod model_menu;
mod navigation;
mod overlay;
mod scroll;

use std::time::Instant;

use crate::contracts::selection::SelectionEvent;
use crate::contracts::{FocusArea, GlobalEvent, InputEvent, SystemEvent};
use crate::state::commands::CommandRegistry;
use crate::state::effect::StateEffect;
use crate::state::store::{ActiveOverlay, AppStore, PickerState, SceneState};

use super::{command::cycle_policy, interrupt_active_session_state, set_session_sidebar_open};

pub(super) use composer::show_path_choices;
pub(super) use scroll::handle_scroll;
pub(in crate::state) use scroll::reconcile_scroll_extents;

pub(super) fn handle_input(
    store: &mut AppStore,
    commands: CommandRegistry,
    event: InputEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if !matches!(
        &event,
        InputEvent::System(_)
            | InputEvent::Selection(_)
            | InputEvent::Global(GlobalEvent::ToggleSidebar | GlobalEvent::RedrawScreen)
    ) {
        store.ui_view.selection = None;
    }
    match event {
        InputEvent::OpenPath(path) => {
            store.composer.completion = None;
            effects.push(StateEffect::OpenPath(path));
        }
        InputEvent::Selection(ev) => {
            handle_selection(store, ev, effects);
        }
        InputEvent::System(ev) => handle_system(store, ev, effects),
        InputEvent::Global(ev) => handle_global(store, commands, ev, now, effects),
        InputEvent::Overlay(ev) => overlay::handle_overlay(store, commands, ev, now, effects),
        InputEvent::Approval(ev) => navigation::handle_approval(store, ev, now, effects),
        InputEvent::Completion(ev) => {
            composer::handle_completion(store, commands, ev, now, effects);
        }
        InputEvent::Queue(ev) => navigation::handle_queue(store, ev, now, effects),
        InputEvent::Sidebar(ev) => navigation::handle_sidebar(store, ev, now, effects),
        InputEvent::Timeline(ev) => navigation::handle_timeline(store, ev),
        InputEvent::Composer(ev) => composer::handle_composer(store, commands, ev, now, effects),
    }
}

pub(super) fn handle_selection(
    store: &mut AppStore,
    event: SelectionEvent,
    effects: &mut Vec<StateEffect>,
) -> bool {
    let current = &mut store.ui_view.selection;
    let (text, dismiss) = match event {
        SelectionEvent::Set(selection) => {
            let released = selection.pointer.is_none();
            if !released {
                *current = Some(selection);
                return true;
            }
            let text = selection.text();
            *current = (!text.is_empty()).then_some(selection);
            if !store.config.tui_config.input.copy_on_select {
                return true;
            }
            (text, false)
        }
        SelectionEvent::Clear => return current.take().is_some(),
        SelectionEvent::Copy => (current.as_ref().map_or_default(|s| s.text()), true),
        SelectionEvent::CopyCode(text) => {
            *current = None;
            (text, false)
        }
    };
    if !text.is_empty() {
        effects.push(StateEffect::CopyText { text, dismiss });
    }
    true
}

fn handle_system(store: &mut AppStore, event: SystemEvent, effects: &mut Vec<StateEffect>) {
    match event {
        SystemEvent::Resize { cols, rows } => {
            store.ui_view.viewport.cols = cols;
            store.ui_view.viewport.rows = rows;
            effects.push(StateEffect::RedrawScreen);
        }
        SystemEvent::FocusGained => {
            store.ui_view.terminal_focused = true;
            store.repo.invalidate();
        }
        SystemEvent::FocusLost => {
            store.ui_view.terminal_focused = false;
            if let Some(selection) = store.ui_view.selection.as_mut() {
                selection.pointer = None;
                selection.viewport = None;
            }
        }
    }
}

pub(super) fn handle_global(
    store: &mut AppStore,
    commands: CommandRegistry,
    event: GlobalEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match event {
        GlobalEvent::Quit => effects.push(StateEffect::RequestQuit),
        GlobalEvent::InterruptTask => interrupt_active_session_state(store, now, effects),
        GlobalEvent::CancelOrDismiss => {
            if store.composer.completion.is_some() {
                store.composer.completion = None;
            } else if store.ui_view.overlay.is_some() {
                if !model_menu::is_saving(store) {
                    store.ui_view.overlay = None;
                }
            } else if store.ui_view.sidebar.open {
                // Dismissing the open sidebar comes before interrupting the running session.
                set_session_sidebar_open(store, false, effects);
            } else if store.ui_view.focus != FocusArea::Composer {
                store.ui_view.focus = FocusArea::Composer;
            } else {
                interrupt_active_session_state(store, now, effects);
            }
        }
        GlobalEvent::ToggleSidebar => {
            let open =
                matches!(store.ui_view.scene, SceneState::Welcome) || !store.ui_view.sidebar.open;
            set_session_sidebar_open(store, open, effects);
        }
        GlobalEvent::OpenCommandPalette => {
            if model_menu::is_saving(store) {
                return;
            }
            let matched_commands = commands.filter("").into_iter().map(|s| s.id).collect();
            store.ui_view.overlay = Some(ActiveOverlay::CommandPalette {
                picker: PickerState::default(),
                matched_commands,
            });
        }
        GlobalEvent::CyclePolicyMode => cycle_policy(store, effects),
        GlobalEvent::RedrawScreen => effects.push(StateEffect::RedrawScreen),
    }
}

pub(super) const fn wrap_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        let step = delta.unsigned_abs() % len;
        (current + len - step) % len
    } else {
        let step = delta.cast_unsigned() % len;
        (current + step) % len
    }
}
