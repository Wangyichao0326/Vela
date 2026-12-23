//! Apply preset changes without resetting the model menu, its search or active configuration.
use std::{sync::Arc, time::Instant};
use vela_protocol::contracts::config::ModelPresets;

use super::super::push_toast;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::{
    ActiveOverlay, AppStore, ToastLevel,
    model_menu::{Action, Page, Row},
};

#[derive(PartialEq, Eq)]
enum Selection<'a> {
    Preset(&'a str),
    ToggleAll,
    Custom,
    Save,
}

fn key(row: &Row) -> Option<Selection<'_>> {
    match row.action.as_ref()? {
        Action::ProviderPreset(Some(id)) | Action::Mark(id) => Some(Selection::Preset(id)),
        Action::ToggleAll => Some(Selection::ToggleAll),
        Action::ProviderPreset(None) | Action::Open(_) => Some(Selection::Custom),
        Action::AddSelected => Some(Selection::Save),
        _ => None,
    }
}

pub(super) fn replace_snapshot(store: &mut AppStore, snapshot: Arc<ModelPresets>) {
    let config = &mut store.config;
    if config
        .presets
        .as_ref()
        .is_some_and(|old| old.revision >= snapshot.revision)
    {
        return;
    }
    if let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() {
        for frame in &mut menu.pages {
            if !matches!(frame.page, Page::Presets | Page::Models { .. }) {
                continue;
            }
            let old_rows = frame.rows(config);
            let anchor = old_rows.get(frame.picker.selected).and_then(key);
            let old = config.presets.replace(snapshot.clone());
            if let Page::Models { provider, selected } = &mut frame.page {
                let models = crate::state::store::model_menu::model_presets(config, provider);
                selected.retain(|id| {
                    models.iter().any(|m| m.id == *id) && !config.model_deprecated(provider, id)
                });
                frame.dirty = !selected.is_empty();
            }
            let rows = frame.rows(config);
            frame.picker.selected = anchor
                .and_then(|id| rows.iter().position(|row| key(row).as_ref() == Some(&id)))
                .unwrap_or_else(|| frame.picker.selected.min(rows.len().saturating_sub(1)));
            config.presets = old;
        }
    }
    config.presets = Some(snapshot);
}

pub(super) fn finished(
    store: &mut AppStore,
    result: Result<(), String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let (level, message) = match result {
        Ok(()) => (ToastLevel::Info, UiText::key("model-catalog-updated")),
        Err(error) => (
            ToastLevel::Warn,
            UiText::with_args("load-presets-failed", [("error", error)]),
        ),
    };
    push_toast(store, level, message, now, effects);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiConfig;
    use crate::state::store::model_menu::{Frame, ModelMenu};
    use vela_protocol::contracts::config::{
        ModelProtocol, ModelSpec, ProviderPreset, ProviderProtocols,
    };

    fn snapshot(revision: u64, ids: &[&str]) -> Arc<ModelPresets> {
        Arc::new(ModelPresets {
            revision,
            metadata: std::collections::BTreeMap::new(),
            providers: vec![ProviderPreset {
                id: "example".into(),
                name: "Example".into(),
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
        })
    }

    #[test]
    fn replacement_preserves_search_and_selection_by_id() -> Result<(), &'static str> {
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.providers.insert(
            "work".into(),
            vela_protocol::contracts::config::ProviderSummary {
                template_protocols: std::collections::BTreeMap::new(),
                preset_id: Some("example".into()),
                protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            },
        );
        store.config.presets = Some(snapshot(1, &["model-a", "model-b", "model-c"]));
        let mut frame = Frame::new(Page::Models {
            provider: "work".into(),
            selected: ["model-a".into(), "model-b".into(), "model-c".into()].into(),
        });
        frame.picker.query = "model".into();
        frame.picker.selected = 2;
        store.ui_view.overlay = Some(ActiveOverlay::ModelManager(Box::new(ModelMenu {
            root: None,
            pages: vec![frame],
            pending: None,
        })));
        let mut update = snapshot(2, &["other", "model-b", "model-a"]);
        Arc::make_mut(&mut update)
            .metadata
            .entry("example".into())
            .or_default()
            .entry("model-a".into())
            .or_default()
            .deprecated = true;
        replace_snapshot(&mut store, update);
        let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay else {
            return Err("picker closed");
        };
        let current = &menu.pages[0];
        assert_eq!(current.picker.query, "model");
        assert_eq!(current.picker.selected, 1);
        let Page::Models { selected, .. } = &current.page else {
            return Err("menu changed");
        };
        assert_eq!(selected.len(), 1);
        assert!(selected.contains("model-b"));
        Ok(())
    }
}
