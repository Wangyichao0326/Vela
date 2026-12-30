use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use vela_protocol::contracts::config::{
    ConfiguredModels, HybridSummary, ModelPresets, ModelProtocol, PresetSyncStatus, ProfileSummary,
    ProviderProtocols, ProviderSummary,
};
use vela_protocol::contracts::model::ModelDescriptor;
use vela_protocol::{ModelCapabilities, PolicyMode, ProfileId, ThinkingEffort};

use super::super::{config_result, is_saving};
use super::*;
use crate::contracts::{GlobalEvent, OverlayEvent};
use crate::state::commands::CommandRegistry;
use crate::state::store::{ActiveOverlay, PickerState};

fn model(provider: &str, id: &str, tool_calling: bool) -> ModelDescriptor {
    ModelDescriptor {
        provider: provider.to_owned(),
        model_id: id.to_owned(),
        display_name: None,
        capabilities: ModelCapabilities {
            tool_calling,
            ..ModelCapabilities::default()
        },
    }
}

fn providers() -> BTreeMap<String, ProviderSummary> {
    ["alpha", "beta", "gamma"]
        .into_iter()
        .map(|name| {
            (
                name.to_owned(),
                ProviderSummary {
                    preset_id: None,
                    protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
                    template_protocols: BTreeMap::new(),
                },
            )
        })
        .collect()
}

fn profile(id: &str, model_id: &str, is_default: bool) -> ProfileSummary {
    ProfileSummary {
        profile_id: ProfileId::new(id).unwrap_or_else(|e| unreachable!("{e}")),
        model_id: model_id.to_owned(),
        thinking_effort: None,
        policy_mode: PolicyMode::WorkspaceAuto,
        is_default,
    }
}

fn fixture_store() -> AppStore {
    let mut store = AppStore::default();
    store.config.core_config_revision = Some(1);
    store.config.providers = providers();
    store.config.models = vec![
        model("alpha", "opus", true),
        model("beta", "flash", true),
        model("gamma", "no-tools", false),
    ];
    store.config.profiles = vec![profile("default", "opus:alpha", true)];
    store
        .config
        .activate_profile(&store.config.profiles[0].clone());
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState::default(),
    });
    store
}

fn set_picker(store: &mut AppStore, query: &str, selected: usize) {
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState {
            query: query.to_owned(),
            selected,
        },
    });
}

fn set_cursor(store: &mut AppStore, idx: usize) {
    set_picker(store, "", idx);
}

fn handle_overlay_effects(store: &mut AppStore, ev: OverlayEvent) -> Vec<StateEffect> {
    let mut effects = Vec::new();
    crate::state::handler::input::overlay::handle_overlay(
        store,
        CommandRegistry::builtin(),
        ev,
        Instant::now(),
        &mut effects,
    );
    effects
}

fn configured_snapshot(
    models: &[ModelDescriptor],
    rev: u64,
    profiles: Vec<ProfileSummary>,
    worker: Option<&str>,
) -> ConfiguredModels {
    ConfiguredModels {
        presets: Arc::new(ModelPresets::default()),
        sync_status: PresetSyncStatus::default(),
        policy_mode: Some(PolicyMode::WorkspaceAuto),
        hybrid: HybridSummary {
            manager: None,
            worker: worker.map(str::to_owned),
        },
        revision: rev,
        providers: providers(),
        models: models.to_vec(),
        profiles,
    }
}

fn open_role(store: &mut AppStore) {
    assert_eq!(
        handle_overlay_effects(store, OverlayEvent::FilterChar(' ')),
        [] as [StateEffect; 0]
    );
    assert!(matches!(
        store.ui_view.overlay.as_ref(),
        Some(ActiveOverlay::ModelManager(menu)) if matches!(menu.pages.last().map(|f| &f.page), Some(Page::Role(_)))
    ));
}

fn confirm_worker(store: &mut AppStore) -> Vec<StateEffect> {
    open_role(store);
    assert_eq!(
        handle_overlay_effects(store, OverlayEvent::SelectNext),
        [] as [StateEffect; 0]
    );
    handle_overlay_effects(store, OverlayEvent::Confirm)
}

fn error_id(store: &AppStore) -> Option<&str> {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_ref() else {
        return None;
    };
    menu.pages.last()?.status.first()?.message_id()
}

#[test]
fn enter_only_closes_the_list_even_when_filtered_or_empty() {
    let mut store = fixture_store();
    let original = store.config.clone();
    for (query, selected) in [("", 1), ("fl", 0), ("missing", 0)] {
        set_picker(&mut store, query, selected);
        assert_eq!(
            handle_overlay_effects(&mut store, OverlayEvent::Confirm),
            [] as [StateEffect; 0]
        );
        assert!(store.ui_view.overlay.is_none());
        assert_eq!(store.config, original);
    }
    store.config.models.clear();
    set_cursor(&mut store, 0);
    assert_eq!(
        handle_overlay_effects(&mut store, OverlayEvent::Confirm),
        [] as [StateEffect; 0]
    );
    assert!(store.ui_view.overlay.is_none());
}

#[test]
fn space_during_search_and_cancel_preserve_the_filter_and_selection() {
    let mut store = fixture_store();
    set_picker(&mut store, "a", 1);
    let original = store.ui_view.overlay.clone();
    let config = store.config.clone();
    for cancel in [OverlayEvent::Close, OverlayEvent::Cursor { left: true }] {
        open_role(&mut store);
        assert_eq!(
            handle_overlay_effects(&mut store, OverlayEvent::SelectNext),
            [] as [StateEffect; 0]
        );
        assert_eq!(
            handle_overlay_effects(&mut store, cancel),
            [] as [StateEffect; 0]
        );
        assert_eq!(store.ui_view.overlay, original);
        assert_eq!(store.config, config);
    }
    set_picker(&mut store, "no-match", 0);
    let empty = store.ui_view.overlay.clone();
    assert_eq!(
        handle_overlay_effects(&mut store, OverlayEvent::FilterChar(' ')),
        [] as [StateEffect; 0]
    );
    assert_eq!(store.ui_view.overlay, empty);
}

#[test]
fn worker_changes_apply_on_confirmation_and_restore_the_filtered_picker() -> Result<(), &'static str>
{
    let mut store = fixture_store();
    set_picker(&mut store, "a", 1);
    let picker = store.ui_view.overlay.clone();
    let manager = store.config.active_override.clone();
    for (revision, worker, expected) in [
        (
            2,
            Some("beta/flash"),
            DelegateRoleChange::Assign {
                provider: "beta".into(),
                model: "flash".into(),
            },
        ),
        (3, None, DelegateRoleChange::Clear),
    ] {
        let effects = confirm_worker(&mut store);
        let [StateEffect::EditModelConfig { id, request }] = effects.as_slice() else {
            return Err("expected one role edit");
        };
        assert_eq!(
            request.edit,
            ModelConfigEdit::SetHybridRoles {
                manager: None,
                worker: expected
            }
        );
        assert_ne!(store.config.hybrid.worker.as_deref(), worker);
        let snap = configured_snapshot(
            &store.config.models,
            revision,
            store.config.profiles.clone(),
            worker,
        );
        config_result(&mut store, *id, Ok(snap), Instant::now(), &mut Vec::new());
        assert_eq!(store.config.hybrid.worker.as_deref(), worker);
        assert_eq!(store.config.active_override, manager);
        assert_eq!(store.ui_view.overlay, picker);
    }
    Ok(())
}

#[test]
fn worker_needs_an_active_manager_and_tool_support() {
    let mut store = fixture_store();
    set_cursor(&mut store, 2);
    assert_eq!(confirm_worker(&mut store), [] as [StateEffect; 0]);
    assert_eq!(error_id(&store), Some("model-role-tool-calling-required"));
    store.config.active_override.selected_model = None;
    set_cursor(&mut store, 1);
    assert_eq!(confirm_worker(&mut store), [] as [StateEffect; 0]);
    assert_eq!(error_id(&store), Some("model-role-manager-required"));
}

#[test]
fn pending_changes_are_not_duplicated_and_failure_keeps_previous_roles() -> Result<(), &'static str>
{
    let mut store = fixture_store();
    set_picker(&mut store, "fl", 0);
    let original = store.config.clone();
    let picker = store.ui_view.overlay.clone();
    let effects = confirm_worker(&mut store);
    let [StateEffect::EditModelConfig { id, .. }] = effects.as_slice() else {
        return Err("expected one role edit");
    };
    assert_eq!(
        handle_overlay_effects(&mut store, OverlayEvent::Confirm),
        [] as [StateEffect; 0]
    );
    crate::state::handler::input::handle_input(
        &mut store,
        CommandRegistry::builtin(),
        crate::contracts::InputEvent::Global(GlobalEvent::CancelOrDismiss),
        Instant::now(),
        &mut Vec::new(),
    );
    assert!(is_saving(&store));
    let mut failed = Vec::new();
    config_result(
        &mut store,
        *id,
        Err("boom".to_owned()),
        Instant::now(),
        &mut failed,
    );
    assert_eq!(error_id(&store), Some("model-save-error"));
    assert!(!is_saving(&store));
    assert_eq!(store.config, original);
    assert!(
        failed
            .iter()
            .any(|effect| matches!(effect, StateEffect::RefreshModels))
    );
    assert_eq!(
        handle_overlay_effects(&mut store, OverlayEvent::Close),
        [] as [StateEffect; 0]
    );
    assert_eq!(store.ui_view.overlay, picker);
    Ok(())
}

#[test]
fn reordered_results_keep_the_target_and_ignore_outdated_switch_replies() -> Result<(), &'static str>
{
    let mut store = fixture_store();
    set_picker(&mut store, "a", 1);
    open_role(&mut store);
    let mut reordered = store.config.models.clone();
    reordered.swap(0, 1);
    let newer = configured_snapshot(&reordered, 3, store.config.profiles.clone(), None);
    let effects = handle_overlay_effects(&mut store, OverlayEvent::Confirm);
    let [StateEffect::EditModelConfig { id, .. }] = effects.as_slice() else {
        return Err("expected one role edit");
    };
    let stale = configured_snapshot(
        &store.config.models,
        2,
        vec![profile("default", "flash:beta", true)],
        None,
    );
    apply_configured_models(&mut store, newer);
    config_result(&mut store, *id, Ok(stale), Instant::now(), &mut Vec::new());
    assert_eq!(store.config.core_config_revision, Some(3));
    assert!(store.ui_view.toast.is_none());
    assert!(store.config.model_roles(&store.config.models[1]).manager);
    assert!(matches!(
        &store.ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { picker }) if picker.selected == 0 && picker.query == "a"
    ));
    Ok(())
}

#[test]
fn manager_change_activates_new_default_even_with_same_revision() -> Result<(), String> {
    let mut store = fixture_store();
    store
        .config
        .profiles
        .push(profile("custom-flash", "flash:beta", false));
    set_cursor(&mut store, 1);
    let picker = store.ui_view.overlay.clone();
    open_role(&mut store);
    let effects = handle_overlay_effects(&mut store, OverlayEvent::Confirm);
    let Some(StateEffect::EditModelConfig { id, request }) = effects.first() else {
        return Err("expected SetHybridRoles request".to_owned());
    };
    assert_eq!(
        request.edit,
        ModelConfigEdit::SetHybridRoles {
            manager: Some(("beta".to_owned(), "flash".to_owned())),
            worker: DelegateRoleChange::Unchanged,
        }
    );
    let mut new_default = profile("vela-model:beta/flash", "flash:beta", true);
    new_default.thinking_effort = Some(ThinkingEffort::High);
    let models = store.config.models.clone();
    let snap = configured_snapshot(
        &models,
        1,
        vec![new_default, profile("custom-flash", "flash:beta", false)],
        None,
    );
    let mut reply_effects = Vec::new();
    config_result(
        &mut store,
        *id,
        Ok(snap),
        Instant::now(),
        &mut reply_effects,
    );
    assert_eq!(store.ui_view.overlay, picker);
    assert_eq!(
        store
            .config
            .active_override
            .active_profile_id
            .as_ref()
            .map(ProfileId::as_str),
        Some("vela-model:beta/flash")
    );
    Ok(())
}
