//! `ManagementEvent` reducers (session summaries, profiles, models, core config reload, trash).

use std::time::Instant;

use vela_protocol::contracts::config::{ConfiguredModels, GlobalPolicyMode};
use vela_protocol::contracts::session::SessionMeta;

use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::events::ManagementEvent;
use crate::state::store::{AppStore, LocalModelOverride, ResumeTarget, ToastLevel};

use super::super::{push_toast, session_actions};

pub(in crate::state::handler) fn handle_management(
    store: &mut AppStore,
    event: ManagementEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match event {
        ManagementEvent::SessionsChanged { sessions, removed } => {
            super::shared_sessions::refresh(store, sessions, removed, now, effects);
        }
        ManagementEvent::SessionsListed(result) => handle_startup_list(store, result, now, effects),
        ManagementEvent::PresetsChanged => effects.push(StateEffect::RefreshModels),
        ManagementEvent::PresetsRefreshed(result) => {
            super::presets::finished(store, result, now, effects);
        }
        ManagementEvent::ConfiguredModelsLoaded(result) => match result {
            Ok(configured) => {
                if apply_configured_models(store, configured) {
                    super::super::extensions::refresh(store, None, effects);
                }
            }
            Err(err) => push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("load-models-failed", [("error", err)]),
                now,
                effects,
            ),
        },
        ManagementEvent::McpContent { id, result } => {
            super::super::extensions::content(store, id, result, now, effects);
        }
        ManagementEvent::ExtensionsLoaded {
            id,
            result,
            retried,
        } => {
            if id == store.config.extension_request {
                apply_extensions(store, result, retried, now, effects);
            }
        }
        ManagementEvent::ModelConfigEdited { id, outcome } => {
            super::super::input::model_menu::config_result(store, id, outcome, now, effects);
        }
        ManagementEvent::ModelProbeFinished { id, outcome } => {
            super::super::input::model_menu::probe_result(store, id, outcome);
        }
        ManagementEvent::OAuthStarted { .. }
        | ManagementEvent::OAuthDeviceCode { .. }
        | ManagementEvent::OAuthAccountsLoaded { .. }
        | ManagementEvent::OAuthFinished { .. } => handle_oauth_event(store, event),
        ManagementEvent::CoreConfigReloaded(result) => apply_reload(store, result, now, effects),
        ManagementEvent::SessionTrashed {
            session_id,
            outcome,
        } => session_actions::apply_trashed(store, &session_id, outcome, now, effects),
        ManagementEvent::TrashedSessionsListed {
            request_id,
            outcome,
        } => {
            session_actions::apply_trash_list(store, request_id, outcome, now, effects);
        }
        ManagementEvent::SessionRestored {
            session_id,
            outcome,
        } => {
            session_actions::apply_restored(store, session_id, outcome, now, effects);
        }
        ManagementEvent::SessionPurged {
            session_id,
            outcome,
        } => {
            session_actions::apply_purged(store, &session_id, outcome, now, effects);
        }
        ManagementEvent::SessionTrashEmptied { outcomes } => {
            session_actions::apply_emptied_trash(store, outcomes, now, effects);
        }
    }
}

fn handle_oauth_event(store: &mut AppStore, event: ManagementEvent) {
    match event {
        ManagementEvent::OAuthStarted {
            id,
            auth_url,
            browser_opened,
        } => {
            super::super::input::model_menu::oauth_started(store, id, auth_url, browser_opened);
        }
        ManagementEvent::OAuthDeviceCode {
            id,
            verification_uri,
            user_code,
            browser_opened,
            expires_in_secs,
        } => {
            let stage = crate::state::store::model_menu::OAuthStage::DeviceCode {
                verification_uri,
                user_code,
                browser_opened,
                expires_in_secs,
            };
            super::super::input::model_menu::oauth_device_code(store, id, stage);
        }
        ManagementEvent::OAuthAccountsLoaded { accounts } => {
            store.config.oauth_accounts = accounts;
        }
        ManagementEvent::OAuthFinished { id, outcome } => {
            super::super::input::model_menu::oauth_finished(store, id, outcome);
        }
        _ => {}
    }
}

fn handle_startup_list(
    store: &mut AppStore,
    result: Result<Vec<SessionMeta>, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match result {
        Ok(list) => apply_startup_sessions(store, list, now, effects),
        Err(err) => {
            store.sessions.startup_changes = None;
            store.sessions.pending_resume = None;
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("load-sessions-failed", [("error", err)]),
                now,
                effects,
            );
        }
    }
}

fn apply_startup_sessions(
    store: &mut AppStore,
    mut list: Vec<SessionMeta>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if let Some(changes) = store.sessions.startup_changes.take() {
        list.retain(|meta| !changes.contains(&meta.session_id));
    }
    let selected = store
        .working_directory_sessions()
        .nth(store.ui_view.sidebar.selected_index)
        .map(|meta| meta.session_id.clone());
    // A local session can be created or restored before the startup query comes back.
    store
        .sessions
        .summaries
        .retain(|local| !list.iter().any(|meta| meta.session_id == local.session_id));
    store.sessions.summaries.extend(list);
    store.ui_view.sidebar.selected_index =
        session_actions::index_for(store.working_directory_sessions(), selected.as_ref(), 0);
    if let Some(target) = store.sessions.pending_resume.take()
        && store.sessions.active_session_id.is_none()
        && store.sessions.draft.is_none()
    {
        apply_pending_resume(store, &target, now, effects);
        return;
    }
    if store.ui_view.sidebar.open && !super::super::reveal_active_session(store, effects) {
        super::super::reveal_sidebar_cursor(store);
    }
}

fn apply_pending_resume(
    store: &mut AppStore,
    target: &ResumeTarget,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let matched = match target {
        ResumeTarget::Latest => store.working_directory_sessions().next().cloned(),
        ResumeTarget::Query(query) => find_session_match(store, query),
    };
    if let Some(meta) = matched {
        super::super::switch_to_session(store, meta.session_id, effects);
        return;
    }
    let msg = match target {
        ResumeTarget::Latest => UiText::key("session-resume-empty"),
        ResumeTarget::Query(query) => {
            UiText::with_args("session-no-match", [("query", query.as_str())])
        }
    };
    push_toast(store, ToastLevel::Warn, msg, now, effects);
}

fn find_session_match(store: &AppStore, query: &str) -> Option<SessionMeta> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = store
        .working_directory_sessions()
        .find(|meta| meta.session_id.as_str() == trimmed)
        .or_else(|| {
            store
                .sessions
                .summaries
                .iter()
                .find(|meta| meta.session_id.as_str() == trimmed)
        })
    {
        return Some(exact.clone());
    }
    let needle = trimmed.to_ascii_lowercase();
    store
        .working_directory_sessions()
        .find(|meta| {
            meta.session_id
                .as_str()
                .to_ascii_lowercase()
                .contains(&needle)
                || meta
                    .title
                    .as_ref()
                    .is_some_and(|title| title.to_ascii_lowercase().contains(&needle))
        })
        .cloned()
}

pub(in crate::state::handler) fn apply_configured_models(
    store: &mut AppStore,
    configured: ConfiguredModels,
) -> bool {
    let current = store.config.core_config_revision;
    if current.is_some_and(|rev| rev > configured.revision) {
        return false;
    }
    // A release can change the protocol preview for an unconfigured model.
    // Resolve open picker pages against the new routes before retaining selections.
    let changed = current != Some(configured.revision);
    let sync = store.config.preset_status.revision;
    if changed || configured.sync_status.revision > sync {
        store.config.providers = configured.providers;
    }
    if configured.sync_status.revision >= sync {
        store.config.preset_status = configured.sync_status;
        super::presets::replace_snapshot(store, configured.presets);
    }
    if !changed {
        return false;
    }
    let config = &mut store.config;
    config.core_config_revision = Some(configured.revision);
    config.apply_policy_mode(GlobalPolicyMode {
        revision: configured.revision,
        policy_mode: configured.policy_mode,
    });
    let previous_override = config.profiles.iter().find(|p| {
        !p.is_default && Some(&p.profile_id) == config.active_override.active_profile_id.as_ref()
    });
    config.models = configured.models;
    config.hybrid = configured.hybrid;
    let profiles = configured.profiles;
    let profile = previous_override
        .and_then(|previous| {
            profiles.iter().find(|p| {
                p.profile_id == previous.profile_id && config.resolve_model(&p.model_id).is_some()
            })
        })
        .or_else(|| profiles.iter().find(|p| p.is_default));
    if let Some(profile) = profile {
        config.activate_profile(profile);
    } else {
        config.active_override = LocalModelOverride::default();
    }
    config.profiles = profiles;
    super::super::input::model_menu::refresh_thinking_page(store);
    true
}

fn apply_extensions(
    store: &mut AppStore,
    result: Result<crate::state::store::extensions::Catalog, String>,
    retried: Option<bool>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    use crate::state::store::extensions::Catalog;
    match result {
        Ok(mut snapshot) => {
            snapshot.content = store.config.extensions.content.clone();
            store.config.extensions = snapshot;
        }
        Err(error) => {
            store.config.extensions = Catalog::default();
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("extensions-failed", [("error", error)]),
                now,
                effects,
            );
        }
    }
    if let Some(accepted) = retried {
        let (level, key) = if accepted {
            (ToastLevel::Info, "mcp-retrying")
        } else {
            (ToastLevel::Warn, "mcp-retry-unavailable")
        };
        push_toast(store, level, UiText::key(key), now, effects);
    }
}

fn apply_reload(
    store: &mut AppStore,
    result: Result<vela_protocol::contracts::config::ConfigReloadReply, String>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let reply = match result {
        Ok(reply) => reply,
        Err(err) => {
            push_toast(
                store,
                ToastLevel::Error,
                UiText::with_args("core-reload-failed", [("error", err)]),
                now,
                effects,
            );
            return;
        }
    };
    // A local reload can change extensions even when the runtime config is identical.
    // Keep the previous view intact until its replacement arrives.
    if store.config.core_config_revision == Some(reply.revision) {
        super::super::extensions::refresh(store, None, effects);
    }
    effects.push(StateEffect::RefreshModels);
    push_toast(
        store,
        ToastLevel::Info,
        UiText::with_args("core-reloaded", [("revision", reply.revision.to_string())]),
        now,
        effects,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiConfig;
    use vela_protocol::contracts::config::ModelPresets;

    #[test]
    fn preset_only_updates_refresh_protocol_previews_and_ignore_stale_replies() {
        use vela_protocol::contracts::config::{
            ModelProtocol::{ChatCompletions, Messages},
            PresetSyncStatus, ProviderProtocols, ProviderSummary,
        };
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        let mut routes = ProviderProtocols::single(ChatCompletions);
        routes.supported_protocols.push(Messages);
        let snapshot = |revision, protocol| ConfiguredModels {
            revision: 42,
            hybrid: vela_protocol::contracts::config::HybridSummary::default(),
            sync_status: PresetSyncStatus {
                revision,
                ..Default::default()
            },
            presets: ModelPresets {
                revision,
                ..Default::default()
            }
            .into(),
            providers: [(
                "work".into(),
                ProviderSummary {
                    preset_id: Some("commandcode".into()),
                    protocols: routes.clone(),
                    template_protocols: [("new-model".into(), protocol)].into(),
                },
            )]
            .into(),
            models: vec![],
            profiles: vec![],
            policy_mode: None,
        };
        assert!(apply_configured_models(
            &mut store,
            snapshot(1, ChatCompletions)
        ));
        assert!(!apply_configured_models(&mut store, snapshot(2, Messages)));
        assert!(!apply_configured_models(
            &mut store,
            snapshot(1, ChatCompletions)
        ));
        assert_eq!(
            store.config.providers["work"].protocol_for("new-model", None),
            Messages
        );
    }

    #[test]
    fn stale_or_failed_preset_reads_keep_the_last_snapshot_and_config_revision() {
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.core_config_revision = Some(42);
        let mut effects = Vec::new();
        let now = Instant::now();
        for revision in [2, 1] {
            let snapshot = ModelPresets {
                metadata: std::collections::BTreeMap::new(),
                revision,
                providers: Vec::new(),
            };
            super::super::presets::replace_snapshot(&mut store, snapshot.into());
        }
        super::super::presets::finished(&mut store, Err("offline".into()), now, &mut effects);
        assert_eq!(store.config.presets.as_ref().map(|s| s.revision), Some(2));
        assert_eq!(store.config.core_config_revision, Some(42));
    }

    #[test]
    fn startup_pending_resume_activates_matching_session_or_warns_when_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::PathBuf;
        use std::time::SystemTime;
        use vela_protocol::SessionId;

        let make_meta = |id: &str,
                         title: &str,
                         ws: PathBuf|
         -> Result<SessionMeta, Box<dyn std::error::Error>> {
            let sid = SessionId::new(id)?;
            let now_ts = SystemTime::UNIX_EPOCH;
            Ok(SessionMeta {
                busy_elsewhere: false,
                session_id: sid.clone(),
                title: Some(title.to_owned()),
                folder_id: None,
                root_session_id: sid,
                parent_session_id: None,
                parent_run_id: None,
                working_directory: ws,
                default_profile_id: None,
                next_seq: 2,
                created_at: now_ts,
                updated_at: now_ts,
                deleted_at: None,
                trash_batch_id: None,
            })
        };

        let ws_root = PathBuf::from("/repo");
        let mut store = AppStore::with_working_directory(TuiConfig::default(), ws_root.clone());
        store.sessions.pending_resume = Some(ResumeTarget::Query("fix bug".into()));
        let mut effects = Vec::new();
        let now = Instant::now();
        let s1 = make_meta("s-1", "First task", ws_root.clone())?;
        let s2 = make_meta("s-2", "Fix bug #42", ws_root)?;
        apply_startup_sessions(&mut store, vec![s1, s2], now, &mut effects);
        assert_eq!(
            store
                .sessions
                .active_session_id
                .as_ref()
                .map(SessionId::as_str),
            Some("s-2")
        );
        assert!(matches!(
            store.ui_view.scene,
            crate::state::store::SceneState::Workspace
        ));
        assert!(effects.iter().any(
            |e| matches!(e, StateEffect::LoadSession { session_id } if session_id.as_str() == "s-2")
        ));

        let mut empty_store =
            AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/empty"));
        empty_store.sessions.pending_resume = Some(ResumeTarget::Latest);
        let mut empty_effects = Vec::new();
        apply_startup_sessions(&mut empty_store, Vec::new(), now, &mut empty_effects);
        assert!(empty_store.sessions.active_session_id.is_none());
        assert!(empty_store.ui_view.toast.is_some());
        Ok(())
    }
}
