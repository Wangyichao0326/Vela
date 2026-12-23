//! Skill and MCP command handling.

use crate::contracts::{FocusArea, OverlayEvent};
use crate::state::commands::CommandId;
use crate::state::effect::{ExtensionAction, StateEffect};
use crate::state::store::extensions::Section;
use crate::state::store::{ActiveOverlay, AppStore, PickerState};
use vela_protocol::contracts::mcp::{Browse, tool_prefix};

pub(super) fn refresh(
    store: &mut AppStore,
    action: Option<ExtensionAction>,
    effects: &mut Vec<StateEffect>,
) {
    let config = &mut store.config;
    config.extension_request = config.extension_request.wrapping_add(1);
    if matches!(action, Some(ExtensionAction::Browse(_))) {
        config.browse_request = Some(config.extension_request);
    }
    effects.push(StateEffect::RefreshExtensions {
        id: config.extension_request,
        profile: config.active_override.active_profile_id.clone(),
        action,
    });
}

fn skill_action<'a>(
    input: &'a str,
    verb: &str,
    query: &'a str,
) -> (Section, &'a str, Option<ExtensionAction>) {
    match verb {
        "reload" => (Section::Skills, "", Some(ExtensionAction::ReloadSkills)),
        "doctor" => (Section::Diagnostics, query, None),
        "info" => (Section::SkillInfo, query, None),
        "trust" | "untrust" if query.is_empty() => (
            Section::SkillInfo,
            "",
            Some(ExtensionAction::Skills(
                vela_protocol::contracts::skill::SkillControl::TrustProject(verb == "trust"),
            )),
        ),
        "enable" | "disable" => (
            Section::SkillInfo,
            query,
            Some(ExtensionAction::Skills(
                vela_protocol::contracts::skill::SkillControl::Enabled(
                    query.into(),
                    verb == "enable",
                ),
            )),
        ),
        "list" | "search" => (Section::Skills, query, None),
        _ => (Section::Skills, input, None),
    }
}

pub(super) fn open(
    store: &mut AppStore,
    id: CommandId,
    args: Option<&str>,
    effects: &mut Vec<StateEffect>,
) {
    let input = args.unwrap_or_default().trim();
    let (verb, query) = input
        .split_once(char::is_whitespace)
        .map_or((input, ""), |(v, q)| (v, q.trim()));
    let (section, filter, action) = match (id, verb) {
        (CommandId::Skills, _) => skill_action(input, verb, query),
        (_, "reload") => {
            effects.push(StateEffect::ReloadCoreConfig);
            return;
        }
        (_, "start" | "stop") => (
            Section::Servers,
            "",
            Some(ExtensionAction::Running(query.into(), verb == "start")),
        ),
        (_, "doctor") => (Section::Health, query, None),
        (_, "resources") => (
            Section::Resources,
            query,
            Some(ExtensionAction::Browse(Browse::Resources)),
        ),
        (_, "prompts") => (
            Section::Prompts,
            query,
            Some(ExtensionAction::Browse(Browse::Prompts)),
        ),
        (_, "prompt") => {
            let Some(request) = parse_prompt(query) else {
                super::push_toast(
                    store,
                    crate::state::store::ToastLevel::Warn,
                    crate::i18n::UiText::key("mcp-prompt-usage"),
                    std::time::Instant::now(),
                    effects,
                );
                return;
            };
            (
                Section::Rendering,
                "",
                Some(ExtensionAction::Browse(request)),
            )
        }
        (_, "tools") => (Section::Tools, query, None),
        (_, "retry") => (
            Section::Servers,
            "",
            Some(ExtensionAction::Retry(query.to_owned())),
        ),
        (_, "list" | "status" | "refresh") => (Section::Servers, query, None),
        _ => (Section::Servers, input, None),
    };
    store.config.browse_request = None;
    store.config.extensions.content = std::sync::Arc::default();
    store.ui_view.overlay = Some(ActiveOverlay::Extensions {
        section,
        picker: PickerState {
            query: filter.to_owned(),
            selected: 0,
        },
    });
    refresh(store, action, effects);
}

pub(super) fn handle(store: &mut AppStore, event: OverlayEvent, effects: &mut Vec<StateEffect>) {
    let Some(ActiveOverlay::Extensions { section, picker }) = store.ui_view.overlay.as_mut() else {
        return;
    };
    match event {
        OverlayEvent::Close => store.ui_view.overlay = None,
        OverlayEvent::Confirm => confirm(store, effects),
        OverlayEvent::FilterChar(ch) => {
            picker.query.push(ch);
            picker.selected = 0;
        }
        OverlayEvent::FilterBackspace => {
            picker.query.pop();
            picker.selected = 0;
        }
        OverlayEvent::Paste(text) => {
            picker
                .query
                .extend(text.expose().chars().filter(|c| !c.is_control()));
            picker.selected = 0;
        }
        OverlayEvent::ClearField => {
            picker.query.clear();
            picker.selected = 0;
        }
        other => {
            let count = store
                .config
                .extensions
                .matches(*section, &picker.query)
                .count();
            let last = count.saturating_sub(1);
            picker.selected = match other {
                OverlayEvent::SelectPrev | OverlayEvent::Tab { backward: true } => {
                    if picker.selected == 0 {
                        last
                    } else {
                        picker.selected - 1
                    }
                }
                OverlayEvent::SelectNext | OverlayEvent::Tab { backward: false } => {
                    (picker.selected + 1) % count.max(1)
                }
                OverlayEvent::PageUp => picker.selected.saturating_sub(8),
                OverlayEvent::PageDown => picker.selected.saturating_add(8).min(last),
                OverlayEvent::ScrollLines(delta) => picker
                    .selected
                    .saturating_add_signed(isize::from(delta))
                    .min(last),
                OverlayEvent::Edge { start } => {
                    if start {
                        0
                    } else {
                        last
                    }
                }
                _ => picker.selected,
            };
        }
    }
}

fn confirm(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    let Some(ActiveOverlay::Extensions { section, picker }) = store.ui_view.overlay.as_mut() else {
        return;
    };
    let Some(entry) = store
        .config
        .extensions
        .matches(*section, &picker.query)
        .nth(picker.selected)
    else {
        return;
    };
    if matches!(
        *section,
        Section::Diagnostics | Section::SkillInfo | Section::Health | Section::Rendering
    ) {
        return;
    }
    if *section == Section::Servers {
        *section = Section::Tools;
        picker.query = tool_prefix(&entry.name);
        picker.selected = 0;
        refresh(store, None, effects);
        return;
    }
    let token = if *section == Section::Skills {
        format!("${}", entry.name)
    } else {
        entry.insert.clone().unwrap_or_else(|| entry.name.clone())
    };
    let buffer = &mut store.composer.buffer;
    let cursor = buffer.cursor_byte();
    let gap = if buffer.as_str()[..cursor]
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
    {
        " "
    } else {
        ""
    };
    buffer.complete_word(cursor..cursor, &format!("{gap}{token}"), true);
    store.composer.completion = None;
    store.ui_view.overlay = None;
    store.ui_view.focus = FocusArea::Composer;
}

fn parse_prompt(text: &str) -> Option<Browse> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Params {
        name: String,
        #[serde(default)]
        arguments: std::collections::BTreeMap<String, String>,
    }
    let (server, json) = text.split_once(char::is_whitespace)?;
    let params: Params = serde_json::from_str(json).ok()?;
    Some(Browse::Render {
        server: server.into(),
        name: params.name,
        arguments: params.arguments,
    })
}

pub(super) fn content(
    store: &mut AppStore,
    id: u64,
    result: Result<vela_protocol::contracts::mcp::Page, String>,
    now: std::time::Instant,
    effects: &mut Vec<StateEffect>,
) {
    use crate::i18n::UiText;
    use crate::state::store::ToastLevel;
    if store.config.browse_request != Some(id) {
        return;
    }
    store.config.browse_request = None;
    let Some(ActiveOverlay::Extensions { section, .. }) = &store.ui_view.overlay else {
        return;
    };
    let section = *section;
    let page = match result {
        Ok(page) => page,
        Err(error) => {
            store.ui_view.overlay = None;
            super::push_toast(
                store,
                ToastLevel::Warn,
                UiText::with_args("extensions-failed", [("error", error)]),
                now,
                effects,
            );
            return;
        }
    };
    if let Some(draft) = page.draft {
        if section == Section::Rendering {
            store.ui_view.overlay = None;
            store.ui_view.focus = FocusArea::Composer;
            store.composer.buffer.insert_paste(&draft);
            store.composer.completion = None;
        }
        return;
    }
    if !page.failed.is_empty() {
        super::push_toast(
            store,
            ToastLevel::Warn,
            UiText::with_args("extensions-failed", [("error", page.failed.join(", "))]),
            now,
            effects,
        );
    }
    store.config.extensions.content = page
        .items
        .into_iter()
        .map(|item| content_entry(section, item))
        .collect();
}

fn content_entry(
    section: Section,
    item: vela_protocol::contracts::mcp::Item,
) -> crate::state::store::extensions::Entry {
    use serde_json::json;
    let mut description = item.description;
    let insert = if section == Section::Prompts {
        let args: std::collections::BTreeMap<_, _> = item
            .arguments
            .iter()
            .map(|(key, required)| {
                description.push(' ');
                description.push_str(key);
                if *required {
                    description.push('*');
                }
                (key, "")
            })
            .collect();
        format!(
            "/mcp prompt {} {}",
            item.server,
            json!({"name":item.key,"arguments":args})
        )
    } else {
        format!(
            "{}vela_read_resource {}",
            tool_prefix(&item.server),
            json!({"uri":item.key})
        )
    };
    crate::state::store::extensions::Entry {
        name: format!("{} · {}", item.server, item.key).replace(char::is_control, " "),
        description: description.replace(char::is_control, " "),
        status: None,
        insert: Some(insert),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiConfig;
    use crate::state::store::extensions::Entry;

    fn store() -> AppStore {
        let mut store = AppStore::with_working_directory(TuiConfig::default(), ".".into());
        let entry = |name: &str| Entry {
            name: name.into(),
            description: String::new(),
            status: None,
            insert: None,
        };
        store.config.extensions.skills = vec![entry("review"), entry("write")].into();
        store.config.extensions.servers = vec![entry("docs")].into();
        store.config.extensions.tools =
            vec![entry("mcp__other__read"), entry("mcp__docs__read")].into();
        store
    }

    #[test]
    fn project_trust_requires_an_exact_command() {
        use vela_protocol::contracts::skill::SkillControl;
        assert_eq!(
            skill_action("trust", "trust", "").2,
            Some(ExtensionAction::Skills(SkillControl::TrustProject(true)))
        );
        assert_eq!(skill_action("trust docs", "trust", "docs").2, None);
        assert_eq!(
            skill_action("disable docs", "disable", "docs").2,
            Some(ExtensionAction::Skills(SkillControl::Enabled(
                "docs".into(),
                false
            )))
        );
    }

    #[test]
    fn selects_skill_without_sending_or_losing_draft() {
        let mut store = store();
        let mut effects = vec![];
        store.composer.buffer.set_text("请使用".into(), false);
        open(&mut store, CommandId::Skills, Some("rev"), &mut effects);
        handle(&mut store, OverlayEvent::Confirm, &mut effects);
        assert_eq!(store.composer.buffer.as_str(), "请使用 $review ");
        assert!(store.ui_view.overlay.is_none());
        assert!(matches!(
            effects.as_slice(),
            [StateEffect::RefreshExtensions { action: None, .. }]
        ));
        effects.clear();
        open(&mut store, CommandId::Skills, Some("reload"), &mut effects);
        assert!(matches!(
            effects.as_slice(),
            [StateEffect::RefreshExtensions {
                action: Some(ExtensionAction::ReloadSkills),
                ..
            }]
        ));
        open(&mut store, CommandId::Skills, Some("doctor"), &mut effects);
        assert!(matches!(
            store.ui_view.overlay,
            Some(ActiveOverlay::Extensions {
                section: Section::Diagnostics,
                ..
            })
        ));
    }

    #[test]
    fn selects_only_tools_of_current_server_and_retry_is_explicit() {
        let mut store = store();
        let mut effects = vec![];
        open(&mut store, CommandId::Mcp, None, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, &mut effects);
        assert_eq!(store.composer.buffer.as_str(), "mcp__docs__read ");
        open(&mut store, CommandId::Mcp, Some("retry docs"), &mut effects);
        assert!(
            matches!(effects.last(),Some(StateEffect::RefreshExtensions{action:Some(ExtensionAction::Retry(name)),..}) if name=="docs")
        );
    }

    #[test]
    fn selected_prompt_round_trips_and_cancel_discards_reply() {
        use vela_protocol::contracts::mcp::{Item, Page};
        let mut store = store();
        let mut effects = vec![];
        let now = std::time::Instant::now();
        let page = Page {
            items: vec![Item {
                server: "docs".into(),
                key: "review".into(),
                description: "Test".into(),
                arguments: [("topic".into(), true)].into(),
            }],
            ..Page::default()
        };
        open(&mut store, CommandId::Mcp, Some("prompts"), &mut effects);
        let id = store.config.extension_request;
        content(&mut store, id, Ok(page), now, &mut effects);
        handle(&mut store, OverlayEvent::Confirm, &mut effects);
        let command = store.composer.buffer.as_str().trim().to_owned();
        assert!(command.starts_with("/mcp prompt docs "));
        let request = parse_prompt(command.trim_start_matches("/mcp prompt "));
        assert!(
            matches!(request,Some(Browse::Render{name,arguments,..}) if name=="review" && arguments.contains_key("topic"))
        );
        store.composer.buffer.clear();
        for cancel in [true, false] {
            open(
                &mut store,
                CommandId::Mcp,
                command.strip_prefix("/mcp "),
                &mut effects,
            );
            let id = store.config.extension_request;
            if cancel {
                handle(&mut store, OverlayEvent::Close, &mut effects);
            }
            content(
                &mut store,
                id,
                Ok(Page {
                    draft: Some("User: draft".into()),
                    ..Page::default()
                }),
                now,
                &mut effects,
            );
            assert_eq!(
                store.composer.buffer.as_str(),
                if cancel { "" } else { "User: draft" }
            );
        }
    }

    #[test]
    fn resource_inserts_reference_and_service_actions_are_distinct() {
        let mut store = store();
        let mut effects = vec![];
        open(&mut store, CommandId::Mcp, Some("resources"), &mut effects);
        let id = store.config.extension_request;
        let item = vela_protocol::contracts::mcp::Item {
            server: "docs".into(),
            key: "docs://guide".into(),
            description: "Guide".into(),
            arguments: std::collections::BTreeMap::new(),
        };
        content(
            &mut store,
            id,
            Ok(vela_protocol::contracts::mcp::Page {
                items: vec![item],
                ..Default::default()
            }),
            std::time::Instant::now(),
            &mut effects,
        );
        handle(&mut store, OverlayEvent::Confirm, &mut effects);
        assert_eq!(
            store.composer.buffer.as_str(),
            r#"mcp__docs__vela_read_resource {"uri":"docs://guide"} "#
        );
        open(&mut store, CommandId::Mcp, Some("stop docs"), &mut effects);
        assert!(
            matches!(effects.last(),Some(StateEffect::RefreshExtensions{action:Some(ExtensionAction::Running(name,false)),..}) if name=="docs")
        );
        open(&mut store, CommandId::Mcp, Some("reload"), &mut effects);
        assert_eq!(effects.last(), Some(&StateEffect::ReloadCoreConfig));
    }
}
