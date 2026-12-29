//! Preset model multi-selection and custom model form submissions.

use vela_protocol::ThinkingCapability;
use vela_protocol::contracts::config::{CustomModel, ModelConfigEdit};

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::AppStore;
use crate::state::store::model_menu::{
    AfterSave, Frame, ModelMenu, Page, model_presets, selectable_preset_ids,
};

use super::actions::submit;
use super::show_error;

pub(super) fn toggle_all(store: &AppStore, menu: &mut ModelMenu) {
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

pub(super) fn add_selected(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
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

pub(super) fn save_custom(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Instant;

    use vela_protocol::contracts::config::{ModelProtocol, ProviderProtocols};

    use crate::config::TuiConfig;
    use crate::contracts::OverlayEvent;
    use crate::state::store::ActiveOverlay;
    use crate::state::store::model_menu::ModelForm;

    use super::super::{handle, open};
    use super::*;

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
}
