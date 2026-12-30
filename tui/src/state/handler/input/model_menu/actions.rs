//! Model manager action dispatch table and config edit submission.

use std::time::Instant;

use vela_core::auth::providers;
use vela_protocol::contracts::config::{
    ConfigEditModels, ModelConfigEdit, ModelProtocol, ProviderProtocols,
};

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::handler::command::select_model;
use crate::state::store::AppStore;
use crate::state::store::model_menu::{
    Action, AfterSave, Auth, Frame, ModelMenu, Page, Pending, ProviderForm, presets,
};

use super::models::{add_selected, save_custom, toggle_all};
use super::oauth::{retry_oauth, start_oauth, submit_oauth_callback};
use super::provider::{
    focus_api_key, focus_start_oauth, remove, save_provider, unique_provider_name,
};
use super::{back, next_request, show_error, switch_to_picker};

pub(super) fn confirm_models(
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

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "action dispatch table for the model manager: every arm stays a one-line dispatch, and splitting it loses the side-by-side overview"
)]
pub(super) fn perform(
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
        Action::ProviderPresetOAuth(id) => {
            let Some(preset) = presets(&store.config).iter().find(|p| p.id == id) else {
                show_error(menu, UiText::key("model-catalog-unavailable"));
                return;
            };
            let mut form = ProviderForm::new(Some(preset), &store.config);
            if let Some(spec) = providers::by_preset_id(id) {
                let suggested = unique_provider_name(spec.default_provider_name, &store.config);
                form.name.buffer.set_text(suggested, false);
            }
            form.auth = Auth::OAuth;
            effects.push(StateEffect::RefreshOAuthAccounts);
            let mut frame = Frame::new(Page::ProviderForm(form));
            focus_start_oauth(&mut frame, store);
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
                let supports_oauth = form.supports_oauth();
                form.auth = match form.auth {
                    Auth::None => Auth::Inline,
                    Auth::Inline => Auth::Environment,
                    Auth::Environment if supports_oauth => Auth::OAuth,
                    Auth::Environment | Auth::OAuth => Auth::None,
                };
                if form.auth == Auth::OAuth {
                    effects.push(StateEffect::RefreshOAuthAccounts);
                }
                *dirty = true;
            }
        }
        Action::StartOAuth => start_oauth(menu, effects),
        Action::OpenOAuthUrl => {
            if let Some(Frame {
                page: Page::OAuthLogin(login),
                status,
                ..
            }) = menu.pages.last_mut()
            {
                effects.push(StateEffect::OpenOAuthUrl { id: login.id });
                *status = vec![UiText::key("model-oauth-reopened")];
            }
        }
        Action::CopyOAuthUrl => {
            if let Some(Frame {
                page: Page::OAuthLogin(login),
                status,
                ..
            }) = menu.pages.last_mut()
                && let Some(url) = login.auth_url()
            {
                effects.push(StateEffect::CopyText {
                    text: url.to_owned(),
                    dismiss: false,
                });
                *status = vec![UiText::key("model-oauth-copied")];
            }
        }
        Action::CopyOAuthCode => {
            if let Some(Frame {
                page: Page::OAuthLogin(login),
                status,
                ..
            }) = menu.pages.last_mut()
                && let Some(code) = login.user_code()
            {
                effects.push(StateEffect::CopyText {
                    text: code.to_owned(),
                    dismiss: false,
                });
                *status = vec![UiText::key("model-oauth-code-copied")];
            }
        }
        Action::ToggleOAuthManual => {
            if let Some(Frame {
                page: Page::OAuthLogin(login),
                picker,
                status,
                ..
            }) = menu.pages.last_mut()
            {
                login.manual = true;
                picker.selected = 0;
                status.clear();
            }
        }
        Action::SubmitOAuthCallback => submit_oauth_callback(menu, effects),
        Action::RetryOAuth => retry_oauth(menu, effects),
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
        Action::ApplyRole(choice) => super::roles::apply_role(store, menu, choice, effects),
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
                        make_default: false,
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
        Action::Back => back(menu, effects),
        Action::Discard => {
            menu.pages.pop();
            menu.pages.pop();
        }
        Action::Field(_) => {}
    }
}

pub(super) fn submit(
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
    menu.pending = Some(Pending::Save {
        id,
        after: Box::new(after),
    });
    effects.push(StateEffect::EditModelConfig {
        id,
        request: ConfigEditModels { revision, edit },
    });
}
