//! Centered modal overlay reducers (`CommandPalette`, `ModelPicker`, `DetailPreview`, `Help`).

use std::time::Instant;

use crate::contracts::OverlayEvent;
use crate::state::commands::CommandRegistry;
use crate::state::effect::StateEffect;
use crate::state::store::config::POLICY_MODES;
use crate::state::store::model_menu::{Page, supports_effort};
use crate::state::store::{ActiveOverlay, AppStore};

use super::super::command::{execute_command, select_model, set_policy};
use super::wrap_index;

pub(super) fn handle_overlay(
    store: &mut AppStore,
    commands: CommandRegistry,
    event: OverlayEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let in_model_picker = matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    );
    if in_model_picker && super::hybrid::is_saving(store) {
        return;
    }
    match store.ui_view.overlay {
        Some(ActiveOverlay::SessionActions(_)) => {
            return super::super::session_actions::handle_dialog(store, event, now, effects);
        }
        Some(ActiveOverlay::ModelManager(_)) => {
            return super::model_menu::handle(store, event, now, effects);
        }
        Some(ActiveOverlay::Extensions { .. }) => {
            return super::super::extensions::handle(store, event, effects);
        }
        _ => {}
    }
    match event {
        OverlayEvent::Close => {
            super::hybrid::discard_draft(store);
            store.ui_view.overlay = None;
        }
        OverlayEvent::SelectPrev => move_overlay_selection(store, -1),
        OverlayEvent::SelectNext => move_overlay_selection(store, 1),
        OverlayEvent::FilterChar(' ') if in_model_picker => {
            handle_model_picker_space(store, commands);
        }
        OverlayEvent::FilterChar(ch) => update_overlay_filter(store, commands, Some(ch)),
        OverlayEvent::FilterBackspace => update_overlay_filter(store, commands, None),
        OverlayEvent::Confirm => confirm_overlay(store, commands, now, effects),
        OverlayEvent::Paste(text) => {
            for ch in text.expose().chars().filter(|ch| !ch.is_control()) {
                update_overlay_filter(store, commands, Some(ch));
            }
        }
        OverlayEvent::Tab { .. } if in_model_picker => {
            super::hybrid::discard_draft(store);
            super::model_menu::open(store, Page::Manage);
        }
        OverlayEvent::Tab { backward } => {
            move_overlay_selection(store, if backward { -1 } else { 1 });
        }
        OverlayEvent::OpenModelEffort => open_model_effort(store, now, effects),
        OverlayEvent::Cursor { left } if in_model_picker => {
            handle_model_picker_cursor(store, commands, left, now, effects);
        }
        OverlayEvent::ScrollLines(delta) => scroll_model_picker(store, isize::from(delta)),
        OverlayEvent::PageUp => scroll_model_picker(store, -8),
        OverlayEvent::PageDown => scroll_model_picker(store, 8),
        OverlayEvent::Edge { start } => {
            scroll_model_picker(store, if start { isize::MIN } else { isize::MAX });
        }
        OverlayEvent::Cursor { .. }
        | OverlayEvent::SelectAll
        | OverlayEvent::Delete
        | OverlayEvent::SessionChoice(..)
        | OverlayEvent::EmptyTrashChoice(_)
        | OverlayEvent::ClearField => {}
    }
}

fn handle_model_picker_space(store: &mut AppStore, commands: CommandRegistry) {
    let empty_query = match store.ui_view.overlay.as_ref() {
        Some(ActiveOverlay::ModelPicker { picker }) => picker.query.is_empty(),
        _ => false,
    };
    if empty_query {
        super::hybrid::cycle_focused_role(store);
    } else {
        update_overlay_filter(store, commands, Some(' '));
    }
}

fn handle_model_picker_cursor(
    store: &mut AppStore,
    commands: CommandRegistry,
    left: bool,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if left {
        super::hybrid::discard_draft(store);
        store.ui_view.overlay = None;
    } else if store.config.models.is_empty() {
        confirm_overlay(store, commands, now, effects);
    } else {
        open_model_effort(store, now, effects);
    }
}

fn scroll_model_picker(store: &mut AppStore, delta: isize) {
    if let Some(ActiveOverlay::ModelPicker { picker }) = store.ui_view.overlay.as_mut() {
        let last = store
            .config
            .matching_models(&picker.query)
            .count()
            .saturating_sub(1);
        picker.selected = picker
            .selected
            .min(last)
            .saturating_add_signed(delta)
            .min(last);
    }
}

fn open_model_effort(store: &mut AppStore, now: Instant, effects: &mut Vec<StateEffect>) {
    let Some(ActiveOverlay::ModelPicker { picker }) = store.ui_view.overlay.as_ref() else {
        return;
    };
    let Some(model) = store
        .config
        .matching_models(&picker.query)
        .nth(picker.selected)
        .cloned()
    else {
        return;
    };
    if store.config.model_roles(&model).is_worker_only() {
        super::super::push_toast(
            store,
            crate::state::store::ToastLevel::Info,
            crate::i18n::UiText::key("model-role-effort-auto-hint"),
            now,
            effects,
        );
        return;
    }
    if supports_effort(&model) {
        super::model_menu::open(store, Page::Thinking(model));
    }
}

fn move_overlay_selection(store: &mut AppStore, delta: isize) {
    let model_len = store.ui_view.overlay.as_ref().map_or(0, |ov| match ov {
        ActiveOverlay::CommandPalette {
            matched_commands, ..
        } => matched_commands.len(),
        ActiveOverlay::ModelPicker { picker } => {
            store.config.matching_models(&picker.query).count()
        }
        ActiveOverlay::PolicyPicker { .. } => POLICY_MODES.len(),
        ActiveOverlay::Extensions { .. }
        | ActiveOverlay::ModelManager(_)
        | ActiveOverlay::SessionActions(_)
        | ActiveOverlay::DetailPreview { .. }
        | ActiveOverlay::Help { .. } => 0,
    });
    if model_len == 0 {
        return;
    }
    let Some(overlay) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let selected = match overlay {
        ActiveOverlay::CommandPalette { picker, .. } | ActiveOverlay::ModelPicker { picker } => {
            &mut picker.selected
        }
        ActiveOverlay::PolicyPicker { selected } => selected,
        ActiveOverlay::Extensions { .. }
        | ActiveOverlay::DetailPreview { .. }
        | ActiveOverlay::SessionActions(_)
        | ActiveOverlay::Help { .. }
        | ActiveOverlay::ModelManager(_) => return,
    };
    *selected = wrap_index((*selected).min(model_len - 1), model_len, delta);
}

fn update_overlay_filter(store: &mut AppStore, commands: CommandRegistry, add_char: Option<char>) {
    let Some(overlay) = store.ui_view.overlay.as_mut() else {
        return;
    };
    match overlay {
        ActiveOverlay::CommandPalette {
            picker,
            matched_commands,
        } => {
            if let Some(ch) = add_char {
                picker.query.push(ch);
            } else {
                let _ = picker.query.pop();
            }
            *matched_commands = commands
                .filter(&picker.query)
                .into_iter()
                .map(|s| s.id)
                .collect();
            picker.selected = 0;
        }
        ActiveOverlay::ModelPicker { picker } => {
            if let Some(ch) = add_char {
                picker.query.push(ch);
            } else {
                let _ = picker.query.pop();
            }
            picker.selected = if picker.query.trim().is_empty() {
                store.config.active_model_index()
            } else {
                0
            };
        }
        ActiveOverlay::Extensions { .. }
        | ActiveOverlay::DetailPreview { .. }
        | ActiveOverlay::SessionActions(_)
        | ActiveOverlay::Help { .. }
        | ActiveOverlay::PolicyPicker { .. }
        | ActiveOverlay::ModelManager(_) => {}
    }
}

fn confirm_overlay(
    store: &mut AppStore,
    commands: CommandRegistry,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(overlay) = store.ui_view.overlay.take() else {
        return;
    };
    match overlay {
        ActiveOverlay::CommandPalette {
            picker,
            matched_commands,
        } => {
            if let Some(&cmd_id) = matched_commands.get(picker.selected)
                && let Some(spec) = commands.find_by_id(cmd_id)
            {
                execute_command(store, spec, None, now, effects);
            }
        }
        ActiveOverlay::ModelPicker { picker } => {
            if super::hybrid::confirm_draft(store, effects) {
                store.ui_view.overlay = Some(ActiveOverlay::ModelPicker { picker });
                return;
            }
            let model = store
                .config
                .matching_models(&picker.query)
                .nth(picker.selected)
                .cloned();
            if let Some(model) = model {
                select_model(store, &model, now, effects);
                return;
            }
            let empty = store.config.models.is_empty() && picker.query.trim().is_empty();
            store.ui_view.overlay = Some(ActiveOverlay::ModelPicker { picker });
            if empty {
                super::model_menu::open(store, Page::Manage);
            }
        }
        ActiveOverlay::PolicyPicker { selected } => {
            if let Some(mode) = POLICY_MODES.get(selected) {
                set_policy(store, *mode, effects);
            }
        }
        ActiveOverlay::Extensions { .. }
        | ActiveOverlay::DetailPreview { .. }
        | ActiveOverlay::SessionActions(_)
        | ActiveOverlay::Help { .. }
        | ActiveOverlay::ModelManager(_) => {}
    }
}
