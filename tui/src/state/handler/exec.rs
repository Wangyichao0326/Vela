//! `LocalExecEvent`, `ConfigSyncEvent`, and `TimerEvent` reducers.

use std::path::Path;
use std::time::Instant;

use vela_protocol::SessionId;

use crate::contracts::FocusArea;
use crate::i18n::UiText;
use crate::state::effect::StateEffect;
use crate::state::events::{
    ConfigSyncEvent, ExecId, LocalExecEvent, RepoStatusEvent, ShellCompletion, TimerEvent,
};
use crate::state::store::sessions::SessionDraft;
use crate::state::store::{
    ActiveOverlay, AppStore, CompletionItem, CompletionState, CompletionTrigger, DividerNotice,
    SceneState, SessionActivity, ShellCardState, ShellCardStatus, ShellStreamKind, TextBuffer,
    TimelineItem, ToastLevel, same_working_directory,
};

use super::command::apply_tui_config_effects;
use super::{
    push_toast, session_actions, sync_active_approval_prompt, track_change,
    try_drain_next_queued_turn,
};

pub(super) fn handle_local_exec(
    store: &mut AppStore,
    event: LocalExecEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) -> bool {
    match event {
        LocalExecEvent::InlineOutput {
            session_id,
            exec_id,
            stream,
            line,
        } => on_inline_output(store, &session_id, exec_id, stream, line),
        LocalExecEvent::InlinePartialOutput {
            session_id,
            exec_id,
            stream,
            line,
            awaiting_input,
        } => on_inline_partial_output(
            store,
            &session_id,
            InlinePartialInfo {
                exec_id,
                stream,
                line,
                awaiting_input,
            },
        ),
        event => track_change(store, |store| {
            handle_exec_lifecycle(store, event, now, effects);
        }),
    }
}

fn handle_exec_lifecycle(
    store: &mut AppStore,
    event: LocalExecEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match event {
        LocalExecEvent::InlineOutput { .. } | LocalExecEvent::InlinePartialOutput { .. } => {}
        LocalExecEvent::InlineExited {
            session_id,
            exec_id,
            exit_code,
            cancelled,
            duration_ms,
        } => on_inline_exited(
            store,
            &session_id,
            InlineExitInfo {
                exec_id,
                exit_code,
                cancelled,
                duration_ms,
                now,
            },
            effects,
        ),
        LocalExecEvent::InlineDirectoryChanged {
            session_id,
            exec_id,
            cwd,
        } => on_inline_dir_changed(store, &session_id, exec_id, cwd, effects),
        LocalExecEvent::InlineSpawnFailed {
            session_id,
            exec_id,
            error,
        } => on_inline_spawn_failed(
            store,
            &session_id,
            InlineSpawnFailInfo {
                exec_id,
                error: &error,
                now,
            },
            effects,
        ),
        LocalExecEvent::ShellCompletionsScanned {
            cwd,
            draft,
            completion,
        } => {
            on_shell_completions_scanned(store, &cwd, &draft, completion);
        }
    }
}

fn on_shell_completions_scanned(
    store: &mut AppStore,
    cwd: &Path,
    draft: &TextBuffer,
    completion: ShellCompletion,
) {
    if store.effective_working_directory() != cwd
        || &store.composer.buffer != draft
        || store.composer.completion.is_some()
        || store.ui_view.focus != FocusArea::Composer
        || store.ui_view.overlay.is_some()
    {
        return;
    }
    let ShellCompletion {
        range,
        items,
        common_prefix,
    } = completion;
    match items.as_slice() {
        [
            CompletionItem::ShellWord {
                replacement,
                append_space,
                ..
            },
        ] => {
            store
                .composer
                .buffer
                .complete_word(range, replacement, *append_space);
        }
        [] => {}
        _ => {
            if let Some(prefix) = common_prefix {
                store.composer.buffer.complete_word(range, &prefix, false);
                return;
            }
            let query = &draft.as_str()[range.start..draft.cursor_byte()];
            store.composer.completion = Some(CompletionState {
                trigger: CompletionTrigger::Shell { range },
                query: query.to_owned(),
                items,
                selected: 0,
                scroll_offset: 0,
            });
        }
    }
}

fn on_inline_output(
    store: &mut AppStore,
    session_id: &SessionId,
    exec_id: ExecId,
    stream: ShellStreamKind,
    line: String,
) -> bool {
    let max_lines = store.config.tui_config.shell.shell_card_max_lines;
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return false;
    };
    let Some(card) = shell_card_mut(ws.timeline_mut(), exec_id) else {
        return false;
    };
    // Once the eviction counter is saturated, replacing identical lines can be a no-op.
    let before = (card.evicted_lines == usize::MAX).then(|| card.clone());
    card.push_line(stream, line, max_lines);
    before.as_ref().is_none_or(|before| before != card)
}

fn shell_card_mut(timeline: &mut [TimelineItem], exec_id: ExecId) -> Option<&mut ShellCardState> {
    timeline.iter_mut().rev().find_map(|item| match item {
        TimelineItem::ShellCard { card, .. } if card.exec_id == exec_id => Some(card),
        _ => None,
    })
}

#[derive(Clone, Copy)]
struct InlineExitInfo {
    exec_id: ExecId,
    exit_code: Option<i32>,
    cancelled: bool,
    duration_ms: u64,
    now: Instant,
}

struct InlinePartialInfo {
    exec_id: ExecId,
    stream: ShellStreamKind,
    line: String,
    awaiting_input: bool,
}

fn on_inline_dir_changed(
    store: &mut AppStore,
    session_id: &SessionId,
    exec_id: ExecId,
    cwd: std::path::PathBuf,
    effects: &mut Vec<StateEffect>,
) {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if !matches!(ws.activity, SessionActivity::InlineShellRunning { exec_id: current, .. } if current == exec_id)
    {
        return;
    }
    if store.sessions.active_session_id.as_ref() != Some(session_id) {
        ws.shell_cwd = Some(cwd);
        return;
    }

    let changed_workspace = !same_working_directory(store.effective_working_directory(), &cwd);
    store.sessions.working_directory_override = Some(cwd.clone());
    store.composer.completion = None;
    if !changed_workspace {
        return;
    }

    store.sessions.active_session_id = None;
    store.sessions.draft = Some(SessionDraft {
        title: None,
        working_directory: cwd,
    });
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.focus = FocusArea::Composer;
    store.ui_view.sidebar.awaiting_selection = false;
    store.ui_view.follow_timeline();
    if matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::DetailPreview { .. })
    ) {
        store.ui_view.overlay = None;
    }
    sync_active_approval_prompt(store);
    session_actions::reset_workspace_scope(store, effects);
}

fn on_inline_partial_output(
    store: &mut AppStore,
    session_id: &SessionId,
    info: InlinePartialInfo,
) -> bool {
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return false;
    };
    let mut changed = false;
    if let Some(card) = shell_card_mut(ws.timeline_mut(), info.exec_id)
        && card
            .pending_line
            .as_ref()
            .is_none_or(|pending| pending.stream != info.stream || pending.text != info.line)
    {
        card.set_pending_line(info.stream, info.line);
        changed = true;
    }
    if info.awaiting_input
        && store.sessions.active_session_id.as_ref() == Some(session_id)
        && store.ui_view.shell_stdin_exec.is_none()
        && matches!(
            ws.activity,
            SessionActivity::InlineShellRunning { exec_id: cur, .. } if cur == info.exec_id
        )
    {
        store.composer.stash_for_approval();
        store.ui_view.shell_stdin_exec = Some(info.exec_id);
        changed = true;
    }
    changed
}

fn on_inline_exited(
    store: &mut AppStore,
    session_id: &SessionId,
    info: InlineExitInfo,
    effects: &mut Vec<StateEffect>,
) {
    // Any `!cmd` can commit, checkout, stage, or stash behind our back.
    store.repo.invalidate();
    let max_lines = store.config.tui_config.shell.shell_card_max_lines;
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    for item in ws.timeline_mut().iter_mut().rev() {
        if let TimelineItem::ShellCard { card, .. } = item
            && card.exec_id == info.exec_id
        {
            card.flush_pending_line(max_lines);
            card.status = if info.cancelled {
                ShellCardStatus::Cancelled {
                    duration_ms: info.duration_ms,
                }
            } else {
                ShellCardStatus::Exited {
                    exit_code: info.exit_code,
                    duration_ms: info.duration_ms,
                }
            };
            break;
        }
    }
    if info.cancelled {
        ws.divider_notice = Some(DividerNotice::Cancelled { at: info.now });
    } else if info.exit_code.is_some_and(|code| code != 0) {
        ws.divider_notice = Some(DividerNotice::Error { at: info.now });
    }
    if matches!(
        ws.activity,
        SessionActivity::InlineShellRunning { exec_id: cur, .. } if cur == info.exec_id
    ) {
        ws.activity = SessionActivity::Idle;
        if store.ui_view.shell_stdin_exec == Some(info.exec_id) {
            store.ui_view.shell_stdin_exec = None;
            store.composer.restore_after_approval();
        }
        try_drain_next_queued_turn(store, session_id, info.now, effects);
    }
}

#[derive(Clone, Copy)]
struct InlineSpawnFailInfo<'a> {
    exec_id: ExecId,
    error: &'a str,
    now: Instant,
}

fn on_inline_spawn_failed(
    store: &mut AppStore,
    session_id: &SessionId,
    info: InlineSpawnFailInfo<'_>,
    effects: &mut Vec<StateEffect>,
) {
    let max_lines = store.config.tui_config.shell.shell_card_max_lines;
    if let Some(ws) = store.sessions.session_states.get_mut(session_id) {
        for item in ws.timeline_mut().iter_mut().rev() {
            if let TimelineItem::ShellCard { card, .. } = item
                && card.exec_id == info.exec_id
            {
                card.flush_pending_line(max_lines);
                card.status = ShellCardStatus::SpawnFailed {
                    error: info.error.to_owned(),
                };
                break;
            }
        }
        ws.divider_notice = Some(DividerNotice::Error { at: info.now });
        if matches!(
            ws.activity,
            SessionActivity::InlineShellRunning { exec_id: cur, .. } if cur == info.exec_id
        ) {
            ws.activity = SessionActivity::Idle;
            if store.ui_view.shell_stdin_exec == Some(info.exec_id) {
                store.ui_view.shell_stdin_exec = None;
                store.composer.restore_after_approval();
            }
            try_drain_next_queued_turn(store, session_id, info.now, effects);
        }
    }
    push_toast(
        store,
        ToastLevel::Error,
        UiText::with_args("command-start-failed", [("error", info.error)]),
        info.now,
        effects,
    );
}

pub(super) fn handle_config_sync(
    store: &mut AppStore,
    event: ConfigSyncEvent,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match event {
        ConfigSyncEvent::Loaded(outcome) => {
            let old = std::mem::replace(&mut store.config.tui_config, outcome.config);
            apply_tui_config_effects(&old, &store.config.tui_config, effects);
            if let Some(first) = outcome.diagnostics.first() {
                push_toast(
                    store,
                    ToastLevel::Warn,
                    UiText::with_args("config-warning", [("error", &first.message)]),
                    now,
                    effects,
                );
            }
        }
        ConfigSyncEvent::Reloaded(Ok(outcome)) => {
            let old = std::mem::replace(&mut store.config.tui_config, outcome.config);
            apply_tui_config_effects(&old, &store.config.tui_config, effects);
            if let Some(first) = outcome.diagnostics.first() {
                push_toast(
                    store,
                    ToastLevel::Warn,
                    UiText::with_args("tui-reloaded-with-warning", [("error", &first.message)]),
                    now,
                    effects,
                );
            } else {
                push_toast(
                    store,
                    ToastLevel::Info,
                    UiText::key("tui-reloaded"),
                    now,
                    effects,
                );
            }
        }
        ConfigSyncEvent::Reloaded(Err(err)) => {
            push_toast(
                store,
                ToastLevel::Error,
                UiText::with_args("tui-reload-failed", [("error", err)]),
                now,
                effects,
            );
        }
        ConfigSyncEvent::WorkingDirectoryFilesScanned {
            working_directory,
            entries,
        } => {
            if store.effective_working_directory() != working_directory.as_path() {
                // The workspace switched while the scan ran: drop the result and release the
                // in-flight marker so returning to that root can request a fresh scan.
                store
                    .composer
                    .file_index
                    .abandon_refresh(&working_directory);
                return;
            }
            let root = store.effective_working_directory().to_path_buf();
            store
                .composer
                .file_index
                .store(working_directory, entries, now);
            // Re-rank the open popup against the fresh index so a scan that lands mid-typing still
            // reflects the user's current query.
            let Some(query) = store
                .composer
                .completion
                .as_ref()
                .filter(|comp| matches!(comp.trigger, CompletionTrigger::AtFile { .. }))
                .map(|comp| comp.query.clone())
            else {
                return;
            };
            let items = store.composer.file_index.complete(&root, &query);
            if let Some(comp) = store.composer.completion.as_mut() {
                comp.items = items;
                comp.selected = 0;
                comp.scroll_offset = 0;
            }
        }
    }
}

pub(super) fn handle_repo_status(store: &mut AppStore, event: RepoStatusEvent) {
    let RepoStatusEvent::Probed { id, root, status } = event;
    store.repo.finish_probe(id, root, status);
}

pub(super) fn handle_timer(store: &mut AppStore, event: TimerEvent) {
    match event {
        TimerEvent::ToastExpired { now } => {
            if store
                .ui_view
                .toast
                .as_ref()
                .is_some_and(|toast| toast.is_expired(now))
            {
                store.ui_view.toast = None;
            }
        }
        TimerEvent::WelcomeTransitionFinished => {
            if matches!(store.ui_view.scene, SceneState::Transitioning { .. }) {
                store.ui_view.scene = SceneState::Workspace;
            }
        }
    }
}
