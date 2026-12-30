//! Slash command and `Ctrl+K` command palette execution logic.

use crate::config::{TuiConfig, UiLanguage};
use crate::contracts::{FocusArea, TimelineItemId};
use crate::i18n::UiText;
use crate::state::commands::{CommandId, CommandSpec};
use crate::state::effect::StateEffect;
use crate::state::store::config::POLICY_MODES;
use crate::state::store::model_menu::Page;
use crate::state::store::sessions::SessionDraft;
use crate::state::store::{
    ActiveOverlay, AppStore, NoticeLevel, SceneState, SessionState, SessionSyncStatus,
    TimelineItem, ToastLevel,
};

use super::{input::model_menu, push_toast, set_session_sidebar_open, switch_to_session};
use std::time::Instant;
use vela_protocol::PolicyMode;
use vela_protocol::contracts::model::ModelDescriptor;

/// Executes a command from either `/` submission or `Ctrl+K` palette selection.
pub(super) fn execute_command(
    store: &mut AppStore,
    spec: &'static CommandSpec,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if let Some(ws) = store.sessions.active_session_state()
        && !spec.is_allowed_in(&ws.activity)
    {
        push_toast(
            store,
            ToastLevel::Warn,
            UiText::key("command-busy"),
            now,
            effects,
        );
        return;
    }

    match spec.id {
        CommandId::Skills | CommandId::Mcp => {
            super::extensions::open(store, spec.id, args, effects);
        }
        CommandId::Model => cmd_model(store, args, now, effects),
        CommandId::Provider => model_menu::open(store, Page::Manage),
        CommandId::Session => cmd_session(store, args, now, effects),
        CommandId::New => cmd_new(store, args),
        CommandId::Policy => cmd_policy(store, args, now, effects),
        CommandId::Reload => cmd_reload(store, effects),
        CommandId::Language => cmd_language(store, args, now, effects),
        CommandId::Mouse => cmd_mouse(store, args, now, effects),
        CommandId::Help => {
            store.ui_view.overlay = Some(ActiveOverlay::Help { scroll_offset: 0 });
        }
        CommandId::Quit => effects.push(StateEffect::RequestQuit),
    }
}

fn cmd_policy(
    store: &mut AppStore,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let mode = match args.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") => {
            let current = store.config.policy_mode_for_cycle();
            let selected = POLICY_MODES
                .iter()
                .position(|mode| *mode == current)
                .unwrap_or_default();
            store.ui_view.overlay = Some(ActiveOverlay::PolicyPicker { selected });
            return;
        }
        Some("interactive") => PolicyMode::Interactive,
        Some(
            "workspace" | "workspace auto" | "workspace_auto" | "workspace-auto" | "workspaceauto",
        ) => PolicyMode::WorkspaceAuto,
        Some("full" | "full auto" | "full_auto" | "full-auto" | "fullauto") => PolicyMode::FullAuto,
        Some(_) => {
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::key("policy-invalid"),
                now,
                effects,
            );
            return;
        }
    };
    set_policy(store, mode, effects);
}

pub(super) fn cycle_policy(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    let mode = match store.config.policy_mode_for_cycle() {
        PolicyMode::Interactive => PolicyMode::WorkspaceAuto,
        PolicyMode::WorkspaceAuto => PolicyMode::FullAuto,
        PolicyMode::FullAuto => PolicyMode::Interactive,
    };
    set_policy(store, mode, effects);
}

pub(super) fn set_policy(store: &mut AppStore, mode: PolicyMode, effects: &mut Vec<StateEffect>) {
    store.config.request_policy_save(mode);
    effects.push(StateEffect::SetPolicyMode { policy_mode: mode });
}

fn cmd_model(
    store: &mut AppStore,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store
        .config
        .hybrid_draft
        .as_ref()
        .is_some_and(|d| d.pending_id.is_some())
    {
        return;
    }
    let Some(query) = args.map(str::trim).filter(|s| !s.is_empty()) else {
        store.config.hybrid_draft = None;
        store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
            picker: crate::state::store::PickerState {
                selected: store.config.active_model_index(),
                ..Default::default()
            },
        });
        return;
    };
    let unique_match = {
        let mut matches = store.config.matching_models(query);
        match (matches.next(), matches.next()) {
            (Some(model), None) => Some(model.clone()),
            _ => None,
        }
    };
    if let Some(model) = unique_match {
        store.config.hybrid_draft = None;
        select_model(store, &model, now, effects);
    } else {
        store.config.hybrid_draft = None;
        store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
            picker: crate::state::store::PickerState {
                query: query.to_owned(),
                selected: 0,
            },
        });
    }
}

/// Selects a model through a profile that will route the next run to it,
/// and persists it as the user-global default model when needed.
pub(super) fn select_model(
    store: &mut AppStore,
    model: &ModelDescriptor,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store
        .config
        .pending_selection
        .as_ref()
        .is_some_and(|(_, pending)| pending == model)
    {
        return;
    }
    store.config.pending_selection = None;
    let profile = store.config.profile_for_model(model).cloned();
    let Some(profile) = profile else {
        let Some(revision) = store.config.core_config_revision else {
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::key("model-config-unavailable"),
                now,
                effects,
            );
            return;
        };
        let id = super::input::model_menu::next_request();
        store.config.pending_selection = Some((id, model.clone()));
        effects.push(default_model_edit(id, revision, model));
        return;
    };
    store.config.activate_profile(&profile);
    push_toast(
        store,
        ToastLevel::Info,
        UiText::with_args(
            "model-switched",
            [("provider", &model.provider), ("model", &model.model_id)],
        ),
        now,
        effects,
    );
    persist_default_model(store, model, effects);
}

pub(super) fn persist_default_model(
    store: &mut AppStore,
    model: &ModelDescriptor,
    effects: &mut Vec<StateEffect>,
) {
    if store.config.is_default_model(model) {
        if store.config.pending_default_save.is_some() {
            store.config.queued_default_model = Some(model.clone());
        } else {
            store.config.queued_default_model = None;
        }
        return;
    }
    let Some(revision) = store.config.core_config_revision else {
        return;
    };
    if store.config.pending_default_save.is_some() {
        store.config.queued_default_model = Some(model.clone());
        return;
    }
    let id = super::input::model_menu::next_request();
    store.config.pending_default_save = Some(id);
    effects.push(default_model_edit(id, revision, model));
}

fn default_model_edit(id: u64, revision: u64, model: &ModelDescriptor) -> StateEffect {
    StateEffect::EditModelConfig {
        id,
        request: vela_protocol::contracts::config::ConfigEditModels {
            revision,
            edit: vela_protocol::contracts::config::ModelConfigEdit::SetDefaultModel {
                provider: model.provider.clone(),
                model: model.model_id.clone(),
            },
        },
    }
}

fn cmd_session(
    store: &mut AppStore,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(query) = args.map(str::trim).filter(|s| !s.is_empty()) else {
        set_session_sidebar_open(store, true, effects);
        return;
    };
    let needle = query.to_ascii_lowercase();
    let found = store.working_directory_sessions().find(|meta| {
        meta.session_id
            .as_str()
            .to_ascii_lowercase()
            .contains(&needle)
            || meta
                .title
                .as_ref()
                .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
    });
    if let Some(meta) = found.cloned() {
        switch_to_session(store, meta.session_id, effects);
    } else {
        set_session_sidebar_open(store, true, effects);
        push_toast(
            store,
            ToastLevel::Info,
            UiText::with_args("session-no-match", [("query", query)]),
            now,
            effects,
        );
    }
}

fn cmd_new(store: &mut AppStore, args: Option<&str>) {
    let draft = args
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|title| SessionDraft {
            title: Some(title.to_owned()),
            working_directory: store.effective_working_directory().to_path_buf(),
        });

    store.sessions.active_session_id = None;
    store.sessions.draft = draft;
    store.ui_view.sidebar.awaiting_selection = false;
    store.ui_view.sidebar.tab = crate::contracts::SidebarTab::Sessions;
    store.ui_view.scene = SceneState::Welcome;
    store.ui_view.focus = FocusArea::Composer;
    store.ui_view.overlay = None;
    store.composer.completion = None;
    store.ui_view.follow_timeline();
}

fn cmd_reload(store: &AppStore, effects: &mut Vec<StateEffect>) {
    effects.push(StateEffect::ReloadCoreConfig);
    effects.push(StateEffect::ReloadTuiConfig {
        working_directory: Some(store.effective_working_directory().to_path_buf()),
    });
}

fn cmd_language(
    store: &mut AppStore,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let next = match args.map(str::trim).filter(|value| !value.is_empty()) {
        None => match store.config.language() {
            UiLanguage::English => UiLanguage::Chinese,
            UiLanguage::Chinese => UiLanguage::English,
        },
        Some(value) if value.eq_ignore_ascii_case("config") => {
            store.config.language_override = None;
            push_toast(
                store,
                ToastLevel::Info,
                UiText::key("language-config"),
                now,
                effects,
            );
            return;
        }
        Some(value) => {
            let Some(language) = UiLanguage::parse(value) else {
                push_toast(
                    store,
                    ToastLevel::Warn,
                    UiText::with_args("language-unknown", [("language", value)]),
                    now,
                    effects,
                );
                return;
            };
            language
        }
    };
    store.config.language_override = Some(next);
    push_toast(
        store,
        ToastLevel::Info,
        UiText::key("language-selected"),
        now,
        effects,
    );
}

fn cmd_mouse(
    store: &mut AppStore,
    args: Option<&str>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let next = match args.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("on" | "true" | "enable") => true,
        Some("off" | "false" | "disable") => false,
        None | Some("") => !store.config.tui_config.input.mouse_enabled,
        Some(other) => {
            push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("mouse-invalid", [("value", other)]),
                now,
                effects,
            );
            return;
        }
    };
    store.config.tui_config.input.mouse_enabled = next;
    effects.push(StateEffect::ApplyInputConfig(Box::new(
        store.config.tui_config.input.clone(),
    )));
    let msg = if next {
        UiText::key("mouse-enabled")
    } else {
        UiText::key("mouse-disabled")
    };
    push_toast(store, ToastLevel::Info, msg, now, effects);
}

/// Ensures a workspace stub exists in `workspaces` before switching or loading.
pub(super) fn ensure_workspace_stub(
    store: &mut AppStore,
    session_id: &vela_protocol::SessionId,
) -> Option<SessionSyncStatus> {
    if let Some(ws) = store.sessions.session_states.get(session_id) {
        return Some(ws.sync_status);
    }
    let meta = store
        .sessions
        .summaries
        .iter()
        .find(|m| &m.session_id == session_id)?
        .clone();
    store
        .sessions
        .session_states
        .insert(session_id.clone(), SessionState::from_meta(meta));
    Some(SessionSyncStatus::SummaryOnly)
}

/// Appends a system notice item to `ws.timeline`.
pub(super) fn push_system_notice(ws: &mut SessionState, level: NoticeLevel, text: UiText) {
    ws.timeline_mut().push(TimelineItem::SystemNotice {
        id: TimelineItemId::next(),
        level,
        text,
    });
}

/// Placeholder helper signature check for `TuiConfig`.
pub(super) fn apply_tui_config_effects(
    old: &TuiConfig,
    new_cfg: &TuiConfig,
    effects: &mut Vec<StateEffect>,
) {
    if old.input != new_cfg.input {
        effects.push(StateEffect::ApplyInputConfig(Box::new(
            new_cfg.input.clone(),
        )));
    }
    if old.ui.fps != new_cfg.ui.fps {
        effects.push(StateEffect::UpdateRenderFps(new_cfg.ui.fps));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::commands::CommandRegistry;
    use crate::state::{ConfigSyncEvent, StateEvent, StateHandler, TuiConfigLoadOutcome};
    use std::path::PathBuf;

    fn spec() -> &'static CommandSpec {
        let found = CommandRegistry::builtin().find_by_name("language");
        assert_eq!(found.map(|s| s.id), Some(CommandId::Language));
        found.unwrap_or(&crate::state::commands::BUILTIN_COMMANDS[0])
    }

    fn run(store: &mut AppStore, args: Option<&str>) -> Vec<StateEffect> {
        let mut effects = Vec::new();
        execute_command(store, spec(), args, Instant::now(), &mut effects);
        effects
    }

    #[test]
    fn language_command_toggles_sets_and_rejects_unknown() {
        let mut store =
            AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/tmp"));
        assert_eq!(store.config.language(), UiLanguage::English);

        run(&mut store, None);
        assert_eq!(store.config.language(), UiLanguage::Chinese);
        assert_eq!(
            store
                .ui_view
                .toast
                .as_ref()
                .map(|t| t.message.display(store.config.language()).into_owned()),
            Some("界面语言：中文（zh）".to_owned())
        );

        run(&mut store, None);
        assert_eq!(store.config.language(), UiLanguage::English);

        run(&mut store, Some("ZH-cn"));
        assert_eq!(store.config.language(), UiLanguage::Chinese);

        run(&mut store, Some("en"));
        assert_eq!(store.config.language(), UiLanguage::English);

        run(&mut store, Some("klingon"));
        assert_eq!(store.config.language(), UiLanguage::English);
        assert_eq!(
            store.ui_view.toast.as_ref().map(|t| t.level),
            Some(ToastLevel::Warn)
        );

        let mut config = TuiConfig::default();
        config.ui.language = UiLanguage::Chinese;
        let _ = StateHandler::new().handle(
            &mut store,
            StateEvent::ConfigSync(Box::new(ConfigSyncEvent::Reloaded(Ok(
                TuiConfigLoadOutcome {
                    config,
                    diagnostics: Vec::new(),
                },
            )))),
        );
        assert_eq!(store.config.language(), UiLanguage::English);
        run(&mut store, Some("config"));
        assert_eq!(store.config.language(), UiLanguage::Chinese);
        assert_eq!(store.config.language_override, None);
    }

    #[test]
    fn language_and_aliases_resolve_to_language_command() {
        let registry = CommandRegistry::builtin();
        for name in ["language", "lang", "i18n", "LANG"] {
            assert_eq!(
                registry.find_by_name(name).map(|s| s.id),
                Some(CommandId::Language),
                "`/{name}` should resolve to CommandId::Language"
            );
        }
    }
}
