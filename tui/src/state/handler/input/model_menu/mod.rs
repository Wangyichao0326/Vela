//! State transitions for the model management overlay.

mod actions;
mod config_reply;
mod models;
mod oauth;
mod provider;
mod roles;
mod text_edit;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use vela_protocol::ThinkingEffort;

use crate::contracts::OverlayEvent;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::model_menu::{
    Action, FormField, Frame, ModelEffort, ModelMenu, OAuthStage, Page, Pending, model_effort,
    supports_effort,
};
use crate::state::store::{ActiveOverlay, AppStore, PickerState};

use super::wrap_index;
use actions::{confirm_models, perform};
pub(in crate::state::handler) use config_reply::config_result;
use oauth::handle_oauth_waiting_event;
pub(in crate::state::handler) use oauth::{oauth_device_code, oauth_finished, oauth_started};
use text_edit::{TextEdit, edit_text};

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub(in crate::state::handler) fn next_request() -> u64 {
    NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
}

fn effort_index(levels: &[ThinkingEffort], selected: ThinkingEffort) -> usize {
    // Row zero uses the provider default.
    levels
        .iter()
        .position(|level| *level == selected)
        .map_or(0, |i| i + 1)
}

pub(in crate::state::handler) fn open(store: &mut AppStore, page: Page) {
    let root = match store.ui_view.overlay.take() {
        Some(ActiveOverlay::ModelPicker { picker }) => Some(picker),
        _ => None,
    };
    let mut frame = Frame::new(page);
    if let Page::Thinking(model) = &frame.page
        && let Some(ModelEffort::Level(effort)) = model_effort(&store.config, model)
    {
        frame.picker.selected =
            effort_index(&model.capabilities.thinking.supported_efforts, effort);
    }
    store.ui_view.overlay = Some(ActiveOverlay::ModelManager(Box::new(ModelMenu {
        root,
        pages: vec![frame],
        pending: None,
    })));
}

pub(super) fn is_saving(store: &AppStore) -> bool {
    matches!(
        &store.ui_view.overlay,
        Some(ActiveOverlay::ModelManager(menu)) if matches!(menu.pending, Some(Pending::Save { .. }))
    )
}

/// Keep open submenus tied to the same route when the model catalog changes.
pub(in crate::state::handler) fn refresh_model_page(store: &mut AppStore) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(frame) = menu.pages.last_mut() else {
        return;
    };
    let (model, thinking) = match &mut frame.page {
        Page::Role(model) => (model, false),
        Page::Thinking(model) => (model, true),
        _ => return,
    };
    let current = store
        .config
        .models
        .iter()
        .find(|entry| entry.provider == model.provider && entry.model_id == model.model_id);
    let Some(current) = current.filter(|entry| {
        !thinking || (supports_effort(entry) && !store.config.model_roles(entry).is_worker_only())
    }) else {
        let root = menu.root.take();
        restore_picker(store, root);
        return;
    };
    if let Some(root) = &mut menu.root
        && let Some(index) = store
            .config
            .matching_models(&root.query)
            .position(|entry| entry == current)
    {
        root.selected = index;
    }
    if thinking && model != current {
        let picker = &mut frame.picker;
        let selected = picker
            .selected
            .checked_sub(1)
            .and_then(|index| model.capabilities.thinking.supported_efforts.get(index));
        picker.selected = selected.map_or(0, |level| {
            effort_index(&current.capabilities.thinking.supported_efforts, *level)
        });
    }
    model.clone_from(current);
}

pub(super) fn handle(
    store: &mut AppStore,
    event: OverlayEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() else {
        return;
    };
    if let Some(pending) = &menu.pending {
        if matches!(
            event,
            OverlayEvent::Close | OverlayEvent::Cursor { left: true }
        ) && let Pending::Test(id) = pending
        {
            effects.push(StateEffect::CancelModelProbe { id: *id });
            menu.pending = None;
            if let Some(frame) = menu.pages.last_mut() {
                frame.status = vec![UiText::key("model-test-cancelled")];
            }
        }
        store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        return;
    }
    if menu.pages.is_empty() {
        store.ui_view.overlay = menu
            .root
            .map(|picker| ActiveOverlay::ModelPicker { picker });
        return;
    }
    dispatch_event(store, &mut menu, event, now, effects);
    if store.ui_view.overlay.is_some() {
        return;
    }
    if menu.pages.is_empty() {
        restore_picker(store, menu.root);
    } else {
        store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
    }
}

fn dispatch_event(
    store: &mut AppStore,
    menu: &mut ModelMenu,
    event: OverlayEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(frame) = menu.pages.last() else {
        return;
    };
    let rows = frame.rows(&store.config);
    let selected = frame.picker.selected;
    let is_manage = matches!(frame.page, Page::Manage);
    let is_models = matches!(frame.page, Page::Models { .. });
    let selected_action = rows.get(selected).and_then(|row| row.action.as_ref());
    let editing_callback = matches!(
        selected_action,
        Some(Action::Field(FormField::OAuthCallback))
    );
    let event = menu_navigation(event, selected_action);
    if handle_oauth_waiting_event(menu, &event, editing_callback, effects) {
        return;
    }
    match event {
        OverlayEvent::Close => back(menu, effects),
        OverlayEvent::SelectPrev => move_selection(menu, rows.len(), -1),
        OverlayEvent::SelectNext => move_selection(menu, rows.len(), 1),
        OverlayEvent::Tab { .. } if is_manage => switch_to_picker(store, menu),
        OverlayEvent::Tab { backward } => {
            move_selection(menu, rows.len(), if backward { -1 } else { 1 });
        }
        OverlayEvent::SelectAll if is_models => {
            perform(store, menu, Action::ToggleAll, now, effects);
        }
        OverlayEvent::Confirm => {
            let row_action = rows.into_iter().nth(selected).and_then(|row| row.action);
            if is_models {
                confirm_models(store, menu, row_action, now, effects);
            } else if let Some(action) = row_action {
                perform(store, menu, action, now, effects);
            }
        }
        OverlayEvent::FilterChar(' ') if is_models => {
            if let Some(action @ (Action::Mark(_) | Action::ToggleAll)) =
                rows.into_iter().nth(selected).and_then(|row| row.action)
            {
                perform(store, menu, action, now, effects);
            }
        }
        OverlayEvent::FilterChar(ch) => edit_text(menu, rows, TextEdit::Char(ch)),
        OverlayEvent::FilterBackspace => edit_text(menu, rows, TextEdit::Backspace),
        OverlayEvent::Paste(text) => {
            edit_text(menu, rows, TextEdit::Paste(text.expose().to_owned()));
        }
        OverlayEvent::Cursor { left } => edit_text(menu, rows, TextEdit::Cursor(left)),
        OverlayEvent::Edge { start } => edit_text(menu, rows, TextEdit::Edge(start)),
        OverlayEvent::Delete if is_manage => {
            if let Some(Action::Open(page)) =
                rows.into_iter().nth(selected).and_then(|row| row.action)
                && let Page::Provider(provider) = page.as_ref()
            {
                let remove_page = Page::Remove {
                    provider: provider.clone(),
                    replacement: None,
                    require_replacement: false,
                };
                perform(
                    store,
                    menu,
                    Action::Open(Box::new(remove_page)),
                    now,
                    effects,
                );
            }
        }
        OverlayEvent::Delete => edit_text(menu, rows, TextEdit::Delete),
        OverlayEvent::ClearField => edit_text(menu, rows, TextEdit::Clear),
        OverlayEvent::PageUp => scroll_selection(menu, rows.len(), -8),
        OverlayEvent::PageDown => scroll_selection(menu, rows.len(), 8),
        OverlayEvent::ScrollLines(delta) => {
            scroll_selection(menu, rows.len(), isize::from(delta));
        }
        OverlayEvent::SelectAll
        | OverlayEvent::OpenModelEffort
        | OverlayEvent::SessionChoice(..)
        | OverlayEvent::EmptyTrashChoice(_) => {}
    }
}

fn menu_navigation(event: OverlayEvent, selected: Option<&Action>) -> OverlayEvent {
    if matches!(selected, Some(Action::Field(_))) {
        return event;
    }
    match event {
        OverlayEvent::Cursor { left: true } => OverlayEvent::Close,
        OverlayEvent::Cursor { left: false } => OverlayEvent::Confirm,
        event => event,
    }
}

pub(super) fn restore_picker(store: &mut AppStore, root: Option<PickerState>) {
    store.ui_view.overlay = root.map(|mut picker| {
        let last = store
            .config
            .matching_models(&picker.query)
            .count()
            .saturating_sub(1);
        picker.selected = picker.selected.min(last);
        ActiveOverlay::ModelPicker { picker }
    });
}

pub(super) fn switch_to_picker(store: &AppStore, menu: &mut ModelMenu) {
    menu.root.get_or_insert_with(|| PickerState {
        selected: store.config.active_model_index(),
        ..PickerState::default()
    });
    menu.pages.clear();
}

fn scroll_selection(menu: &mut ModelMenu, len: usize, delta: isize) {
    if let Some(frame) = menu.pages.last_mut() {
        let last = len.saturating_sub(1);
        frame.picker.selected = frame
            .picker
            .selected
            .min(last)
            .saturating_add_signed(delta)
            .min(last);
    }
}

fn move_selection(menu: &mut ModelMenu, len: usize, delta: isize) {
    if len == 0 {
        return;
    }
    if let Some(frame) = menu.pages.last_mut() {
        frame.picker.selected = wrap_index(frame.picker.selected.min(len - 1), len, delta);
    }
}

pub(super) fn back(menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(frame) = menu.pages.last() else {
        return;
    };
    if let Page::OAuthLogin(login) = &frame.page {
        if matches!(
            login.stage,
            OAuthStage::Starting | OAuthStage::Waiting { .. } | OAuthStage::DeviceCode { .. }
        ) {
            effects.push(StateEffect::CancelOAuth { id: login.id });
        }
        menu.pages.pop();
        if let Some(prev) = menu.pages.last_mut() {
            prev.status = vec![UiText::key("model-oauth-cancelled")];
        }
    } else if matches!(frame.page, Page::Discard) {
        menu.pages.pop();
    } else if frame.dirty {
        menu.pages.push(Frame::new(Page::Discard));
    } else {
        menu.pages.pop();
    }
}

pub(super) fn show_error(menu: &mut ModelMenu, error: UiText) {
    if let Some(frame) = menu.pages.last_mut() {
        frame.status = vec![error];
    }
}

pub(in crate::state::handler) fn probe_result(
    store: &mut AppStore,
    id: u64,
    outcome: Result<u128, String>,
) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    if menu.pending != Some(Pending::Test(id)) {
        return;
    }
    menu.pending = None;
    if let Some(frame) = menu.pages.last_mut() {
        frame.status = vec![match outcome {
            Ok(ms) => UiText::with_args("model-test-success", [("ms", ms.to_string())]),
            Err(error) => UiText::key(match error.as_str() {
                "model-test-auth-error" => "model-test-auth-error",
                "model-test-not-found" => "model-test-not-found",
                "model-test-rate-limit" => "model-test-rate-limit",
                "model-test-timeout" => "model-test-timeout",
                _ => "model-test-request-error",
            }),
        }];
    }
}
