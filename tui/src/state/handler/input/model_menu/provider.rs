//! Provider form focus helpers, saving, and removal submissions.

use vela_core::auth::providers::AuthFlowKind;
use vela_protocol::SecretString;
use vela_protocol::contracts::config::{
    ModelConfigEdit, OAuthBinding, OPENROUTER_API_BASE_URL, ProviderCredential,
};

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::store::model_menu::{Action, AfterSave, Auth, FormField, Frame, ModelMenu, Page};
use crate::state::store::{AppStore, ConfigSlice};

use super::actions::submit;
use super::show_error;

pub(super) fn focus_api_key(frame: &mut Frame, store: &AppStore) {
    if let Some(index) = frame
        .rows(&store.config)
        .iter()
        .position(|row| matches!(row.action, Some(Action::Field(FormField::ApiKey))))
    {
        frame.picker.selected = index;
    }
}

pub(super) fn focus_start_oauth(frame: &mut Frame, store: &AppStore) {
    if let Some(index) = frame
        .rows(&store.config)
        .iter()
        .position(|row| matches!(row.action, Some(Action::StartOAuth)))
    {
        frame.picker.selected = index;
    }
}

pub(super) fn focus_save_and_models(frame: &mut Frame, config: &ConfigSlice) {
    if let Some(index) = frame
        .rows(config)
        .iter()
        .position(|row| matches!(row.action, Some(Action::SaveProvider(true))))
    {
        frame.picker.selected = index;
    }
}

pub(super) fn unique_provider_name(base: &str, config: &ConfigSlice) -> String {
    if !config.providers.contains_key(base) {
        return base.to_owned();
    }
    (2..=config.providers.len().saturating_add(2))
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !config.providers.contains_key(candidate))
        .unwrap_or_else(|| base.to_owned())
}

pub(super) fn save_provider(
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
            if form.provisioned_openrouter_key
                && url.trim_end_matches('/') != OPENROUTER_API_BASE_URL
            {
                show_error(menu, UiText::key("model-oauth-openrouter-base-url"));
                return;
            }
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
        Auth::OAuth => {
            let Some(spec) = form.oauth_spec() else {
                show_error(menu, UiText::key("model-oauth-required"));
                return;
            };
            let Some(scheme) = spec
                .scheme
                .filter(|_| spec.flow != AuthFlowKind::PkceApiKey)
            else {
                show_error(menu, UiText::key("model-oauth-required"));
                return;
            };
            let raw_account = form.oauth_account.buffer.as_str().trim();
            let account = if raw_account.is_empty() {
                "default".to_owned()
            } else {
                raw_account.to_owned()
            };
            let available = form.oauth_ready
                || store
                    .config
                    .oauth_accounts
                    .contains(&(scheme, account.clone()));
            if !available {
                show_error(menu, UiText::key("model-oauth-required"));
                return;
            }
            ProviderCredential::OAuth(OAuthBinding { scheme, account })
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

pub(super) fn remove(store: &AppStore, menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use vela_protocol::contracts::config::{ModelProtocol, ProviderProtocols, ProviderSummary};

    use crate::config::TuiConfig;
    use crate::contracts::OverlayEvent;
    use crate::state::store::{ActiveOverlay, AppStore};

    use super::super::{handle, open};
    use super::*;

    #[test]
    fn manage_page_delete_shortcut_opens_remove_for_selected_provider() -> Result<(), &'static str>
    {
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
        use vela_protocol::contracts::config::ProfileSummary;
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
}
