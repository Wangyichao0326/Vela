//! `ComposerEvent` and `CompletionEvent` reducers.

use std::time::Instant;

use crate::contracts::selection::PathLink;
use crate::contracts::{CompletionEvent, ComposerEvent, FocusArea};
use crate::state::commands::{CommandRegistry, CommandSpec, SlashParseOutcome};
use crate::state::effect::{SessionCreatePurpose, StateEffect};
use crate::state::store::composer::{decode_file_prefix, escaped_reference};
use crate::state::store::{
    AppStore, CompletionItem, CompletionState, CompletionTrigger, ComposerMode,
    MAX_COMPLETION_VISIBLE, QueuedTurn, SessionActivity, ToastLevel,
};

use super::super::command::execute_command;
use super::super::{dispatch_turn_on_session, model_warning, push_toast};
use super::wrap_index;
use crate::i18n::UiText;

pub(in crate::state::handler) fn show_path_choices(
    store: &mut AppStore,
    session_id: &vela_protocol::SessionId,
    root: std::path::PathBuf,
    paths: Vec<String>,
) -> bool {
    let Some(ws) = store.sessions.active_session_state() else {
        return false;
    };
    if &ws.meta.session_id != session_id
        || matches!(ws.activity, SessionActivity::WaitingApproval { .. })
        || store.ui_view.overlay.is_some()
        || store.ui_view.shell_password_prompt.is_some()
        || store.composer.completion.is_some()
    {
        return false;
    }
    let Some((_, name)) = paths.first().and_then(|path| path.rsplit_once('/')) else {
        return false;
    };
    store.ui_view.focus = FocusArea::Composer;
    store.composer.completion = Some(CompletionState {
        trigger: CompletionTrigger::OpenFile { root },
        query: name.to_owned(),
        items: paths
            .into_iter()
            .map(|relative_path| CompletionItem::FilePath {
                relative_path,
                is_dir: false,
            })
            .collect(),
        selected: 0,
        scroll_offset: 0,
    });
    true
}

pub(super) fn handle_completion(
    store: &mut AppStore,
    commands: CommandRegistry,
    event: CompletionEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(comp) = store.composer.completion.as_mut() else {
        return;
    };
    match event {
        CompletionEvent::Dismiss => store.composer.completion = None,
        CompletionEvent::SelectPrev if !comp.items.is_empty() => {
            comp.selected = wrap_index(comp.selected, comp.items.len(), -1);
            comp.ensure_selected_visible(MAX_COMPLETION_VISIBLE);
        }
        CompletionEvent::SelectNext if !comp.items.is_empty() => {
            comp.selected = wrap_index(comp.selected, comp.items.len(), 1);
            comp.ensure_selected_visible(MAX_COMPLETION_VISIBLE);
        }
        CompletionEvent::ScrollLines(delta) => {
            comp.scroll_by(delta, MAX_COMPLETION_VISIBLE);
        }
        CompletionEvent::Accept => {
            let selected = comp.selected;
            accept_completion_at(store, commands, selected, now, effects);
        }
        CompletionEvent::AcceptIndex(idx) => {
            accept_completion_at(store, commands, idx, now, effects);
        }
        CompletionEvent::SelectPrev | CompletionEvent::SelectNext => {}
    }
}

fn accept_completion_at(
    store: &mut AppStore,
    commands: CommandRegistry,
    idx: usize,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(comp) = store.composer.completion.as_ref() else {
        return;
    };
    let Some(item) = comp.items.get(idx).cloned() else {
        store.composer.completion = None;
        return;
    };
    let trigger = comp.trigger.clone();
    store.composer.completion = None;
    match (trigger, item) {
        (
            CompletionTrigger::OpenFile { root },
            CompletionItem::FilePath {
                relative_path,
                is_dir: false,
            },
        ) => effects.push(StateEffect::OpenPath(PathLink::Exact(
            root.join(relative_path),
        ))),
        (CompletionTrigger::Skill { range }, CompletionItem::Skill { name, .. }) => {
            store
                .composer
                .buffer
                .complete_word(range, &format!("${name}"), true);
        }
        (CompletionTrigger::Slash, CompletionItem::SlashCommand { id, .. }) => {
            if let Some(spec) = commands.find_by_id(id) {
                submit_command(store, spec, None, format!("/{}", spec.name), now, effects);
            }
        }
        (
            CompletionTrigger::AtFile { anchor_byte },
            CompletionItem::FilePath { relative_path, .. },
        ) => {
            if let Some(range) = store.composer.buffer.active_file_range()
                && range.start == anchor_byte
            {
                let replacement = escaped_reference(&relative_path);
                store
                    .composer
                    .buffer
                    .complete_file_reference(range, &replacement);
            }
        }
        (
            CompletionTrigger::Shell { range },
            CompletionItem::ShellWord {
                replacement,
                append_space,
                ..
            },
        ) => store
            .composer
            .buffer
            .complete_word(range, &replacement, append_space),
        _ => {}
    }
}

pub(super) fn handle_composer(
    store: &mut AppStore,
    commands: CommandRegistry,
    event: ComposerEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    // Even a cursor key at the edge of the draft should reveal the editing position.
    if !matches!(
        event,
        ComposerEvent::FocusComposer | ComposerEvent::ScrollLines(_)
    ) {
        store.ui_view.composer_scroll = None;
    }
    match event {
        ComposerEvent::ScrollLines(_) => return, // Handled with the frame's scroll extents.
        ComposerEvent::FocusComposer => {
            store.ui_view.focus = FocusArea::Composer;
            return;
        }
        ComposerEvent::PlaceCursor { byte, first_row } => {
            store.ui_view.focus = FocusArea::Composer;
            if !store.composer.buffer.place_cursor(byte) {
                return;
            }
            store.ui_view.composer_edit_start = first_row;
        }
        ComposerEvent::Submit => {
            submit_composer(store, commands, now, effects);
            return;
        }
        ComposerEvent::CompleteShell => {
            handle_complete_shell(store, effects);
            return;
        }
        ComposerEvent::SendShellEof => {
            if let Some(exec_id) = active_stdin_exec(store) {
                effects.push(StateEffect::SendShellStdin {
                    exec_id,
                    bytes: vec![0x04],
                });
            }
            return;
        }
        ComposerEvent::InsertChar(ch) => store.composer.buffer.insert_char(ch),
        ComposerEvent::InsertNewline => store.composer.buffer.insert_char('\n'),
        ComposerEvent::PasteClipboard => {
            effects.push(StateEffect::ReadClipboard);
            return;
        }
        ComposerEvent::Attach(items) => attach_items(store, items, now, effects),
        ComposerEvent::Paste(text) => paste_into_composer(store, &text),
        ComposerEvent::Backspace => {
            let _ = store.composer.buffer.backspace();
        }
        ComposerEvent::Delete => {
            let _ = store.composer.buffer.delete();
        }
        ComposerEvent::DeleteWordBack => {
            let _ = store.composer.buffer.delete_word_back();
        }
        ComposerEvent::Clear => {
            store.composer.buffer.clear();
            store.composer.history.reset_recall();
        }
        ComposerEvent::MoveLeft => {
            let _ = store.composer.buffer.move_left();
        }
        ComposerEvent::MoveRight => {
            let _ = store.composer.buffer.move_right();
        }
        ComposerEvent::MoveWordLeft => {
            let _ = store.composer.buffer.move_word_left();
        }
        ComposerEvent::MoveWordRight => {
            let _ = store.composer.buffer.move_word_right();
        }
        ComposerEvent::MoveLineStart => {
            let _ = store.composer.buffer.move_line_start();
        }
        ComposerEvent::MoveLineEnd => {
            let _ = store.composer.buffer.move_line_end();
        }
        ComposerEvent::MoveUp => move_up(store),
        ComposerEvent::MoveDown => move_down(store),
    }
    sync_completion(store, commands, now, effects);
}

fn paste_into_composer(store: &mut AppStore, text: &str) {
    if store.is_shell_stdin_active() {
        store.composer.buffer.insert_paste(text);
    } else {
        store.composer.buffer.insert_pasted_text(text);
    }
}

fn attach_items(
    store: &mut AppStore,
    items: Vec<crate::contracts::ClipboardItem>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store.is_shell_stdin_active() || store.composer.buffer.mode() != ComposerMode::Normal {
        push_toast(
            store,
            ToastLevel::Warn,
            UiText::key("paste-prompt-only"),
            now,
            effects,
        );
    } else {
        store.composer.buffer.insert_attachments(items);
    }
}

/// `Up` walks the lines of a multiline draft, falls back to line start on a single line, and
/// browses input history only when the composer is empty or recalling an unedited entry.
fn move_up(store: &mut AppStore) {
    if store.composer.buffer.move_up_line() {
        return;
    }
    if browses_history(store) {
        recall_older_entry(store);
    } else if store.composer.buffer.is_single_line() {
        let _ = store.composer.buffer.move_line_start();
    }
}

/// `Down` mirrors [`move_up`]: next line, then line end on a single line, then newer history.
fn move_down(store: &mut AppStore) {
    if store.composer.buffer.move_down_line() {
        return;
    }
    if browses_history(store) {
        recall_newer_entry(store);
    } else if store.composer.buffer.is_single_line() {
        let _ = store.composer.buffer.move_line_end();
    }
}

/// Returns `true` when `Up`/`Down` should walk input history instead of editing the draft.
///
/// An empty composer starts browsing; a recalled entry keeps browsing until it is edited, so a
/// typed draft never loses its text to a stray arrow key.
fn browses_history(store: &AppStore) -> bool {
    let text = store.composer.buffer.as_str();
    text.is_empty() || store.composer.history.is_browsing(text)
}

/// Recalls the previous history entry, keeping the draft stashed by the first step intact.
fn recall_older_entry(store: &mut AppStore) {
    let text = store.composer.buffer.as_str().to_owned();
    if !store.composer.history.is_browsing(&text) {
        // Entering history from an empty (or edited) buffer always starts at the newest entry.
        store.composer.history.reset_recall();
    }
    if let Some(prev) = store.composer.history.recall_prev(&text) {
        store.composer.buffer.set_text(prev, false);
    }
}

/// Recalls the next history entry, restoring the pre-recall draft past the newest entry.
fn recall_newer_entry(store: &mut AppStore) {
    let text = store.composer.buffer.as_str().to_owned();
    if !store.composer.history.is_browsing(&text) {
        return;
    }
    if let Some(next) = store.composer.history.recall_next() {
        store.composer.buffer.set_text(next, false);
    }
}

fn handle_complete_shell(store: &mut AppStore, effects: &mut Vec<StateEffect>) {
    if let Some(exec_id) = active_inline_shell_exec(store) {
        if store.ui_view.shell_stdin_exec == Some(exec_id) {
            store.ui_view.shell_stdin_exec = None;
            store.composer.restore_after_approval();
            return;
        }
        if store.composer.buffer.mode() != ComposerMode::InlineShell {
            store.composer.stash_for_approval();
            store.ui_view.shell_stdin_exec = Some(exec_id);
            return;
        }
    }
    let buffer = &store.composer.buffer;
    if buffer.mode() == ComposerMode::InlineShell {
        effects.push(StateEffect::ScanShellCompletions {
            cwd: store.effective_working_directory().to_path_buf(),
            draft: buffer.clone(),
        });
    }
}

fn active_inline_shell_exec(store: &AppStore) -> Option<crate::state::events::ExecId> {
    store
        .sessions
        .active_session_state()
        .and_then(|ws| match ws.activity {
            SessionActivity::InlineShellRunning { exec_id, .. } => Some(exec_id),
            _ => None,
        })
}

fn active_stdin_exec(store: &AppStore) -> Option<crate::state::events::ExecId> {
    let exec_id = store.ui_view.shell_stdin_exec?;
    (active_inline_shell_exec(store) == Some(exec_id)).then_some(exec_id)
}

fn submit_composer(
    store: &mut AppStore,
    commands: CommandRegistry,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if let Some(exec_id) = active_stdin_exec(store) {
        let mut payload = store.composer.buffer.as_str().replace('\n', "\r");
        payload.push('\r');
        store.composer.buffer.clear();
        store.composer.completion = None;
        effects.push(StateEffect::SendShellStdin {
            exec_id,
            bytes: payload.into_bytes(),
        });
        return;
    }

    let raw = store.composer.buffer.expanded_text();
    if raw.trim().is_empty() {
        return;
    }

    match store.composer.buffer.mode() {
        ComposerMode::SlashCommand => {
            let suppressed = store.composer.buffer.is_slash_suppressed_by_paste();
            match commands.parse_submission(&raw, suppressed) {
                SlashParseOutcome::Command(parsed) => {
                    let args_owned = parsed.args.map(str::to_owned);
                    submit_command(store, parsed.spec, args_owned.as_deref(), raw, now, effects);
                }
                SlashParseOutcome::UnknownCommand { name } => {
                    store.composer.completion = None;
                    push_toast(
                        store,
                        ToastLevel::Warn,
                        UiText::with_args("command-unknown", [("name", name)]),
                        now,
                        effects,
                    );
                }
                SlashParseOutcome::PassThroughPrompt => submit_prompt(store, now, effects),
            }
        }
        ComposerMode::InlineShell => {
            let cmd = raw.strip_prefix('!').unwrap_or("").trim().to_owned();
            if cmd.is_empty() {
                return;
            }
            enqueue_or_dispatch_turn(
                store,
                QueuedTurn::InlineShell { command: cmd },
                now,
                effects,
            );
        }
        ComposerMode::Normal => submit_prompt(store, now, effects),
    }
}

fn submit_prompt(store: &mut AppStore, now: Instant, effects: &mut Vec<StateEffect>) {
    let input = store.composer.buffer.user_message();
    enqueue_or_dispatch_turn(store, QueuedTurn::Prompt { input }, now, effects);
}

#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct slice of composer state; a params struct would hide where the data comes from at the call site"
)]
fn submit_command(
    store: &mut AppStore,
    spec: &'static CommandSpec,
    args: Option<&str>,
    history_entry: String,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    store.composer.history.push(history_entry);
    store.composer.buffer.clear();
    store.composer.completion = None;
    execute_command(store, spec, args, now, effects);
}

fn enqueue_or_dispatch_turn(
    store: &mut AppStore,
    turn: QueuedTurn,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store
        .sessions
        .active_session_id
        .as_ref()
        .is_some_and(|id| store.ui_view.sidebar.pending.contains(id))
    {
        push_toast(
            store,
            ToastLevel::Info,
            UiText::key("session-action-pending"),
            now,
            effects,
        );
        return;
    }
    if store
        .sessions
        .active_session_state()
        .is_some_and(|ws| ws.meta.busy_elsewhere)
    {
        push_toast(
            store,
            ToastLevel::Info,
            UiText::key("session-peer-active"),
            now,
            effects,
        );
        return;
    }
    if let Some(message) = model_warning(store, &turn) {
        push_toast(store, ToastLevel::Warn, message, now, effects);
        return;
    }
    let history = match &turn {
        QueuedTurn::Prompt { input } => {
            let text = input.plain_text();
            // Removing the image on recall must not turn a prompt into a command.
            if input.has_image() && text.starts_with(['!', '/']) {
                String::new()
            } else {
                text
            }
        }
        QueuedTurn::InlineShell { .. } => store.composer.buffer.expanded_text(),
    };
    store.composer.history.push(history);
    store.composer.buffer.clear();
    store.composer.completion = None;
    store.ui_view.follow_timeline();

    let Some(session_id) = store.sessions.active_session_id.clone() else {
        effects.push(StateEffect::CreateSession {
            title: store
                .sessions
                .draft
                .as_ref()
                .and_then(|draft| draft.title.clone()),
            working_directory: Some(store.effective_working_directory().to_path_buf()),
            profile_id: store.config.active_override.active_profile_id.clone(),
            purpose: SessionCreatePurpose {
                initial_turn: Some(turn),
            },
        });
        return;
    };

    let can_run_now = store
        .sessions
        .session_states
        .get(&session_id)
        .is_some_and(|ws| ws.activity.is_idle() && !ws.queue.paused);

    if can_run_now {
        dispatch_turn_on_session(store, &session_id, turn, now, effects);
    } else if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
        ws.queue.pending.push_back(turn);
    }
}

fn sync_completion(
    store: &mut AppStore,
    commands: CommandRegistry,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store.is_shell_stdin_active() {
        store.composer.completion = None;
        return;
    }
    if store.composer.buffer.mode() == ComposerMode::SlashCommand {
        let query = store.composer.buffer.as_str()[1..].to_owned();
        if query.contains(char::is_whitespace) {
            store.composer.completion = None;
            return;
        }
        let exact = commands.find_by_name(&query);
        let mut matches = commands.filter(&query);
        matches.sort_by_key(|spec| Some(*spec) != exact);
        let items: Vec<CompletionItem> = matches
            .into_iter()
            .map(|spec| CompletionItem::SlashCommand {
                id: spec.id,
                name: spec.name,
                args_hint: spec.args_hint,
                description_key: spec.description_key,
            })
            .collect();
        if items.is_empty() {
            store.composer.completion = None;
        } else {
            store.composer.completion = Some(CompletionState {
                trigger: CompletionTrigger::Slash,
                query,
                items,
                selected: 0,
                scroll_offset: 0,
            });
        }
        return;
    }

    if store.composer.buffer.mode() == ComposerMode::Normal
        && let Some(completion) = skill_completion(store)
    {
        store.composer.completion = Some(completion);
        return;
    }

    if let Some((anchor_byte, raw_prefix)) = store.composer.buffer.active_at_token() {
        let prefix = decode_file_prefix(raw_prefix);
        let trigger = CompletionTrigger::AtFile { anchor_byte };
        if store
            .composer
            .completion
            .as_ref()
            .is_some_and(|completion| completion.trigger == trigger && completion.query == prefix)
        {
            return;
        }
        // Ranking and filtering happen against the cached index, so a keystroke never walks the
        // filesystem; only a cold or stale cache requests a background scan.
        let root = store.effective_working_directory().to_path_buf();
        let items = store.composer.file_index.complete(&root, &prefix);
        store.composer.completion = Some(CompletionState {
            trigger,
            query: prefix,
            items,
            selected: 0,
            scroll_offset: 0,
        });
        if store.composer.file_index.needs_refresh(&root, now) {
            store.composer.file_index.mark_refresh_in_flight(&root);
            effects.push(StateEffect::ScanWorkingDirectoryFiles {
                working_directory: root,
            });
        }
        return;
    }

    store.composer.completion = None;
}

fn skill_completion(store: &AppStore) -> Option<CompletionState> {
    let buf = &store.composer.buffer;
    let text = buf.as_str();
    let cursor = buf.cursor_byte();
    let token = text[..cursor].split_whitespace().next_back()?;
    let prefix = token.strip_prefix('$')?;
    if !text[..cursor].ends_with(token) {
        return None;
    }
    let start = cursor - token.len();
    let end = text[cursor..]
        .find(|c: char| !c.is_alphanumeric() && c != '-')
        .map_or(text.len(), |offset| cursor + offset);
    let mut items: Vec<_> = store
        .config
        .extensions
        .skills
        .iter()
        .filter(|entry| entry.name.starts_with(prefix))
        .map(|entry| CompletionItem::Skill {
            name: entry.name.clone(),
            label: format!("${}  {}", entry.name, entry.description),
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    items.sort_by_key(|item| match item {
        CompletionItem::Skill { name, .. } => name != prefix,
        _ => false,
    });
    Some(CompletionState {
        trigger: CompletionTrigger::Skill { range: start..end },
        query: prefix.to_owned(),
        items,
        selected: 0,
        scroll_offset: 0,
    })
}

#[cfg(test)]
mod skill_tests {
    use super::*;
    use crate::config::TuiConfig;
    use crate::state::store::extensions::Entry;

    #[test]
    fn completes_skill_in_normal_text_only() {
        let mut store = AppStore::with_working_directory(TuiConfig::default(), ".".into());
        store.config.extensions.skills = vec![Entry {
            name: "review".into(),
            description: "Review a diff".into(),
            insert: None,
            status: None,
        }]
        .into();
        let commands = CommandRegistry::builtin();
        let now = Instant::now();
        let mut effects = vec![];
        store.composer.buffer.set_text("!echo $rev".into(), false);
        sync_completion(&mut store, commands, now, &mut effects);
        assert!(store.composer.completion.is_none());
        store.composer.buffer.set_text("请使用 $rev".into(), false);
        sync_completion(&mut store, commands, now, &mut effects);
        handle_completion(
            &mut store,
            commands,
            CompletionEvent::Accept,
            now,
            &mut effects,
        );
        assert_eq!(store.composer.buffer.as_str(), "请使用 $review ");
        assert_eq!(effects.len(), 0);
    }
}
