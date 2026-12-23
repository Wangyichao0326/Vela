//! State transitions for the model management overlay.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use vela_protocol::contracts::config::{
    ConfigEditModels, CustomModel, ModelConfigEdit, ModelProtocol, ProviderCredential,
    ProviderProtocols,
};
use vela_protocol::{SecretString, ThinkingCapability, ThinkingEffort};

use crate::contracts::OverlayEvent;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::model_menu::{
    Action, AfterSave, Auth, FormField, Frame, ModelEffort, ModelMenu, Page, Pending, ProviderForm,
    Saved, model_effort, model_presets, presets, selectable_preset_ids, supports_effort,
};
use crate::state::store::{ActiveOverlay, AppStore, PickerState, TextBuffer};

use super::super::command::{persist_default_model, select_model};
use super::wrap_index;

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

/// Keep the open picker on the same effort when a new model snapshot reorders tiers.
pub(in crate::state::handler) fn refresh_thinking_page(store: &mut AppStore) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(Frame {
        page: Page::Thinking(model),
        picker,
        ..
    }) = menu.pages.last_mut()
    else {
        return;
    };
    let current = store
        .config
        .models
        .iter()
        .find(|entry| entry.provider == model.provider && entry.model_id == model.model_id);
    let Some(current) = current.filter(|entry| supports_effort(entry)) else {
        let root = menu.root.take();
        restore_picker(store, root);
        return;
    };
    if model != current {
        let selected = picker
            .selected
            .checked_sub(1)
            .and_then(|index| model.capabilities.thinking.supported_efforts.get(index));
        picker.selected = selected.map_or(0, |level| {
            effort_index(&current.capabilities.thinking.supported_efforts, *level)
        });
        model.clone_from(current);
    }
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
    let event = menu_navigation(
        event,
        rows.get(selected).and_then(|row| row.action.as_ref()),
    );
    match event {
        OverlayEvent::Close => back(menu),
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

fn restore_picker(store: &mut AppStore, root: Option<PickerState>) {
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

fn switch_to_picker(store: &AppStore, menu: &mut ModelMenu) {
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

fn back(menu: &mut ModelMenu) {
    let Some(frame) = menu.pages.last() else {
        return;
    };
    if matches!(frame.page, Page::Discard) {
        menu.pages.pop();
    } else if frame.dirty {
        menu.pages.push(Frame::new(Page::Discard));
    } else {
        menu.pages.pop();
    }
}

enum TextEdit {
    Char(char),
    Paste(String),
    Backspace,
    Cursor(bool),
    Edge(bool),
    Delete,
    Clear,
}

fn edit_text(
    menu: &mut ModelMenu,
    rows: Vec<crate::state::store::model_menu::Row>,
    edit: TextEdit,
) {
    let Some(frame) = menu.pages.last_mut() else {
        return;
    };
    let action = rows
        .into_iter()
        .nth(frame.picker.selected)
        .and_then(|row| row.action);
    if let Some(Action::Field(field)) = action {
        let Some(buffer) = field_buffer(&mut frame.page, field) else {
            return;
        };
        let changed = match edit {
            TextEdit::Char(ch) => {
                buffer.insert_char(ch);
                true
            }
            TextEdit::Paste(text) => {
                let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
                buffer.insert_paste(&clean);
                !clean.is_empty()
            }
            TextEdit::Backspace => buffer.backspace(),
            TextEdit::Delete => buffer.delete(),
            TextEdit::Clear => {
                let changed = !buffer.is_empty();
                buffer.clear();
                changed
            }
            TextEdit::Cursor(true) => {
                buffer.move_left();
                false
            }
            TextEdit::Cursor(false) => {
                buffer.move_right();
                false
            }
            TextEdit::Edge(true) => {
                buffer.move_line_start();
                false
            }
            TextEdit::Edge(false) => {
                buffer.move_line_end();
                false
            }
        };
        if changed {
            frame.dirty = true;
            frame.status.clear();
        }
    } else if frame.search() {
        match edit {
            TextEdit::Char(ch) => frame.picker.query.push(ch),
            TextEdit::Paste(text) => frame
                .picker
                .query
                .extend(text.chars().filter(|ch| !ch.is_control())),
            TextEdit::Backspace => {
                frame.picker.query.pop();
            }
            TextEdit::Clear => frame.picker.query.clear(),
            _ => return,
        }
        frame.picker.selected = 0;
        frame.status.clear();
    }
}

fn confirm_models(
    store: &mut AppStore,
    menu: &mut ModelMenu,
    row_action: Option<Action>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if let Some(action @ (Action::Open(_) | Action::AddSelected)) = row_action {
        perform(store, menu, action, now, effects);
        return;
    }
    let has_selection = matches!(
        menu.pages.last(),
        Some(Frame {
            page: Page::Models { selected, .. },
            ..
        }) if !selected.is_empty()
    );
    if has_selection {
        perform(store, menu, Action::AddSelected, now, effects);
    } else if matches!(row_action, Some(Action::ToggleAll)) {
        perform(store, menu, Action::ToggleAll, now, effects);
    } else {
        show_error(menu, UiText::key("model-select-required"));
    }
}

fn field_buffer(page: &mut Page, field: FormField) -> Option<&mut TextBuffer> {
    match (page, field) {
        (Page::ProviderForm(form), FormField::ProviderName) => Some(&mut form.name.buffer),
        (Page::ProviderForm(form), FormField::Url) => Some(&mut form.url.buffer),
        (Page::ProviderForm(form), FormField::ApiKey) => match form.auth {
            Auth::Environment => Some(&mut form.key_env.buffer),
            Auth::Inline => Some(&mut form.key.buffer),
            Auth::None => None,
        },
        (Page::ModelForm(form), FormField::ModelId) => Some(&mut form.id.buffer),
        (Page::ModelForm(form), FormField::ModelName) => Some(&mut form.name.buffer),
        (Page::ModelForm(form), FormField::Context) => Some(&mut form.context.buffer),
        _ => None,
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "action dispatch table for the model manager: every arm stays a one-line dispatch, and splitting it loses the side-by-side overview"
)]
fn perform(
    store: &mut AppStore,
    menu: &mut ModelMenu,
    action: Action,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match action {
        Action::Open(page) => menu.pages.push(Frame::new(*page)),
        Action::RefreshPresets => effects.push(StateEffect::RefreshPresets),
        Action::ProviderPreset(id) => {
            let preset = id
                .as_ref()
                .and_then(|id| presets(&store.config).iter().find(|p| &p.id == id));
            if id.is_some() && preset.is_none() {
                show_error(menu, UiText::key("model-catalog-unavailable"));
                return;
            }
            let form = ProviderForm::new(preset, &store.config);
            let focus_key = preset.is_some() && form.auth == Auth::Inline;
            let mut frame = Frame::new(Page::ProviderForm(form));
            if focus_key {
                focus_api_key(&mut frame, store);
            }
            menu.pages.push(frame);
        }
        Action::Protocol => {
            if let Some(frame) = menu.pages.last_mut() {
                match &mut frame.page {
                    Page::ProviderForm(form) => {
                        form.protocols =
                            ProviderProtocols::single(match form.protocols.default_protocol {
                                ModelProtocol::ChatCompletions => ModelProtocol::Responses,
                                ModelProtocol::Responses => ModelProtocol::Messages,
                                ModelProtocol::Messages => ModelProtocol::GenerateContent,
                                ModelProtocol::GenerateContent => ModelProtocol::ChatCompletions,
                            });
                    }
                    Page::ModelForm(form) => form.cycle_protocol(&store.config),
                    _ => return,
                }
                frame.dirty = true;
            }
        }
        Action::Auth => {
            if let Some(Frame {
                page: Page::ProviderForm(form),
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                form.auth = match form.auth {
                    Auth::None => Auth::Inline,
                    Auth::Inline => Auth::Environment,
                    Auth::Environment => Auth::None,
                };
                *dirty = true;
            }
        }
        Action::SaveProvider(add_models) => save_provider(store, menu, add_models, effects),
        Action::Mark(id) => {
            if let Some(Frame {
                page: Page::Models { selected, .. },
                status,
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                if !selected.remove(&id) {
                    selected.insert(id);
                }
                *dirty = !selected.is_empty();
                status.clear();
            }
        }
        Action::ToggleAll => toggle_all(store, menu),
        Action::AddSelected => add_selected(store, menu, effects),
        Action::ToggleTools | Action::ToggleImages => {
            if let Some(Frame {
                page: Page::ModelForm(form),
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                let enabled = if matches!(action, Action::ToggleImages) {
                    &mut form.image_input
                } else {
                    &mut form.tool_calling
                };
                *enabled = !*enabled;
                *dirty = true;
            }
        }
        Action::ToggleThinking => {
            if let Some(Frame {
                page: Page::ModelForm(form),
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                form.thinking = !form.thinking;
                if !form.thinking {
                    form.efforts.clear();
                }
                *dirty = true;
            }
        }
        Action::ToggleEffort(effort) => {
            if let Some(Frame {
                page: Page::ModelForm(form),
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                if !form.efforts.remove(&effort) {
                    form.efforts.insert(effort);
                }
                *dirty = true;
            }
        }
        Action::SaveCustom => save_custom(store, menu, effects),
        Action::ApplyEffort(effort) => {
            if let Some(Frame {
                page: Page::Thinking(model),
                ..
            }) = menu.pages.last()
            {
                submit(
                    store,
                    menu,
                    ModelConfigEdit::SetThinking {
                        provider: model.provider.clone(),
                        model: model.model_id.clone(),
                        effort,
                        make_default: true,
                    },
                    AfterSave::Thinking(model.clone()),
                    effects,
                );
            }
        }
        Action::Test => {
            if let (
                Some(revision),
                Some(Frame {
                    page: Page::Test(model),
                    ..
                }),
            ) = (store.config.core_config_revision, menu.pages.last())
            {
                let id = next_request();
                effects.push(StateEffect::ProbeModel {
                    id,
                    model_id: format!("{}:{}", model.model_id, model.provider),
                    revision,
                });
                menu.pending = Some(Pending::Test(id));
            } else {
                show_error(menu, UiText::key("model-config-unavailable"));
            }
        }
        Action::Replace(model) => {
            menu.pages.pop();
            if let Some(Frame {
                page: Page::Remove { replacement, .. },
                picker,
                status,
                ..
            }) = menu.pages.last_mut()
            {
                *replacement = Some(model);
                picker.selected = 2;
                status.clear();
            }
        }
        Action::Remove => remove(store, menu, effects),
        Action::Select(model) => {
            select_model(store, &model, now, effects);
            menu.pages.clear();
            menu.root = None;
        }
        Action::Root => switch_to_picker(store, menu),
        Action::Back => back(menu),
        Action::Discard => {
            menu.pages.pop();
            menu.pages.pop();
        }
        Action::Field(_) => {}
    }
}

fn focus_api_key(frame: &mut Frame, store: &AppStore) {
    if let Some(index) = frame
        .rows(&store.config)
        .iter()
        .position(|row| matches!(row.action, Some(Action::Field(FormField::ApiKey))))
    {
        frame.picker.selected = index;
    }
}

fn save_provider(
    store: &AppStore,
    menu: &mut ModelMenu,
    add_models: bool,
    effects: &mut Vec<StateEffect>,
) {
    let Some(Frame {
        page: Page::ProviderForm(form),
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let name = form.name.buffer.as_str().trim().to_owned();
    let url = form.url.buffer.as_str().trim().to_owned();
    let credential = match form.auth {
        Auth::None => ProviderCredential::None,
        Auth::Environment => {
            ProviderCredential::Environment(form.key_env.buffer.as_str().trim().to_owned())
        }
        Auth::Inline => {
            let key = form.key.buffer.as_str().trim();
            if key.is_empty() {
                if let Some(frame) = menu.pages.last_mut() {
                    focus_api_key(frame, store);
                    frame.status = vec![UiText::key("model-key-required")];
                }
                return;
            }
            ProviderCredential::Inline(SecretString::new(key))
        }
    };
    let request = ModelConfigEdit::AddProvider {
        name: name.clone(),
        protocols: form.protocols.clone(),
        base_url: url,
        credential,
        preset_id: form.preset_id.clone(),
    };
    submit(
        store,
        menu,
        request,
        AfterSave::Provider { name, add_models },
        effects,
    );
}

fn toggle_all(store: &AppStore, menu: &mut ModelMenu) {
    let Some(Frame {
        page: Page::Models { provider, selected },
        picker,
        status,
        dirty,
    }) = menu.pages.last_mut()
    else {
        return;
    };
    let ids = selectable_preset_ids(&store.config, provider, &picker.query);
    if ids.is_empty() {
        return;
    }
    if ids.iter().all(|id| selected.contains(id)) {
        for id in &ids {
            selected.remove(id);
        }
    } else {
        selected.extend(ids);
    }
    *dirty = !selected.is_empty();
    status.clear();
}

fn add_selected(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(Frame {
        page: Page::Models { provider, selected },
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let provider = provider.clone();
    let Some(presets) = store.config.presets.as_ref() else {
        show_error(menu, UiText::key("model-catalog-unavailable"));
        return;
    };
    let ids: Vec<_> = model_presets(&store.config, &provider)
        .iter()
        .filter(|model| selected.contains(&model.id))
        .map(|m| m.id.clone())
        .collect();
    submit(
        store,
        menu,
        ModelConfigEdit::AddPresetModels {
            provider: provider.clone(),
            ids: ids.clone(),
            preset_revision: presets.revision,
        },
        AfterSave::Models { provider, ids },
        effects,
    );
}

fn save_custom(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(Frame {
        page: Page::ModelForm(form),
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let provider = form.provider.clone();
    let id = form.id.buffer.as_str().trim().to_owned();
    let display = form.name.buffer.as_str().trim();
    let context = form.context.buffer.as_str().trim();
    let context_window = if context.is_empty() {
        None
    } else {
        match context.parse::<u32>() {
            Ok(value) if value > 0 => Some(value),
            _ => {
                show_error(menu, UiText::key("model-invalid-context"));
                return;
            }
        }
    };
    let model = CustomModel {
        id: id.clone(),
        protocol: form.protocol,
        display_name: (!display.is_empty()).then(|| display.to_owned()),
        context_window,
        tool_calling: form.tool_calling,
        image_input: form.image_input,
        thinking: ThinkingCapability {
            supported: form.thinking,
            supported_efforts: form
                .allowed_efforts(&store.config)
                .iter()
                .copied()
                .filter(|e| form.efforts.contains(e))
                .collect(),
            default_effort: None,
        },
    };
    submit(
        store,
        menu,
        ModelConfigEdit::AddModels {
            provider: provider.clone(),
            models: vec![model],
        },
        AfterSave::Models {
            provider,
            ids: vec![id],
        },
        effects,
    );
}

fn remove(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(Frame {
        page: Page::Remove {
            provider,
            replacement,
            ..
        },
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let selected_current = store
        .config
        .active_override
        .selected_model
        .as_ref()
        .is_some_and(|model| model.provider == *provider);
    let next = if selected_current {
        replacement.clone()
    } else {
        None
    };
    let request = ModelConfigEdit::RemoveProvider {
        provider: provider.clone(),
        replacement: replacement
            .as_ref()
            .map(|model| (model.provider.clone(), model.model_id.clone())),
    };
    submit(
        store,
        menu,
        request,
        AfterSave::Removed { select: next },
        effects,
    );
}

fn submit(
    store: &AppStore,
    menu: &mut ModelMenu,
    edit: ModelConfigEdit,
    after: AfterSave,
    effects: &mut Vec<StateEffect>,
) {
    let Some(revision) = store.config.core_config_revision else {
        show_error(menu, UiText::key("model-config-unavailable"));
        return;
    };
    let id = next_request();
    menu.pending = Some(Pending::Save { id, after });
    effects.push(StateEffect::EditModelConfig {
        id,
        request: ConfigEditModels { revision, edit },
    });
}

fn show_error(menu: &mut ModelMenu, error: UiText) {
    if let Some(frame) = menu.pages.last_mut() {
        frame.status = vec![error];
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "the config-write outcome paths (follow-up page, probe, error toast) all share one state-restoration sequence"
)]
pub(in crate::state::handler) fn config_result(
    store: &mut AppStore,
    id: u64,
    outcome: Result<vela_protocol::contracts::config::ConfiguredModels, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    // Refresh the in-memory view for the next attempt. Never replay an edit
    // against a new provider or profile without a fresh user action.
    if outcome.is_err() {
        effects.push(StateEffect::RefreshModels);
    }
    let after = match store.ui_view.overlay.as_ref() {
        Some(ActiveOverlay::ModelManager(menu)) => match &menu.pending {
            Some(Pending::Save { id: pending, after }) if *pending == id => Some(after.clone()),
            _ => None,
        },
        _ => None,
    };
    let Some(after) = after else {
        let selected = store
            .config
            .pending_selection
            .as_ref()
            .filter(|(pending, _)| *pending == id)
            .map(|(_, model)| model.clone());
        let saved_default = store.config.pending_default_save == Some(id);
        match outcome {
            Ok(configured) => {
                super::super::core::management::apply_configured_models(store, configured);
                if let Some(model) = selected {
                    store.config.pending_selection = None;
                    select_model(store, &model, now, effects);
                } else if saved_default {
                    store.config.pending_default_save = None;
                    if let Some(next) = store.config.queued_default_model.take() {
                        persist_default_model(store, &next, effects);
                    }
                }
            }
            Err(error) if selected.is_some() || saved_default => {
                if selected.is_some() {
                    store.config.pending_selection = None;
                }
                if saved_default {
                    store.config.pending_default_save = None;
                    store.config.queued_default_model = None;
                }
                super::super::push_toast(
                    store,
                    crate::state::store::ToastLevel::Error,
                    UiText::with_args("model-save-error", [("error", error)]),
                    now,
                    effects,
                );
            }
            Err(_) => {}
        }
        return;
    };
    match outcome {
        Err(error) => {
            if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() {
                menu.pending = None;
                if matches!(after, AfterSave::Removed { .. })
                    && error.contains("replacement")
                    && let Some(Frame {
                        page:
                            Page::Remove {
                                require_replacement,
                                ..
                            },
                        ..
                    }) = menu.pages.last_mut()
                {
                    *require_replacement = true;
                }
                show_error(
                    menu,
                    UiText::with_args("model-save-error", [("error", error)]),
                );
            }
        }
        Ok(configured) => {
            let was_active = matches!(
                &after,
                AfterSave::Thinking(model)
                    if store
                        .config
                        .active_override
                        .selected_model
                        .as_ref()
                        .is_some_and(|current| current.matches(model))
            );
            super::super::core::management::apply_configured_models(store, configured);
            if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() {
                menu.pending = None;
                if let Some(frame) = menu.pages.last_mut() {
                    frame.dirty = false;
                }
            }
            match after {
                AfterSave::Thinking(model) => {
                    store.ui_view.overlay = None;
                    if was_active {
                        super::super::push_toast(
                            store,
                            crate::state::store::ToastLevel::Info,
                            UiText::key("model-thinking-saved"),
                            now,
                            effects,
                        );
                    } else {
                        select_model(store, &model, now, effects);
                    }
                }
                AfterSave::Provider { name, add_models } => {
                    if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut()
                    {
                        menu.pages.truncate(1);
                        menu.pages.push(Frame::new(Page::Provider(name.clone())));
                        let page = if add_models {
                            Page::Models {
                                provider: name,
                                selected: BTreeSet::new(),
                            }
                        } else {
                            Page::Saved(Saved::Provider(name))
                        };
                        menu.pages.push(Frame::new(page));
                    }
                }
                AfterSave::Models { provider, ids } => {
                    if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut()
                    {
                        menu.pages.pop();
                        menu.pages
                            .push(Frame::new(Page::Saved(Saved::Models { provider, ids })));
                    }
                }
                AfterSave::Removed { select } => {
                    if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut()
                    {
                        menu.pages.truncate(1);
                        if let Some(frame) = menu.pages.last_mut() {
                            frame.picker.selected =
                                frame.picker.selected.min(store.config.providers.len());
                        }
                        menu.pages.push(Frame::new(Page::Saved(Saved::Removed)));
                    }
                    if let Some(model) = select {
                        select_model(store, &model, now, effects);
                    }
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiConfig;
    use crate::state::store::model_menu::ModelForm;

    #[test]
    fn custom_model_filters_efforts_on_protocol_change() {
        use ModelProtocol::{ChatCompletions, Messages};
        use vela_protocol::ThinkingEffort::{High, Max, Minimal};
        use vela_protocol::contracts::config::{ModelRule, ProviderSummary};

        let mut store = AppStore::with_tui_config(TuiConfig::default());
        let mut protocols = ProviderProtocols::single(ChatCompletions);
        protocols.supported_protocols.push(Messages);
        protocols.model_rules.push(ModelRule {
            id_prefix: "claude-".into(),
            protocol: Messages,
            thinking_mode: None,
        });
        store.config.providers.insert(
            "gateway".into(),
            ProviderSummary {
                preset_id: Some("example".into()),
                protocols,
                template_protocols: [("claude-exception".to_owned(), ChatCompletions)].into(),
            },
        );
        let mut form = ModelForm::new("gateway".into());
        form.id.buffer.set_text("claude-exception".into(), false);
        assert!(form.allowed_efforts(&store.config).contains(&Minimal));
        form.id.buffer.set_text("claude-new".into(), false);
        form.thinking = true;
        form.efforts.extend([High, Max]);
        assert!(form.allowed_efforts(&store.config).contains(&Max));
        form.cycle_protocol(&store.config);
        assert_eq!(form.protocol, Some(ChatCompletions));
        assert!(form.allowed_efforts(&store.config).contains(&Max));
        assert!(form.allowed_efforts(&store.config).contains(&Minimal));
        assert_eq!(form.efforts, BTreeSet::from([High, Max]));
        form.efforts.insert(Minimal);
        form.cycle_protocol(&store.config);
        assert_eq!(form.protocol, Some(Messages));
        assert!(!form.allowed_efforts(&store.config).contains(&Minimal));
        assert!(form.allowed_efforts(&store.config).contains(&Max));
        assert_eq!(form.efforts, BTreeSet::from([High, Max]));
        form.cycle_protocol(&store.config);
        assert_eq!(form.protocol, None);
        form.id.buffer.set_text("other".into(), false);
        assert!(form.allowed_efforts(&store.config).contains(&Minimal));
    }

    #[test]
    fn custom_model_can_opt_in_to_images() -> Result<(), &'static str> {
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.core_config_revision = Some(1);
        let mut form = ModelForm::new("mock".into());
        form.id.buffer.set_text("vision".into(), false);
        assert!(!form.image_input);
        open(&mut store, Page::ModelForm(form));
        let now = Instant::now();
        let mut effects = Vec::new();
        for _ in 0..5 {
            handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        }
        for event in [
            OverlayEvent::Confirm,
            OverlayEvent::SelectNext,
            OverlayEvent::Confirm,
        ] {
            handle(&mut store, event, now, &mut effects);
        }
        let [StateEffect::EditModelConfig { request, .. }] = effects.as_slice() else {
            return Err("missing model edit");
        };
        let ModelConfigEdit::AddModels { models, .. } = &request.edit else {
            return Err("missing added model");
        };
        assert!(models[0].image_input);
        assert!(models[0].tool_calling);
        Ok(())
    }

    fn setup_models_menu(ids: &[&str], installed: &[&str]) -> AppStore {
        use std::sync::Arc;
        use vela_protocol::contracts::config::{
            ModelPresets, ModelSpec, ProviderPreset, ProviderSummary,
        };
        use vela_protocol::contracts::model::ModelDescriptor;

        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.core_config_revision = Some(1);
        store.config.providers.insert(
            "opencode-go".into(),
            ProviderSummary {
                preset_id: Some("opencode-go".into()),
                protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
                template_protocols: std::collections::BTreeMap::new(),
            },
        );
        for id in installed {
            store.config.models.push(ModelDescriptor {
                provider: "opencode-go".into(),
                model_id: (*id).into(),
                display_name: None,
                capabilities: vela_protocol::ModelCapabilities::default(),
            });
        }
        store.config.presets = Some(Arc::new(ModelPresets {
            revision: 7,
            metadata: std::collections::BTreeMap::new(),
            providers: vec![ProviderPreset {
                id: "opencode-go".into(),
                name: "OpenCode Go".into(),
                available: true,
                protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
                base_url: "http://localhost".into(),
                api_key_env: None,
                models: ids
                    .iter()
                    .map(|id| ModelSpec {
                        id: (*id).into(),
                        protocol: ModelProtocol::ChatCompletions,
                        display_name: None,
                        capabilities: vela_protocol::ModelCapabilities::default(),
                    })
                    .collect(),
            }],
        }));
        open(
            &mut store,
            Page::Models {
                provider: "opencode-go".into(),
                selected: BTreeSet::new(),
            },
        );
        store
    }

    #[test]
    fn multiselect_confirm_from_model_row_and_empty_guard() -> Result<(), &'static str> {
        let mut store = setup_models_menu(&["m1", "m2", "m3"], &["m1"]);
        let now = Instant::now();
        let mut effects = Vec::new();

        // Move to m2 (row 0 = Select all, row 1 = m1 (installed), row 2 = m2).
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        // Confirming with nothing selected shows guidance instead of submitting.
        handle(
            &mut store,
            OverlayEvent::Cursor { left: false },
            now,
            &mut effects,
        );
        assert_eq!(effects.len(), 0);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        assert_eq!(
            menu.pages.last().map(|f| f.status.as_slice()),
            Some([UiText::key("model-select-required")].as_slice())
        );

        // Space toggles m2 and clears the guidance; pressing -> on m2 saves immediately.
        handle(&mut store, OverlayEvent::FilterChar(' '), now, &mut effects);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        assert!(menu.pages.last().is_some_and(|f| f.status.is_empty()));

        handle(
            &mut store,
            OverlayEvent::Cursor { left: false },
            now,
            &mut effects,
        );
        let [StateEffect::EditModelConfig { request, .. }] = effects.as_slice() else {
            return Err("expected AddPresetModels edit");
        };
        assert_eq!(
            request.edit,
            ModelConfigEdit::AddPresetModels {
                provider: "opencode-go".into(),
                ids: vec!["m2".into()],
                preset_revision: 7,
            }
        );
        Ok(())
    }

    #[test]
    fn multiselect_select_all_respects_filter_and_installed_models() -> Result<(), &'static str> {
        let mut store = setup_models_menu(&["glm-5", "deepseek-1", "deepseek-2"], &["deepseek-1"]);
        let now = Instant::now();
        let mut effects = Vec::new();

        // Filter to "deepseek" -> only deepseek-2 is selectable.
        for ch in "deepseek".chars() {
            handle(&mut store, OverlayEvent::FilterChar(ch), now, &mut effects);
        }
        handle(&mut store, OverlayEvent::SelectAll, now, &mut effects);
        {
            let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
                return Err("menu closed");
            };
            let Some(Frame {
                page: Page::Models { selected, .. },
                dirty,
                ..
            }) = menu.pages.last()
            else {
                return Err("not on models page");
            };
            assert!(*dirty);
            assert_eq!(selected, &BTreeSet::from(["deepseek-2".to_owned()]));
        }

        // Clear filter and press Space on row 0 ("Select all") -> selects remaining glm-5 too.
        handle(&mut store, OverlayEvent::ClearField, now, &mut effects);
        handle(&mut store, OverlayEvent::FilterChar(' '), now, &mut effects);
        {
            let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
                return Err("menu closed");
            };
            let Some(Frame {
                page: Page::Models { selected, .. },
                ..
            }) = menu.pages.last()
            else {
                return Err("not on models page");
            };
            assert_eq!(
                selected,
                &BTreeSet::from(["deepseek-2".to_owned(), "glm-5".to_owned()])
            );
        }

        // Ctrl+A again deselects all visible selectable models.
        handle(&mut store, OverlayEvent::SelectAll, now, &mut effects);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        let Some(Frame {
            page: Page::Models { selected, .. },
            dirty,
            ..
        }) = menu.pages.last()
        else {
            return Err("not on models page");
        };
        assert!(!*dirty);
        assert!(selected.is_empty());
        Ok(())
    }

    #[test]
    fn multiselect_custom_model_row_still_opens_form_when_models_selected()
    -> Result<(), &'static str> {
        let mut store = setup_models_menu(&["m1"], &[]);
        let now = Instant::now();
        let mut effects = Vec::new();

        // Select m1 via Ctrl+A, then navigate to "Custom model…" (row 2) and press Enter.
        handle(&mut store, OverlayEvent::SelectAll, now, &mut effects);
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, now, &mut effects);

        assert_eq!(effects.len(), 0);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        assert!(matches!(
            menu.pages.last().map(|f| &f.page),
            Some(Page::ModelForm(_))
        ));
        Ok(())
    }

    #[test]
    fn manage_page_delete_shortcut_opens_remove_for_selected_provider() -> Result<(), &'static str>
    {
        use vela_protocol::contracts::config::ProviderSummary;

        let mut store = AppStore::with_tui_config(TuiConfig::default());
        let summary = || ProviderSummary {
            preset_id: None,
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            template_protocols: std::collections::BTreeMap::new(),
        };
        store.config.providers.insert("alpha".into(), summary());
        store.config.providers.insert("beta".into(), summary());
        open(&mut store, Page::Manage);
        let now = Instant::now();
        let mut effects = Vec::new();

        // Delete on row 0 ("alpha") opens Page::Remove directly.
        handle(&mut store, OverlayEvent::Delete, now, &mut effects);
        {
            let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
                return Err("menu closed");
            };
            assert!(matches!(
                menu.pages.last().map(|f| &f.page),
                Some(Page::Remove { provider, .. }) if provider == "alpha"
            ));
        }

        // Back to Manage, select "+ Add provider" (index 2): Delete is a no-op there.
        handle(&mut store, OverlayEvent::Close, now, &mut effects);
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::Delete, now, &mut effects);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        assert!(matches!(
            menu.pages.last().map(|f| &f.page),
            Some(Page::Manage)
        ));
        Ok(())
    }

    fn setup_bulk_remove_store() -> Result<AppStore, &'static str> {
        use vela_protocol::PolicyMode;
        use vela_protocol::contracts::config::{ProfileSummary, ProviderSummary};
        use vela_protocol::contracts::model::ModelDescriptor;

        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.core_config_revision = Some(1);
        let summary = || ProviderSummary {
            preset_id: None,
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            template_protocols: std::collections::BTreeMap::new(),
        };
        store.config.providers.insert("other".into(), summary());
        store.config.providers.insert("bulk".into(), summary());
        store.config.models.push(ModelDescriptor {
            provider: "other".into(),
            model_id: "keep".into(),
            display_name: None,
            capabilities: vela_protocol::ModelCapabilities::default(),
        });
        for i in 1..=32 {
            let model_id = format!("m-{i:02}");
            store.config.models.push(ModelDescriptor {
                provider: "bulk".into(),
                model_id: model_id.clone(),
                display_name: None,
                capabilities: vela_protocol::ModelCapabilities::default(),
            });
            store.config.profiles.push(ProfileSummary {
                profile_id: vela_protocol::ProfileId::new(format!("vela-model:bulk/{model_id}"))
                    .map_err(|_| "invalid profile id")?,
                model_id: format!("{model_id}:bulk"),
                policy_mode: PolicyMode::WorkspaceAuto,
                thinking_effort: None,
                is_default: false,
            });
        }
        open(
            &mut store,
            Page::Remove {
                provider: "bulk".into(),
                replacement: None,
                require_replacement: false,
            },
        );
        Ok(store)
    }

    #[test]
    fn remove_page_ignores_managed_profiles_and_focuses_confirm_after_replacement()
    -> Result<(), &'static str> {
        use vela_protocol::PolicyMode;
        use vela_protocol::contracts::config::ProfileSummary;

        let mut store = setup_bulk_remove_store()?;
        let now = Instant::now();
        let mut effects = Vec::new();
        {
            let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
                return Err("menu closed");
            };
            let frame = menu.pages.last().ok_or("missing frame")?;
            assert_eq!(frame.context(&store.config).len(), 1);
            let rows = frame.rows(&store.config);
            assert_eq!(rows.len(), 2);
            assert!(rows[1].action.is_some());
        }

        for name in ["p1", "p2", "p3", "p4"] {
            store.config.profiles.push(ProfileSummary {
                profile_id: vela_protocol::ProfileId::new(name)
                    .map_err(|_| "invalid profile id")?,
                model_id: "m-01:bulk".into(),
                policy_mode: PolicyMode::WorkspaceAuto,
                thinking_effort: None,
                is_default: false,
            });
        }
        {
            let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
                return Err("menu closed");
            };
            let frame = menu.pages.last().ok_or("missing frame")?;
            let ctx = frame.context(&store.config);
            assert_eq!(ctx.len(), 2);
            assert_eq!(ctx[1].display(store.config.language()), "p1, p2, p3 (+1)");
            let rows = frame.rows(&store.config);
            assert_eq!(rows.len(), 3);
            assert!(rows[2].action.is_none());
        }

        handle(&mut store, OverlayEvent::SelectNext, now, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, now, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, now, &mut effects);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
            return Err("menu closed");
        };
        let frame = menu.pages.last().ok_or("missing frame")?;
        assert_eq!(frame.picker.selected, 2);
        assert!(frame.rows(&store.config)[2].action.is_some());
        Ok(())
    }

    struct ThinkingFixture {
        store: AppStore,
        providers:
            std::collections::BTreeMap<String, vela_protocol::contracts::config::ProviderSummary>,
        models: Vec<vela_protocol::contracts::model::ModelDescriptor>,
    }

    impl ThinkingFixture {
        fn new() -> Self {
            use vela_protocol::ModelCapabilities;
            use vela_protocol::ThinkingEffort::{High, Low};
            use vela_protocol::contracts::config::ProviderSummary;
            use vela_protocol::contracts::model::ModelDescriptor;

            let make_model = |id: &str| ModelDescriptor {
                provider: "opencode-go".into(),
                model_id: id.into(),
                display_name: None,
                capabilities: ModelCapabilities {
                    thinking: ThinkingCapability {
                        supported: true,
                        supported_efforts: vec![Low, High],
                        default_effort: None,
                    },
                    ..ModelCapabilities::default()
                },
            };
            let providers = std::collections::BTreeMap::from([(
                "opencode-go".into(),
                ProviderSummary {
                    preset_id: Some("opencode-go".into()),
                    protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
                    template_protocols: std::collections::BTreeMap::new(),
                },
            )]);
            let models = vec![make_model("m1"), make_model("m2")];
            let profiles = Self::profiles(Some(Low), Some(High));
            let mut store = AppStore::with_tui_config(TuiConfig::default());
            store.config.core_config_revision = Some(1);
            store.config.providers = providers.clone();
            store.config.models = models.clone();
            store.config.profiles = profiles.clone();
            store.config.activate_profile(&profiles[0]);
            Self {
                store,
                providers,
                models,
            }
        }

        fn profiles(
            m1_effort: Option<vela_protocol::ThinkingEffort>,
            m2_effort: Option<vela_protocol::ThinkingEffort>,
        ) -> Vec<vela_protocol::contracts::config::ProfileSummary> {
            use vela_protocol::contracts::config::ProfileSummary;
            use vela_protocol::{PolicyMode, ProfileId};

            [("m1", m1_effort, true), ("m2", m2_effort, false)]
                .into_iter()
                .map(|(id, thinking_effort, is_default)| ProfileSummary {
                    profile_id: ProfileId::new(format!("vela-model:opencode-go/{id}"))
                        .unwrap_or_else(|_| unreachable!()),
                    model_id: format!("{id}:opencode-go"),
                    policy_mode: PolicyMode::WorkspaceAuto,
                    thinking_effort,
                    is_default,
                })
                .collect()
        }

        fn configured(
            &self,
            revision: u64,
            m1_effort: Option<vela_protocol::ThinkingEffort>,
            m2_effort: Option<vela_protocol::ThinkingEffort>,
            default_index: usize,
        ) -> vela_protocol::contracts::config::ConfiguredModels {
            use std::sync::Arc;
            use vela_protocol::PolicyMode;
            use vela_protocol::contracts::config::{
                ConfiguredModels, ModelPresets, PresetSyncStatus,
            };

            let mut profiles = Self::profiles(m1_effort, m2_effort);
            for (idx, profile) in profiles.iter_mut().enumerate() {
                profile.is_default = idx == default_index;
            }
            ConfiguredModels {
                presets: Arc::new(ModelPresets::default()),
                sync_status: PresetSyncStatus::default(),
                policy_mode: Some(PolicyMode::WorkspaceAuto),
                revision,
                providers: self.providers.clone(),
                models: self.models.clone(),
                profiles,
            }
        }
        fn toast_text(&self) -> Option<std::borrow::Cow<'_, str>> {
            self.store
                .ui_view
                .toast
                .as_ref()
                .map(|t| t.message.display(self.store.config.language()))
        }

        fn active_summary(&self) -> Option<(&str, Option<vela_protocol::ThinkingEffort>)> {
            self.store
                .config
                .active_override
                .selected_model
                .as_ref()
                .map(|m| (m.model_id.as_str(), m.thinking_effort))
        }
    }

    #[test]
    fn thinking_page_right_switches_inactive_model() -> Result<(), &'static str> {
        use vela_protocol::ThinkingEffort::Low;

        let mut fixture = ThinkingFixture::new();
        let now = Instant::now();
        let mut effects = Vec::new();
        open(
            &mut fixture.store,
            Page::Thinking(fixture.models[1].clone()),
        );
        handle(
            &mut fixture.store,
            OverlayEvent::SelectPrev,
            now,
            &mut effects,
        );
        handle(
            &mut fixture.store,
            OverlayEvent::Cursor { left: false },
            now,
            &mut effects,
        );
        let Some(StateEffect::EditModelConfig { id, request }) = effects.pop() else {
            return Err("expected SetThinking edit");
        };
        assert_eq!(
            request.edit,
            ModelConfigEdit::SetThinking {
                provider: "opencode-go".into(),
                model: "m2".into(),
                effort: Some(Low),
                make_default: true,
            }
        );
        let updated = fixture.configured(2, Some(Low), Some(Low), 1);
        config_result(&mut fixture.store, id, Ok(updated), now, &mut effects);
        assert!(fixture.store.ui_view.overlay.is_none());
        assert_eq!(fixture.active_summary(), Some(("m2", Some(Low))));
        assert_eq!(
            fixture.toast_text(),
            Some(
                UiText::with_args(
                    "model-switched",
                    [("provider", "opencode-go"), ("model", "m2")]
                )
                .display(fixture.store.config.language())
            )
        );
        Ok(())
    }

    #[test]
    fn thinking_page_right_updates_active_model_with_saved_toast() -> Result<(), &'static str> {
        use vela_protocol::ThinkingEffort::High;

        let mut fixture = ThinkingFixture::new();
        let now = Instant::now();
        let mut effects = Vec::new();
        open(
            &mut fixture.store,
            Page::Thinking(fixture.models[0].clone()),
        );
        handle(
            &mut fixture.store,
            OverlayEvent::SelectNext,
            now,
            &mut effects,
        );
        handle(
            &mut fixture.store,
            OverlayEvent::Cursor { left: false },
            now,
            &mut effects,
        );
        let Some(StateEffect::EditModelConfig { id, request }) = effects.pop() else {
            return Err("expected SetThinking edit for active model");
        };
        assert_eq!(
            request.edit,
            ModelConfigEdit::SetThinking {
                provider: "opencode-go".into(),
                model: "m1".into(),
                effort: Some(High),
                make_default: true,
            }
        );
        let updated = fixture.configured(2, Some(High), Some(High), 0);
        config_result(&mut fixture.store, id, Ok(updated), now, &mut effects);
        assert!(fixture.store.ui_view.overlay.is_none());
        assert_eq!(fixture.active_summary(), Some(("m1", Some(High))));
        assert_eq!(
            fixture.toast_text(),
            Some(UiText::key("model-thinking-saved").display(fixture.store.config.language()))
        );
        Ok(())
    }
}
