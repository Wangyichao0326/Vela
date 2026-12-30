//! Local `/model` draft cycling (`Space`) and validation/save flow (`Enter`).

use std::time::Instant;

use vela_protocol::contracts::config::{
    ConfigEditModels, ConfiguredModels, DelegateRoleChange, ModelConfigEdit, ProfileSummary,
};
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::handler::core::management::apply_configured_models;
use crate::state::handler::push_toast;
use crate::state::store::config::{CycleSlot, HybridDraft, RoleCycle};
use crate::state::store::{ActiveOverlay, AppStore, ConfigSlice, SelectedModel, ToastLevel};

pub(super) fn discard_draft(store: &mut AppStore) {
    if !is_saving(store) {
        store.config.hybrid_draft = None;
    }
}

pub(super) fn is_saving(store: &AppStore) -> bool {
    store
        .config
        .hybrid_draft
        .as_ref()
        .is_some_and(|draft| draft.pending_id.is_some())
}

pub(super) fn cycle_focused_role(store: &mut AppStore) {
    if is_saving(store) {
        return;
    }
    let Some(ActiveOverlay::ModelPicker { picker }) = store.ui_view.overlay.as_ref() else {
        return;
    };
    if !picker.query.is_empty() {
        return;
    }
    let Some(model) = store
        .config
        .matching_models(&picker.query)
        .nth(picker.selected)
    else {
        return;
    };
    let route = (model.provider.clone(), model.model_id.clone());
    let mut draft = store
        .config
        .hybrid_draft
        .take()
        .unwrap_or_else(|| store.config.committed_hybrid_draft());
    draft.error = None;
    apply_next_role(&mut draft, route);
    if draft.is_dirty() {
        store.config.hybrid_draft = Some(draft);
    } else {
        store.config.hybrid_draft = None;
    }
}

fn apply_next_role(draft: &mut HybridDraft, route: (String, String)) {
    let mut cycle = match draft.cycle.take() {
        Some(existing) if existing.route == route => existing,
        _ => {
            let slot = current_slot(draft, &route);
            let strip = |entry: &Option<(String, String)>| {
                entry.clone().filter(|current| current != &route)
            };
            RoleCycle {
                base_manager: strip(&draft.manager),
                base_worker: strip(&draft.worker),
                route: route.clone(),
                slot,
            }
        }
    };
    cycle.slot = match cycle.slot {
        CycleSlot::None => CycleSlot::Worker,
        CycleSlot::Worker => CycleSlot::Manager,
        CycleSlot::Manager => CycleSlot::None,
    };
    draft.manager.clone_from(&cycle.base_manager);
    draft.worker.clone_from(&cycle.base_worker);
    match cycle.slot {
        CycleSlot::None => {}
        CycleSlot::Worker => draft.worker = Some(route),
        CycleSlot::Manager => draft.manager = Some(route),
    }
    draft.cycle = Some(cycle);
}

fn current_slot(draft: &HybridDraft, route: &(String, String)) -> CycleSlot {
    if draft.worker.as_ref() == Some(route) {
        CycleSlot::Worker
    } else if draft.manager.as_ref() == Some(route) {
        CycleSlot::Manager
    } else {
        CycleSlot::None
    }
}

/// Validates and starts persisting a dirty `/model` role draft in one atomic edit.
///
/// Returns `true` when the overlay must remain open (blocked by validation,
/// missing revision, or an in-flight save).
pub(super) fn confirm_draft(store: &mut AppStore, effects: &mut Vec<StateEffect>) -> bool {
    if is_saving(store) {
        return true;
    }
    let Some(mut draft) = store.config.hybrid_draft.take() else {
        return false;
    };
    if !draft.is_dirty() {
        return false;
    }
    if let Err(err) = validate_draft(store, &draft) {
        draft.error = Some(err);
        store.config.hybrid_draft = Some(draft);
        return true;
    }
    let Some(revision) = store.config.core_config_revision else {
        draft.error = Some(UiText::key("model-config-unavailable"));
        store.config.hybrid_draft = Some(draft);
        return true;
    };
    let edit = build_edit(&draft);
    draft.error = None;
    let id = super::model_menu::next_request();
    draft.pending_id = Some(id);
    store.config.hybrid_draft = Some(draft);
    effects.push(StateEffect::EditModelConfig {
        id,
        request: ConfigEditModels { revision, edit },
    });
    true
}

fn validate_draft(store: &AppStore, draft: &HybridDraft) -> Result<(), UiText> {
    if draft.manager.is_none() {
        return Err(UiText::key("model-role-manager-required"));
    }
    if let Some((provider, model_id)) = &draft.worker {
        let descriptor = store
            .config
            .models
            .iter()
            .find(|m| &m.provider == provider && &m.model_id == model_id);
        let supports_tools = descriptor.is_some_and(|m| m.capabilities.tool_calling);
        if !supports_tools {
            return Err(UiText::with_args(
                "model-role-tool-calling-required",
                [
                    ("model", format!("{provider}/{model_id}")),
                    ("role", "Worker".to_owned()),
                ],
            ));
        }
    }
    Ok(())
}

fn role_change(
    current: Option<&(String, String)>,
    initial: Option<&(String, String)>,
) -> DelegateRoleChange {
    if current == initial {
        DelegateRoleChange::Unchanged
    } else if let Some((provider, model)) = current {
        DelegateRoleChange::Assign {
            provider: provider.clone(),
            model: model.clone(),
        }
    } else {
        DelegateRoleChange::Clear
    }
}

fn build_edit(draft: &HybridDraft) -> ModelConfigEdit {
    ModelConfigEdit::SetHybridRoles {
        manager: (draft.manager != draft.initial_manager)
            .then(|| draft.manager.clone())
            .flatten(),
        worker: role_change(draft.worker.as_ref(), draft.initial_worker.as_ref()),
    }
}

pub(in crate::state::handler) fn owns_request(store: &AppStore, id: u64) -> bool {
    store
        .config
        .hybrid_draft
        .as_ref()
        .is_some_and(|draft| draft.pending_id == Some(id))
}

/// Finalizes a `/model` atomic role save when its `ConfigEditModels` reply arrives.
pub(in crate::state::handler) fn handle_config_result(
    store: &mut AppStore,
    outcome: Result<ConfiguredModels, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(mut draft) = store.config.hybrid_draft.take() else {
        return;
    };
    draft.pending_id = None;
    match outcome {
        Err(error) => {
            draft.error = Some(UiText::with_args("model-save-error", [("error", error)]));
            store.config.hybrid_draft = Some(draft);
            effects.push(StateEffect::RefreshModels);
        }
        Ok(configured) => {
            let manager_changed = draft.manager != draft.initial_manager;
            let requested_manager = draft.manager.clone();
            let previous_override = store.config.active_override.clone();
            let stale = store
                .config
                .core_config_revision
                .is_some_and(|rev| rev > configured.revision);
            let reply_profiles = configured.profiles.clone();
            let reply_models = configured.models.clone();
            apply_configured_models(store, configured);
            if !stale
                && manager_changed
                && let Some((provider, model)) = requested_manager
            {
                activate_requested_manager(
                    &mut store.config,
                    &reply_profiles,
                    &reply_models,
                    &provider,
                    &model,
                );
                let switched =
                    UiText::with_args("model-switched", [("provider", provider), ("model", model)]);
                close_picker_and_notify(store, switched, now, effects);
            } else {
                store.config.active_override = previous_override;
                close_picker_and_notify(store, UiText::key("model-hybrid-saved"), now, effects);
            }
        }
    }
}

fn resolve_in_models<'a>(
    config: &ConfigSlice,
    models: &'a [ModelDescriptor],
    raw_model_id: &str,
) -> Option<&'a ModelDescriptor> {
    if let Some(found) = config.resolve_model(raw_model_id)
        && let Some(local) = models
            .iter()
            .find(|m| m.provider == found.provider && m.model_id == found.model_id)
    {
        return Some(local);
    }
    let raw = raw_model_id.trim();
    if let Some((id, provider)) = raw.rsplit_once(':') {
        return models
            .iter()
            .find(|m| m.provider == provider && m.model_id == id);
    }
    let mut matches = models.iter().filter(|m| m.model_id == raw);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn activate_requested_manager(
    config: &mut ConfigSlice,
    profiles: &[ProfileSummary],
    models: &[ModelDescriptor],
    provider: &str,
    model: &str,
) {
    let profile = profiles
        .iter()
        .filter(|profile| {
            resolve_in_models(config, models, &profile.model_id)
                .is_some_and(|m| m.provider == provider && m.model_id == model)
        })
        .min_by_key(|profile| (!profile.is_default, profile.profile_id.as_str().to_owned()))
        .cloned();
    if let Some(profile) = profile {
        let selected =
            resolve_in_models(config, models, &profile.model_id).map(|m| SelectedModel {
                provider: m.provider.clone(),
                model_id: m.model_id.clone(),
                thinking_effort: profile.thinking_effort,
                context_window: m.capabilities.context_window,
            });
        config.activate_profile(&profile);
        if selected.is_some() {
            config.active_override.selected_model = selected;
        }
        config.active_override.active_profile_id = Some(profile.profile_id);
        config.active_override.policy_mode = profile.policy_mode;
        return;
    }
    if let Some(descriptor) = models
        .iter()
        .find(|m| m.provider == provider && m.model_id == model)
    {
        let thinking_effort = profiles
            .iter()
            .find(|p| p.is_default)
            .and_then(|p| p.thinking_effort);
        config.active_override.selected_model = Some(SelectedModel {
            provider: descriptor.provider.clone(),
            model_id: descriptor.model_id.clone(),
            thinking_effort,
            context_window: descriptor.capabilities.context_window,
        });
    }
}

fn close_picker_and_notify(
    store: &mut AppStore,
    toast: UiText,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ) {
        store.ui_view.overlay = None;
    }
    push_toast(store, ToastLevel::Info, toast, now, effects);
}

#[cfg(test)]
mod tests;
