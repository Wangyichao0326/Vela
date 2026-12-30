use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use vela_protocol::contracts::config::{
    ConfiguredModels, HybridSummary, ModelPresets, ModelProtocol, PresetSyncStatus, ProfileSummary,
    ProviderProtocols, ProviderSummary,
};
use vela_protocol::contracts::model::ModelDescriptor;
use vela_protocol::{ModelCapabilities, PolicyMode, ProfileId, ThinkingEffort};

use super::*;
use crate::contracts::{GlobalEvent, OverlayEvent};
use crate::state::commands::CommandRegistry;
use crate::state::store::PickerState;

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

#[test]
fn space_cycles_worker_and_manager_overwriting_and_validating_on_confirm() {
    let mut store = fixture_store();
    let mut effects = Vec::new();

    // Assign Worker to beta/flash (1 Space), then Manager (2nd Space) restores nothing and displaces opus.
    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store);
    let r1 = store.config.model_roles(&store.config.models[1]);
    assert!(r1.worker && !r1.manager);

    cycle_focused_role(&mut store);
    assert!(store.config.model_roles(&store.config.models[1]).manager);
    assert!(!store.config.model_roles(&store.config.models[0]).manager);

    // 3rd Space returns beta/flash to None and restores alpha/opus as Manager.
    cycle_focused_role(&mut store);
    assert!(store.config.model_roles(&store.config.models[0]).manager);
    assert!(!store.config.model_roles(&store.config.models[1]).worker);

    // Assign non-tool-calling model as Worker -> confirm blocks.
    set_cursor(&mut store, 2);
    cycle_focused_role(&mut store);
    assert!(confirm_draft(&mut store, &mut effects));
    assert_eq!(effects, [] as [StateEffect; 0]);
    assert!(
        store
            .config
            .hybrid_draft
            .as_ref()
            .is_some_and(|d| d.error.is_some())
    );

    // Clear no-tools, clear Manager -> confirm blocks with brain/manager required error.
    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store);
    set_cursor(&mut store, 0);
    cycle_focused_role(&mut store);
    assert!(confirm_draft(&mut store, &mut effects));
    assert_eq!(effects, [] as [StateEffect; 0]);
    let err = store
        .config
        .hybrid_draft
        .as_ref()
        .and_then(|d| d.error.as_ref())
        .and_then(UiText::message_id);
    assert_eq!(err, Some("model-role-brain-required"));
}

#[test]
fn confirm_saves_atomic_manager_and_worker_edit_and_closes() -> Result<(), String> {
    let mut store = fixture_store();
    let mut effects = Vec::new();
    let now = Instant::now();

    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store); // Worker = beta/flash
    assert!(confirm_draft(&mut store, &mut effects));
    assert_eq!(effects.len(), 1);
    let StateEffect::EditModelConfig { id, request } = &effects[0] else {
        return Err(format!("expected EditModelConfig, got {:?}", effects[0]));
    };
    assert_eq!(
        request.edit,
        ModelConfigEdit::SetHybridRoles {
            manager: None,
            worker: DelegateRoleChange::Assign {
                provider: "beta".to_owned(),
                model: "flash".to_owned(),
            },
        }
    );
    assert!(owns_request(&store, *id));

    let models = store.config.models.clone();
    let snap = configured_snapshot(
        &models,
        2,
        vec![profile("default", "opus:alpha", true)],
        Some("beta/flash"),
    );
    effects.clear();
    handle_config_result(&mut store, Ok(snap), now, &mut effects);
    assert!(store.ui_view.overlay.is_none());
    assert!(store.config.hybrid_draft.is_none());
    assert_eq!(store.config.hybrid.worker.as_deref(), Some("beta/flash"));
    assert!(
        store
            .ui_view
            .toast
            .as_ref()
            .is_some_and(|t| t.message.message_id() == Some("model-hybrid-saved"))
    );
    Ok(())
}

#[test]
fn discard_and_in_flight_cancel_guards_preserve_consistency() {
    let mut store = fixture_store();
    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store);
    assert!(store.config.hybrid_draft.is_some());
    discard_draft(&mut store);
    assert!(store.config.hybrid_draft.is_none());
    assert!(!store.config.model_roles(&store.config.models[1]).worker);

    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store);
    let effects = handle_overlay_effects(&mut store, OverlayEvent::Confirm);
    assert_eq!(effects.len(), 1);
    let mut g_effects = Vec::new();
    crate::state::handler::input::handle_input(
        &mut store,
        CommandRegistry::builtin(),
        crate::contracts::InputEvent::Global(GlobalEvent::CancelOrDismiss),
        Instant::now(),
        &mut g_effects,
    );
    assert!(is_saving(&store));
    assert!(store.ui_view.overlay.is_some());

    // Failure keeps overlay open and exposes RefreshModels.
    let mut fail_effects = Vec::new();
    handle_config_result(
        &mut store,
        Err("boom".to_owned()),
        Instant::now(),
        &mut fail_effects,
    );
    assert!(store.ui_view.overlay.is_some());
    assert!(
        fail_effects
            .iter()
            .any(|e| matches!(e, StateEffect::RefreshModels))
    );
}

#[test]
fn space_in_non_empty_search_filters_instead_of_cycling_roles() {
    let mut store = fixture_store();
    set_picker(&mut store, "fl", 0);
    let _ = handle_overlay_effects(&mut store, OverlayEvent::FilterChar(' '));
    assert!(store.config.hybrid_draft.is_none());
}

#[test]
fn manager_change_activates_new_default_even_with_same_revision() -> Result<(), String> {
    let mut store = fixture_store();
    store
        .config
        .profiles
        .push(profile("custom-flash", "flash:beta", false));
    set_cursor(&mut store, 1);
    cycle_focused_role(&mut store); // Worker
    cycle_focused_role(&mut store); // Manager
    let effects = handle_overlay_effects(&mut store, OverlayEvent::Confirm);
    let Some(StateEffect::EditModelConfig { request, .. }) = effects.first() else {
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
    handle_config_result(&mut store, Ok(snap), Instant::now(), &mut reply_effects);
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
