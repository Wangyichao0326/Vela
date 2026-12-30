//! Handling of completed `ConfigEditModels` replies for the model manager.

use std::collections::BTreeSet;
use std::time::Instant;

use vela_protocol::contracts::config::ConfiguredModels;

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::handler::command::{persist_default_model, select_model};
use crate::state::handler::core::management::apply_configured_models;
use crate::state::handler::push_toast;
use crate::state::store::model_menu::{AfterSave, Frame, Page, Pending, Saved};
use crate::state::store::{ActiveOverlay, AppStore, ToastLevel};

use super::show_error;

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "the config-write outcome paths (follow-up page, probe, error toast) all share one state-restoration sequence"
)]
pub(in crate::state::handler) fn config_result(
    store: &mut AppStore,
    id: u64,
    outcome: Result<ConfiguredModels, String>,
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
            Some(Pending::Save { id: pending, after }) if *pending == id => {
                Some(after.as_ref().clone())
            }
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
                apply_configured_models(store, configured);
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
                push_toast(
                    store,
                    ToastLevel::Error,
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
            let stale = store
                .config
                .core_config_revision
                .is_some_and(|rev| rev > configured.revision);
            if let AfterSave::Role { manager } = &after
                && !stale
            {
                super::roles::apply_result(store, configured, manager.as_ref());
            } else {
                apply_configured_models(store, configured);
            }
            if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() {
                menu.pending = None;
                if let Some(frame) = menu.pages.last_mut() {
                    frame.dirty = false;
                }
            }
            match after {
                AfterSave::Thinking(_) | AfterSave::Role { .. } => {
                    let message = match after {
                        AfterSave::Role {
                            manager: Some(model),
                        } => UiText::with_args(
                            "model-switched",
                            [("provider", model.provider), ("model", model.model_id)],
                        ),
                        AfterSave::Role { manager: None } => UiText::key("model-hybrid-saved"),
                        _ => UiText::key("model-thinking-saved"),
                    };
                    if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut()
                    {
                        let root = menu.root.take();
                        super::restore_picker(store, root);
                    }
                    if !stale {
                        push_toast(store, ToastLevel::Info, message, now, effects);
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

#[cfg(test)]
mod tests {
    use vela_protocol::ThinkingCapability;
    use vela_protocol::contracts::config::{ModelConfigEdit, ModelProtocol, ProviderProtocols};

    use crate::config::TuiConfig;
    use crate::contracts::OverlayEvent;

    use super::super::{handle, open};
    use super::*;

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
        ) -> ConfiguredModels {
            use std::sync::Arc;
            use vela_protocol::PolicyMode;
            use vela_protocol::contracts::config::{ModelPresets, PresetSyncStatus};

            let mut profiles = Self::profiles(m1_effort, m2_effort);
            for (idx, profile) in profiles.iter_mut().enumerate() {
                profile.is_default = idx == default_index;
            }
            ConfiguredModels {
                presets: Arc::new(ModelPresets::default()),
                sync_status: PresetSyncStatus::default(),
                policy_mode: Some(PolicyMode::WorkspaceAuto),
                hybrid: vela_protocol::contracts::config::HybridSummary::default(),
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
    fn thinking_page_right_updates_inactive_model_without_switching_manager()
    -> Result<(), &'static str> {
        use crate::state::store::PickerState;
        use vela_protocol::ThinkingEffort::Low;

        let mut fixture = ThinkingFixture::new();
        let now = Instant::now();
        let mut effects = Vec::new();
        fixture.store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
            picker: PickerState {
                query: "m".into(),
                selected: 1,
            },
        });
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
                make_default: false,
            }
        );
        let updated = fixture.configured(2, Some(Low), Some(Low), 0);
        config_result(&mut fixture.store, id, Ok(updated), now, &mut effects);
        assert_eq!(
            fixture.store.ui_view.overlay,
            Some(ActiveOverlay::ModelPicker {
                picker: PickerState {
                    query: "m".into(),
                    selected: 1,
                },
            })
        );
        assert_eq!(fixture.active_summary(), Some(("m1", Some(Low))));
        assert_eq!(
            fixture.toast_text(),
            Some(UiText::key("model-thinking-saved").display(fixture.store.config.language()))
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
                make_default: false,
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
