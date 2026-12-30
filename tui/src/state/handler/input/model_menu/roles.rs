//! Immediate role changes from the model picker's role submenu.

use vela_protocol::contracts::config::{ConfiguredModels, DelegateRoleChange, ModelConfigEdit};
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::handler::core::management::apply_configured_models;
use crate::state::store::AppStore;
use crate::state::store::model_menu::{AfterSave, Frame, ModelMenu, Page, RoleChoice};

use super::actions::submit;
use super::show_error;

pub(super) fn apply_role(
    store: &AppStore,
    menu: &mut ModelMenu,
    choice: RoleChoice,
    effects: &mut Vec<StateEffect>,
) {
    let Some(Frame {
        page: Page::Role(model),
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let (manager, worker) = match choice {
        RoleChoice::Manager => (Some(model.clone()), DelegateRoleChange::Unchanged),
        RoleChoice::ClearWorker => (None, DelegateRoleChange::Clear),
        RoleChoice::Worker => {
            if !store.config.has_selected_model() {
                show_error(menu, UiText::key("model-role-manager-required"));
                return;
            }
            if !model.capabilities.tool_calling {
                show_error(
                    menu,
                    UiText::with_args(
                        "model-role-tool-calling-required",
                        [
                            ("model", format!("{}/{}", model.provider, model.model_id)),
                            ("role", "Worker".to_owned()),
                        ],
                    ),
                );
                return;
            }
            (
                None,
                DelegateRoleChange::Assign {
                    provider: model.provider.clone(),
                    model: model.model_id.clone(),
                },
            )
        }
    };
    submit(
        store,
        menu,
        ModelConfigEdit::SetHybridRoles {
            manager: manager
                .as_ref()
                .map(|m| (m.provider.clone(), m.model_id.clone())),
            worker,
        },
        AfterSave::Role { manager },
        effects,
    );
}

pub(super) fn apply_result(
    store: &mut AppStore,
    configured: ConfiguredModels,
    manager: Option<&ModelDescriptor>,
) {
    // Worker-only edits must not replace a session's active profile. A manager
    // selection, however, can switch profiles even at the same config revision.
    let Some(manager) = manager else {
        let previous = store.config.active_override.clone();
        apply_configured_models(store, configured);
        store.config.active_override = previous;
        return;
    };
    let profile = configured
        .profiles
        .iter()
        .filter(|p| {
            store
                .config
                .resolve_model(&p.model_id)
                .is_some_and(|m| m.provider == manager.provider && m.model_id == manager.model_id)
        })
        .min_by_key(|p| (!p.is_default, p.profile_id.as_str()))
        .cloned();
    apply_configured_models(store, configured);
    if let Some(profile) = profile {
        store.config.activate_profile(&profile);
    }
}

#[cfg(test)]
mod tests;
