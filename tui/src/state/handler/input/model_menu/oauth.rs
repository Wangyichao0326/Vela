//! OAuth login waiting shortcuts, callback submission, and lifecycle result handlers.

use vela_core::auth::providers::AuthFlowKind;
use vela_protocol::contracts::config::OPENROUTER_API_BASE_URL;

use crate::contracts::OverlayEvent;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::oauth::{OAuthResult, OAuthTarget};
use crate::state::store::model_menu::{Auth, Frame, ModelMenu, OAuthLoginState, OAuthStage, Page};
use crate::state::store::{ActiveOverlay, AppStore};

use super::provider::focus_save_and_models;
use super::text_edit::paste_oauth_callback;
use super::{next_request, show_error};

pub(super) fn handle_oauth_waiting_event(
    menu: &mut ModelMenu,
    event: &OverlayEvent,
    editing_callback: bool,
    effects: &mut Vec<StateEffect>,
) -> bool {
    let Some(Frame {
        page: Page::OAuthLogin(login),
        picker,
        status,
        ..
    }) = menu.pages.last_mut()
    else {
        return false;
    };
    let Some(auth_url) = login.auth_url().map(str::to_owned) else {
        return false;
    };
    if let Some(user_code) = login.user_code().map(str::to_owned) {
        return handle_device_code_shortcut(
            login.id,
            (&auth_url, &user_code),
            event,
            status,
            effects,
        );
    }
    if editing_callback {
        if matches!(event, OverlayEvent::Confirm) {
            submit_oauth_callback(menu, effects);
            return true;
        }
        return false;
    }
    match event {
        OverlayEvent::FilterChar('o' | 'O') => {
            effects.push(StateEffect::OpenOAuthUrl { id: login.id });
            *status = vec![UiText::key("model-oauth-reopened")];
        }
        OverlayEvent::FilterChar('c' | 'C') => {
            effects.push(StateEffect::CopyText {
                text: auth_url,
                dismiss: false,
            });
            *status = vec![UiText::key("model-oauth-copied")];
        }
        OverlayEvent::FilterChar('p' | 'P') => {
            login.manual = true;
            picker.selected = 0;
            status.clear();
        }
        OverlayEvent::Paste(text) => paste_oauth_callback(menu, text.expose()),
        _ => return false,
    }
    true
}

fn handle_device_code_shortcut(
    id: u64,
    (auth_url, user_code): (&str, &str),
    event: &OverlayEvent,
    status: &mut Vec<UiText>,
    effects: &mut Vec<StateEffect>,
) -> bool {
    match event {
        OverlayEvent::FilterChar('o' | 'O') => {
            effects.push(StateEffect::OpenOAuthUrl { id });
            *status = vec![UiText::key("model-oauth-reopened")];
        }
        OverlayEvent::FilterChar('c' | 'C') => {
            effects.push(StateEffect::CopyText {
                text: user_code.to_owned(),
                dismiss: false,
            });
            *status = vec![UiText::key("model-oauth-code-copied")];
        }
        OverlayEvent::FilterChar('u' | 'U') => {
            effects.push(StateEffect::CopyText {
                text: auth_url.to_owned(),
                dismiss: false,
            });
            *status = vec![UiText::key("model-oauth-copied")];
        }
        _ => return false,
    }
    true
}

pub(super) fn start_oauth(menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(Frame {
        page: Page::ProviderForm(form),
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    let Some(spec) = form.oauth_spec() else {
        show_error(menu, UiText::key("model-oauth-required"));
        return;
    };
    if spec.flow == AuthFlowKind::PkceApiKey
        && form.url.buffer.as_str().trim().trim_end_matches('/') != OPENROUTER_API_BASE_URL
    {
        show_error(menu, UiText::key("model-oauth-openrouter-base-url"));
        return;
    }
    let raw = form.oauth_account.buffer.as_str().trim();
    let account = if raw.is_empty() {
        "default".to_owned()
    } else {
        raw.to_owned()
    };
    let target = OAuthTarget {
        preset_id: spec.preset_id,
        account,
    };
    let id = next_request();
    effects.push(StateEffect::StartOAuth {
        id,
        target: target.clone(),
    });
    menu.pages
        .push(Frame::new(Page::OAuthLogin(OAuthLoginState::new(
            id, target,
        ))));
}

pub(super) fn submit_oauth_callback(menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(frame) = menu.pages.last_mut() else {
        return;
    };
    let Page::OAuthLogin(login) = &frame.page else {
        return;
    };
    let raw = login.callback.buffer.as_str().trim().to_owned();
    if raw.is_empty() {
        frame.status = vec![UiText::key("model-oauth-callback-required")];
        return;
    }
    effects.push(StateEffect::SubmitOAuthCallback {
        id: login.id,
        callback_url: raw,
    });
    frame.status.clear();
}

pub(super) fn retry_oauth(menu: &mut ModelMenu, effects: &mut Vec<StateEffect>) {
    let Some(frame) = menu.pages.last_mut() else {
        return;
    };
    let Page::OAuthLogin(login) = &mut frame.page else {
        return;
    };
    let id = next_request();
    login.id = id;
    login.stage = OAuthStage::Starting;
    login.manual = false;
    login.callback.buffer.set_text(String::new(), false);
    frame.picker.selected = 0;
    frame.status.clear();
    effects.push(StateEffect::StartOAuth {
        id,
        target: login.target.clone(),
    });
}

pub(in crate::state::handler) fn oauth_started(
    store: &mut AppStore,
    id: u64,
    auth_url: String,
    browser_opened: bool,
) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(Frame {
        page: Page::OAuthLogin(login),
        picker,
        status,
        ..
    }) = menu.pages.last_mut()
    else {
        return;
    };
    if login.id != id {
        return;
    }
    login.manual = !browser_opened;
    login.stage = OAuthStage::Waiting {
        auth_url,
        browser_opened,
    };
    picker.selected = 0;
    status.clear();
}

pub(in crate::state::handler) fn oauth_device_code(
    store: &mut AppStore,
    id: u64,
    stage: OAuthStage,
) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(Frame {
        page: Page::OAuthLogin(login),
        picker,
        status,
        ..
    }) = menu.pages.last_mut()
    else {
        return;
    };
    if login.id != id {
        return;
    }
    login.stage = stage;
    picker.selected = 0;
    status.clear();
}

pub(in crate::state::handler) fn oauth_finished(
    store: &mut AppStore,
    id: u64,
    outcome: Result<OAuthResult, String>,
) {
    let Some(ActiveOverlay::ModelManager(menu)) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(Frame {
        page: Page::OAuthLogin(login),
        ..
    }) = menu.pages.last()
    else {
        return;
    };
    if login.id != id {
        return;
    }
    match outcome {
        Err(error) => {
            if let Some(Frame {
                page: Page::OAuthLogin(login),
                status,
                ..
            }) = menu.pages.last_mut()
            {
                login.stage = OAuthStage::Failed(error);
                status.clear();
            }
        }
        Ok(result) => {
            menu.pages.pop();
            if let Some(Frame {
                page: Page::ProviderForm(form),
                status,
                dirty,
                ..
            }) = menu.pages.last_mut()
            {
                match result {
                    OAuthResult::Stored {
                        scheme,
                        account,
                        label,
                    } => {
                        let display = label.unwrap_or_else(|| account.clone());
                        store
                            .config
                            .oauth_accounts
                            .insert((scheme, account.clone()));
                        form.auth = Auth::OAuth;
                        form.oauth_ready = true;
                        form.oauth_label = Some(display.clone());
                        form.oauth_account.buffer.set_text(account, false);
                        *status = vec![UiText::with_args(
                            "model-oauth-connected",
                            [("account", display)],
                        )];
                    }
                    OAuthResult::ApiKey { api_key } => {
                        form.auth = Auth::Inline;
                        form.key.buffer.set_text(api_key.expose().to_owned(), false);
                        form.provisioned_openrouter_key = true;
                        *status = vec![UiText::key("model-oauth-openrouter-ready")];
                    }
                }
                *dirty = true;
                if let Some(frame) = menu.pages.last_mut() {
                    focus_save_and_models(frame, &store.config);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use vela_protocol::SecretString;
    use vela_protocol::contracts::config::{
        ModelConfigEdit, ModelProtocol, OAuthBinding, ProviderCredential, ProviderProtocols,
    };

    use crate::config::TuiConfig;
    use crate::state::store::model_menu::{Action, ProviderForm, presets};

    use super::super::actions::perform;
    use super::super::{handle, open};
    use super::*;

    #[test]
    fn oauth_auth_cycle_login_cancel_and_completion() -> Result<(), Box<dyn std::error::Error>> {
        let mut store = sample_presets_store();
        let all_presets = presets(&store.config);
        let openai_preset = &all_presets[0];
        let openrouter_preset = &all_presets[1];
        let deepseek_preset = &all_presets[2];

        assert!(ProviderForm::new(Some(openai_preset), &store.config).supports_oauth());
        assert!(ProviderForm::new(Some(openrouter_preset), &store.config).supports_oauth());
        assert!(!ProviderForm::new(Some(deepseek_preset), &store.config).supports_oauth());

        let mut form = ProviderForm::new(Some(openai_preset), &store.config);
        form.auth = Auth::OAuth;
        open(&mut store, Page::ProviderForm(form));
        let mut effects = Vec::new();
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            perform(
                &mut store,
                &mut menu,
                Action::StartOAuth,
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        let id = match effects.first() {
            Some(StateEffect::StartOAuth { id, .. }) => *id,
            other => return Err(format!("expected StartOAuth effect, got {other:?}").into()),
        };
        oauth_started(&mut store, id, "https://auth.openai.com/test".into(), false);
        oauth_finished(
            &mut store,
            id,
            Ok(OAuthResult::Stored {
                scheme: vela_protocol::contracts::config::OAuthScheme::OpenAiChatGpt,
                account: "work".into(),
                label: Some("alice@example.com".into()),
            }),
        );
        let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay else {
            return Err("expected ModelManager overlay".into());
        };
        let Some(frame) = menu.pages.last() else {
            return Err("expected ProviderForm frame".into());
        };
        let Page::ProviderForm(form) = &frame.page else {
            return Err("expected ProviderForm after OAuth finished".into());
        };
        assert!(form.oauth_ready);
        assert_eq!(form.oauth_label.as_deref(), Some("alice@example.com"));
        assert_eq!(form.oauth_account.buffer.as_str(), "work");
        assert_eq!(
            frame.status.first(),
            Some(&UiText::with_args(
                "model-oauth-connected",
                [("account", "alice@example.com")],
            ))
        );
        let rows = frame.rows(&store.config);
        assert!(matches!(
            rows.get(frame.picker.selected)
                .and_then(|r| r.action.as_ref()),
            Some(Action::SaveProvider(true))
        ));
        assert!(rows.iter().any(|r| {
            matches!(r.action, Some(Action::StartOAuth))
                && r.detail
                    .as_ref()
                    .is_some_and(|d| d.message_id() == Some("model-oauth-status-connected"))
        }));
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn oauth_waiting_auto_mode_hides_url_supports_shortcuts_and_direct_paste_submit()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = AppStore::default();
        let target = OAuthTarget {
            preset_id: "openai",
            account: "default".into(),
        };
        let auth_url = "https://auth.openai.com/api/accounts/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A35937%2Fcallback&state=s1";
        open(
            &mut store,
            Page::OAuthLogin(OAuthLoginState::new(7, target)),
        );
        oauth_started(&mut store, 7, auth_url.into(), true);

        let mut effects = Vec::new();
        handle(
            &mut store,
            OverlayEvent::FilterChar('c'),
            Instant::now(),
            &mut effects,
        );
        assert!(matches!(
            effects.as_slice(),
            [StateEffect::CopyText { text, dismiss: false }] if text == auth_url
        ));

        if let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay
            && let Some(frame) = menu.pages.last()
        {
            let context = frame
                .context(&store.config)
                .into_iter()
                .map(|t| t.display(crate::config::UiLanguage::English).into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!context.contains("response_type=code"));
            assert!(context.contains("http://127.0.0.1:35937/callback"));
        } else {
            return Err("expected OAuthLogin frame".into());
        }

        effects.clear();
        handle(
            &mut store,
            OverlayEvent::FilterChar('o'),
            Instant::now(),
            &mut effects,
        );
        assert_eq!(effects, vec![StateEffect::OpenOAuthUrl { id: 7 }]);

        let callback = "http://127.0.0.1:35937/callback?code=abc&state=s1";
        effects.clear();
        handle(
            &mut store,
            OverlayEvent::Paste(SecretString::new(callback)),
            Instant::now(),
            &mut effects,
        );
        if let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay
            && let Some(frame) = menu.pages.last()
            && let Page::OAuthLogin(login) = &frame.page
        {
            assert!(login.manual);
            assert_eq!(login.callback.buffer.as_str(), callback);
            let ctx = frame
                .context(&store.config)
                .into_iter()
                .map(|t| t.display(crate::config::UiLanguage::English).into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(ctx.contains("Authorization code detected"));
        } else {
            return Err("expected manual OAuthLogin frame after paste".into());
        }

        effects.clear();
        handle(
            &mut store,
            OverlayEvent::Confirm,
            Instant::now(),
            &mut effects,
        );
        assert_eq!(
            effects,
            vec![StateEffect::SubmitOAuthCallback {
                id: 7,
                callback_url: callback.into(),
            }]
        );
        Ok(())
    }

    fn sample_presets_store() -> AppStore {
        use vela_protocol::contracts::config::{ModelPresets, ProviderPreset};

        let mut store = AppStore::default();
        let make_preset = |id: &str, name: &str, proto| ProviderPreset {
            id: id.into(),
            name: name.into(),
            available: true,
            protocols: ProviderProtocols::single(proto),
            base_url: "https://example.com/v1".into(),
            api_key_env: None,
            models: Vec::new(),
        };
        store.config.presets = Some(std::sync::Arc::new(ModelPresets {
            providers: vec![
                make_preset("openai", "OpenAI", ModelProtocol::Responses),
                make_preset("openrouter", "OpenRouter", ModelProtocol::ChatCompletions),
                make_preset("deepseek", "DeepSeek", ModelProtocol::ChatCompletions),
            ],
            ..Default::default()
        }));
        store
    }

    #[test]
    fn preset_picker_groups_oauth_and_api_sections() {
        let store = sample_presets_store();
        let (all_rows, oauth_count) =
            crate::state::store::model_menu::preset_rows_grouped(&store.config, "");
        assert_eq!(oauth_count, 2);
        assert!(matches!(
            all_rows[0].action,
            Some(Action::ProviderPresetOAuth("openai"))
        ));
        assert!(matches!(
            all_rows[1].action,
            Some(Action::ProviderPresetOAuth("openrouter"))
        ));
        assert!(all_rows.iter().all(|row| row.detail.is_none()));

        let (chatgpt_rows, chatgpt_oauth) =
            crate::state::store::model_menu::preset_rows_grouped(&store.config, "chatgpt");
        assert_eq!((chatgpt_oauth, chatgpt_rows.len()), (1, 2));

        let (oauth_rows, only_oauth) =
            crate::state::store::model_menu::preset_rows_grouped(&store.config, "oauth");
        assert_eq!((only_oauth, oauth_rows.len()), (2, 3));
    }

    #[test]
    fn oauth_preset_shortcut_opens_oauth_form_and_focuses_login()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = sample_presets_store();
        open(&mut store, Page::Presets);
        let mut effects = Vec::new();
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            perform(
                &mut store,
                &mut menu,
                Action::ProviderPresetOAuth("openai"),
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay else {
            return Err("missing model manager".into());
        };
        let frame = menu.pages.last().ok_or("missing provider form frame")?;
        let Page::ProviderForm(form) = &frame.page else {
            return Err("expected ProviderForm".into());
        };
        assert_eq!(form.auth, Auth::OAuth);
        assert_eq!(form.name.buffer.as_str(), "openai-sub");
        let rows = frame.rows(&store.config);
        assert!(matches!(
            rows[frame.picker.selected].action,
            Some(Action::StartOAuth)
        ));
        Ok(())
    }

    fn copilot_device_store() -> AppStore {
        use vela_protocol::contracts::config::{ModelPresets, ProviderPreset};

        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.core_config_revision = Some(1);
        let make = |id: &str, name: &str| ProviderPreset {
            id: id.into(),
            name: name.into(),
            available: true,
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            base_url: "https://api.individual.githubcopilot.com".into(),
            api_key_env: None,
            models: Vec::new(),
        };
        store.config.presets = Some(std::sync::Arc::new(ModelPresets {
            providers: vec![
                make("xai", "xAI"),
                make("kimi-code-plan-cn", "Kimi Code CN"),
                make("kimi-code-plan-global", "Kimi Code Global"),
                make("github-copilot", "GitHub Copilot"),
            ],
            ..Default::default()
        }));
        store
    }

    fn start_copilot_device_login(
        store: &mut AppStore,
    ) -> Result<(u64, Vec<StateEffect>), Box<dyn std::error::Error>> {
        open(store, Page::Presets);
        let mut effects = Vec::new();
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            perform(
                store,
                &mut menu,
                Action::ProviderPresetOAuth("github-copilot"),
                Instant::now(),
                &mut effects,
            );
            perform(
                store,
                &mut menu,
                Action::StartOAuth,
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        let login_id = effects
            .iter()
            .find_map(|e| match e {
                StateEffect::StartOAuth { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or("missing StartOAuth effect")?;
        oauth_device_code(
            store,
            login_id,
            OAuthStage::DeviceCode {
                verification_uri: "https://github.com/login/device".into(),
                user_code: "WXYZ-1234".into(),
                browser_opened: false,
                expires_in_secs: 900,
            },
        );
        Ok((login_id, effects))
    }

    #[test]
    fn device_flow_shows_unofficial_notice_and_copy_shortcuts()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = copilot_device_store();
        let (rows, oauth_count) =
            crate::state::store::model_menu::preset_rows_grouped(&store.config, "copilot");
        assert_eq!(oauth_count, 1);
        assert!(matches!(
            rows[0].action,
            Some(Action::ProviderPresetOAuth("github-copilot"))
        ));
        let (_, mut effects) = start_copilot_device_login(&mut store)?;
        assert!(effects.contains(&StateEffect::RefreshOAuthAccounts));
        let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay else {
            return Err("expected DeviceCode frame".into());
        };
        let frame = menu.pages.last().ok_or("missing frame")?;
        let ctx = frame
            .context(&store.config)
            .into_iter()
            .map(|t| t.display(crate::config::UiLanguage::English).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(ctx.contains("community/unofficial") && ctx.contains("WXYZ-1234"));

        effects.clear();
        handle(
            &mut store,
            OverlayEvent::FilterChar('c'),
            Instant::now(),
            &mut effects,
        );
        assert_eq!(
            effects,
            vec![StateEffect::CopyText {
                text: "WXYZ-1234".into(),
                dismiss: false
            }]
        );
        effects.clear();
        handle(
            &mut store,
            OverlayEvent::FilterChar('u'),
            Instant::now(),
            &mut effects,
        );
        assert_eq!(
            effects,
            vec![StateEffect::CopyText {
                text: "https://github.com/login/device".into(),
                dismiss: false
            }]
        );
        Ok(())
    }

    #[test]
    fn oauth_save_uses_target_scheme_instead_of_hardcoding_openai()
    -> Result<(), Box<dyn std::error::Error>> {
        use vela_protocol::contracts::config::OAuthScheme;

        let mut store = copilot_device_store();
        let (login_id, _) = start_copilot_device_login(&mut store)?;
        oauth_finished(
            &mut store,
            login_id,
            Ok(OAuthResult::Stored {
                scheme: OAuthScheme::GitHubCopilot,
                account: "default".into(),
                label: Some("octocat".into()),
            }),
        );
        let mut effects = Vec::new();
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            perform(
                &mut store,
                &mut menu,
                Action::SaveProvider(false),
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        let saved = effects.iter().find_map(|e| match e {
            StateEffect::EditModelConfig { request, .. } => Some(&request.edit),
            _ => None,
        });
        assert!(matches!(
            saved,
            Some(ModelConfigEdit::AddProvider {
                credential: ProviderCredential::OAuth(OAuthBinding {
                    scheme: OAuthScheme::GitHubCopilot,
                    ..
                }),
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn openrouter_oauth_rejects_custom_base_url_before_start_and_save()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = sample_presets_store();
        store.config.core_config_revision = Some(1);
        let openrouter_preset = &presets(&store.config)[1];
        let mut form = ProviderForm::new(Some(openrouter_preset), &store.config);
        form.auth = Auth::OAuth;
        form.url
            .buffer
            .set_text("https://evil.example/v1".to_owned(), false);
        open(&mut store, Page::ProviderForm(form));

        let mut effects = Vec::new();
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            perform(
                &mut store,
                &mut menu,
                Action::StartOAuth,
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        assert_eq!(effects, [] as [StateEffect; 0]);
        if let Some(ActiveOverlay::ModelManager(menu)) = &store.ui_view.overlay
            && let Some(frame) = menu.pages.last()
        {
            assert_eq!(
                frame.status.first().and_then(UiText::message_id),
                Some("model-oauth-openrouter-base-url")
            );
        } else {
            return Err("expected ProviderForm frame with status".into());
        }

        // Also block saving a freshly provisioned key if the user changes base_url afterwards.
        if let Some(ActiveOverlay::ModelManager(mut menu)) = store.ui_view.overlay.take() {
            if let Some(Frame {
                page: Page::ProviderForm(form),
                ..
            }) = menu.pages.last_mut()
            {
                form.auth = Auth::Inline;
                form.key.buffer.set_text("sk-or-v1-test".to_owned(), false);
                form.provisioned_openrouter_key = true;
            }
            perform(
                &mut store,
                &mut menu,
                Action::SaveProvider(false),
                Instant::now(),
                &mut effects,
            );
            store.ui_view.overlay = Some(ActiveOverlay::ModelManager(menu));
        }
        assert_eq!(effects, [] as [StateEffect; 0]);
        Ok(())
    }
}
