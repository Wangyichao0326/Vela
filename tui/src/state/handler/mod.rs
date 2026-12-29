//! Pure synchronous state reducer (`FCIS` core).

mod command;
mod core;
mod exec;
mod extensions;
mod input;
mod session_actions;

use std::time::Instant;

use vela_protocol::SessionId;
use vela_protocol::contracts::session::derive_title;

use crate::contracts::{FocusArea, ScrollExtents, SidebarTab, TimelineItemId};
use crate::i18n::UiText;
use crate::state::commands::CommandRegistry;
use crate::state::effect::{StateEffect, TimerKind};
use crate::state::events::{ExecId, StateEvent};
use crate::state::store::{
    ActiveOverlay, AgentPhase, AppStore, DetailSource, QueuedTurn, SceneState, SessionActivity,
    SessionSyncStatus, ShellCardState, TimelineItem, ToastLevel, ToastNotification,
};

use command::ensure_workspace_stub;

fn model_warning(store: &AppStore, turn: &QueuedTurn) -> Option<UiText> {
    match turn {
        QueuedTurn::Prompt { .. } if !store.config.has_selected_model() => {
            Some(UiText::key("model-choose"))
        }
        QueuedTurn::Prompt { input } if input.has_image() && store.config.text_only_model() => {
            Some(UiText::key("paste-image-model"))
        }
        _ => None,
    }
}

/// Pure in-memory reducer driving [`AppStore`] transitions and producing [`StateEffect`]s.
#[derive(Debug, Clone, Default)]
pub struct StateHandler {
    commands: CommandRegistry,
}

impl StateHandler {
    /// Creates a new [`StateHandler`] with the built-in [`CommandRegistry`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            commands: CommandRegistry::builtin(),
        }
    }

    /// Returns a shared reference to the active [`CommandRegistry`].
    #[must_use]
    pub const fn commands(&self) -> &CommandRegistry {
        &self.commands
    }

    /// Reduces one [`StateEvent`] against `store`, returning structured side effects.
    #[must_use]
    pub fn handle(&self, store: &mut AppStore, event: StateEvent) -> Vec<StateEffect> {
        self.handle_at(store, event, Instant::now())
    }

    /// Deterministic reduction entry point with explicit `now` timestamp injection for tests.
    #[must_use]
    pub fn handle_at(
        &self,
        store: &mut AppStore,
        event: StateEvent,
        now: Instant,
    ) -> Vec<StateEffect> {
        self.handle_with_scroll_extents(store, event, now, ScrollExtents::default())
    }

    /// Reduces one event using the bounds measured in the latest rendered frame.
    #[must_use]
    pub fn handle_with_scroll_extents(
        &self,
        store: &mut AppStore,
        event: StateEvent,
        now: Instant,
        extents: ScrollExtents,
    ) -> Vec<StateEffect> {
        let mut effects = Vec::new();
        let changed = match event {
            StateEvent::PathChoices {
                session_id,
                root,
                paths,
                ..
            } => input::show_path_choices(store, &session_id, root, paths),
            StateEvent::PathOpenFailed(error) => {
                use crate::state::PathOpenError;
                let key = match error {
                    PathOpenError::Unavailable => "path-unavailable",
                    PathOpenError::Restricted => "path-restricted",
                    PathOpenError::Launcher => "path-open-failed",
                };
                push_toast(store, ToastLevel::Warn, UiText::key(key), now, &mut effects);
                true
            }
            StateEvent::Clipboard(result) => {
                use crate::state::ClipboardResult;
                let (level, message) = match result {
                    ClipboardResult::Copied(count) => (
                        ToastLevel::Info,
                        UiText::with_args("selection-copied", [("count", count.to_string())]),
                    ),
                    ClipboardResult::Sent => (ToastLevel::Info, UiText::key("selection-sent")),
                    ClipboardResult::PasteFailed => (ToastLevel::Warn, UiText::key("paste-failed")),
                    ClipboardResult::InvalidFile => {
                        (ToastLevel::Warn, UiText::key("paste-invalid-file"))
                    }
                    ClipboardResult::ImageTooLarge => {
                        (ToastLevel::Warn, UiText::key("paste-image-too-large"))
                    }
                    ClipboardResult::Failed => (ToastLevel::Warn, UiText::key("selection-failed")),
                };
                push_toast(store, level, message, now, &mut effects);
                true
            }
            StateEvent::Input(crate::contracts::InputEvent::Selection(event)) => {
                input::handle_selection(store, event, &mut effects)
            }
            StateEvent::Input(ev) => {
                input::handle_scroll(store, &ev, extents).unwrap_or_else(|| {
                    track_change(store, |store| {
                        input::handle_input(store, self.commands, ev, now, &mut effects);
                    })
                })
            }
            StateEvent::CoreEvent(ev) => core::handle_core_event(store, *ev, now, &mut effects),
            StateEvent::LocalExec(ev) => exec::handle_local_exec(store, ev, now, &mut effects),
            StateEvent::CoreResponse {
                pending, outcome, ..
            } => track_change(store, |store| {
                core::handle_core_response(store, pending, *outcome, now, &mut effects);
            }),
            StateEvent::Management(ev) => track_change(store, |store| {
                core::handle_management(store, ev, now, &mut effects);
            }),
            StateEvent::ConfigSync(ev) => track_change(store, |store| {
                exec::handle_config_sync(store, *ev, now, &mut effects);
            }),
            StateEvent::RepoStatus(ev) => {
                track_change(store, |store| exec::handle_repo_status(store, ev))
            }
            StateEvent::Timer(ev) => track_change(store, |store| exec::handle_timer(store, ev)),
        };
        let clear = store.ui_view.selection.is_some()
            && (store.ui_view.overlay.is_some()
                || store.ui_view.shell_password_prompt.is_some()
                || !store.config.tui_config.input.mouse_enabled
                || store.sessions.active_session_state().is_some_and(|ws| {
                    matches!(ws.activity, SessionActivity::WaitingApproval { .. })
                }));
        if clear {
            store.ui_view.selection = None;
        }
        if changed || clear {
            store.bump_revision();
        }
        effects
    }
}

pub(super) use input::reconcile_scroll_extents;

// The reducers for scrolling and stream deltas detect changes at the point of mutation.
// Other events can change several store slices and compare against their own before-image.
fn track_change(store: &mut AppStore, reduce: impl FnOnce(&mut AppStore)) -> bool {
    let before = store.clone();
    reduce(store);
    // Completion results and mode switches can replace the draft outside handle_composer.
    if store.ui_view.composer_scroll.is_some() && store.composer.buffer != before.composer.buffer {
        store.ui_view.composer_scroll = None;
    }
    *store != before
}

pub(super) fn push_toast(
    store: &mut AppStore,
    level: ToastLevel,
    message: impl Into<UiText>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let toast = ToastNotification::new(level, message, now);
    let expires_at = toast.expires_at;
    store.ui_view.toast = Some(toast);
    effects.push(StateEffect::ScheduleTimer {
        kind: TimerKind::ToastExpire,
        at: expires_at,
    });
}

fn set_session_sidebar_open(store: &mut AppStore, open: bool, effects: &mut Vec<StateEffect>) {
    store.ui_view.sidebar.open = open;
    if open {
        if matches!(store.ui_view.scene, SceneState::Welcome) {
            store.ui_view.scene = SceneState::Workspace;
        }
        reveal_active_session(store, effects);
        // Reopening always brings the cursor row back into view, wherever it was left.
        reveal_sidebar_cursor(store);
        store.ui_view.focus = FocusArea::Sidebar;
        store.composer.completion = None;
    } else {
        store.ui_view.sidebar.tab = SidebarTab::Sessions;
        if store.ui_view.focus == FocusArea::Sidebar {
            store.ui_view.focus = FocusArea::Composer;
        }
        if std::mem::take(&mut store.ui_view.sidebar.awaiting_selection)
            && store.sessions.active_session_id.is_none()
            && store.sessions.draft.is_none()
        {
            store.ui_view.scene = SceneState::Welcome;
        }
    }
}

/// Renders the most recent session as soon as the sidebar becomes visible.
///
/// A cold start has no active session, so the reading pane would stay blank until the user
/// opened a row. Revealing the most recent session in the current workspace keeps the cursor
/// and the timeline in sync on first open.
///
/// Returns `true` when a session was activated.
fn reveal_active_session(store: &mut AppStore, effects: &mut Vec<StateEffect>) -> bool {
    if store.sessions.active_session_id.is_some()
        || store.sessions.draft.is_some()
        || store.ui_view.sidebar.tab == SidebarTab::Trash
        || store.ui_view.sidebar.awaiting_selection
    {
        return false;
    }
    let Some(session_id) = store
        .working_directory_sessions()
        .next()
        .map(|meta| meta.session_id.clone())
    else {
        return false;
    };
    let focus = store.ui_view.focus;
    switch_to_session(store, session_id, effects);
    // Auto-reveal must not steal the keyboard from wherever the user already is.
    store.ui_view.focus = focus;
    // The revealed session is always the first summary, so the cursor follows it.
    store.ui_view.sidebar.selected_index = 0;
    reveal_sidebar_cursor(store);
    true
}

/// Scrolls the sidebar the minimal amount that keeps the cursor row inside the viewport.
fn reveal_sidebar_cursor(store: &mut AppStore) {
    if store.ui_view.sidebar.tab == SidebarTab::Trash {
        session_actions::reveal_trash_cursor(store);
        return;
    }
    let row = store.ui_view.sidebar.selected_row(store);
    store.ui_view.sidebar.scroll_to_row(row);
}

pub(super) fn switch_to_session(
    store: &mut AppStore,
    session_id: SessionId,
    effects: &mut Vec<StateEffect>,
) {
    let sync = ensure_workspace_stub(store, &session_id);
    store.sessions.active_session_id = Some(session_id.clone());
    store.ui_view.sidebar.awaiting_selection = false;
    store.sessions.draft = None;
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.focus = FocusArea::Composer;
    store.ui_view.overlay = None;
    store.ui_view.shell_stdin_exec = None;
    store.composer.completion = None;
    store.ui_view.follow_timeline();
    sync_active_approval_prompt(store);
    let index = store
        .working_directory_sessions()
        .position(|meta| meta.session_id == session_id);
    if let Some(index) = index {
        store.ui_view.sidebar.selected_index = index;
    }

    if matches!(sync, Some(SessionSyncStatus::SummaryOnly) | None) {
        if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
            ws.sync_status = SessionSyncStatus::Loading;
        }
        effects.push(StateEffect::LoadSession { session_id });
    }
}

pub(super) fn interrupt_active_session_state(
    store: &mut AppStore,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let Some(session_id) = store.sessions.active_session_id.clone() else {
        return;
    };
    let Some(ws) = store.sessions.session_states.get_mut(&session_id) else {
        return;
    };

    match ws.activity.clone() {
        SessionActivity::Idle => {}
        SessionActivity::AgentRunning { run_id, .. } => {
            if !ws.queue.pending.is_empty() {
                ws.queue.paused = true;
            }
            effects.push(StateEffect::CancelRun { session_id, run_id });
        }
        SessionActivity::WaitingApproval {
            run_id, step_index, ..
        } => {
            if !ws.queue.pending.is_empty() {
                ws.queue.paused = true;
            }
            ws.queued_approvals.clear();
            ws.activity = SessionActivity::AgentRunning {
                run_id: run_id.clone(),
                step_index,
                max_steps: None,
                phase: AgentPhase::Streaming,
            };
            ws.sync_approval_pause(now);
            store.composer.restore_after_approval();
            sync_active_approval_prompt(store);
            effects.push(StateEffect::CancelRun { session_id, run_id });
        }
        SessionActivity::InlineShellRunning { exec_id, .. } => {
            if !ws.queue.pending.is_empty() {
                ws.queue.paused = true;
            }
            if store.ui_view.shell_stdin_exec == Some(exec_id) {
                store.ui_view.shell_stdin_exec = None;
                store.composer.restore_after_approval();
            }
            effects.push(StateEffect::KillInlineShell { exec_id });
        }
    }
}

pub(super) fn sync_active_approval_prompt(store: &mut AppStore) {
    let active = store
        .sessions
        .active_session_state()
        .and_then(|ws| match &ws.activity {
            SessionActivity::WaitingApproval { approval, .. } => Some(approval),
            _ => None,
        });
    store.ui_view.approval_prompt.sync_for(active);
    if active.is_none()
        && matches!(
            store.ui_view.overlay,
            Some(ActiveOverlay::DetailPreview {
                source: DetailSource::PendingApproval { .. },
                ..
            })
        )
    {
        store.ui_view.overlay = None;
    }
}

pub(super) fn dispatch_turn_on_session(
    store: &mut AppStore,
    session_id: &SessionId,
    turn: QueuedTurn,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    let profile_id = store.config.active_override.active_profile_id.clone();
    let warning = model_warning(store, &turn);
    let foreground_cwd = (matches!(&turn, QueuedTurn::InlineShell { .. })
        && store.sessions.active_session_id.as_ref() == Some(session_id))
    .then(|| store.effective_working_directory().to_path_buf());
    let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
        return;
    };
    if let Some(message) = warning {
        ws.queue.pending.push_front(turn);
        ws.queue.paused = true;
        push_toast(store, ToastLevel::Warn, message, now, effects);
        return;
    }
    ws.divider_notice = None;
    match turn {
        QueuedTurn::Prompt { input } => {
            let text = input.display_text();
            // The first user message doubles as the session title, matching what `vela-core` persists.
            if ws.meta.title.is_none()
                && !ws
                    .timeline
                    .iter()
                    .any(|item| matches!(item, TimelineItem::UserMessage { .. }))
            {
                let title = derive_title(&text);
                if let Some(meta) = store
                    .sessions
                    .summaries
                    .iter_mut()
                    .find(|meta| &meta.session_id == session_id)
                {
                    meta.title.clone_from(&title);
                }
                ws.meta.title = title;
            }
            ws.timeline_mut().push(TimelineItem::UserMessage {
                id: TimelineItemId::next(),
                text,
                run_id: None,
            });
            ws.begin_run_metrics(now);
            effects.push(StateEffect::StartRun {
                session_id: session_id.clone(),
                input,
                profile_id,
            });
        }
        QueuedTurn::InlineShell { command } => {
            if store.sessions.active_session_id.as_ref() == Some(session_id) {
                store.ui_view.scene = SceneState::Workspace;
            }
            let exec_id = ExecId::next();
            let item_id = TimelineItemId::next();
            let cwd = foreground_cwd.unwrap_or_else(|| ws.working_directory().to_path_buf());
            ws.timeline_mut().push(TimelineItem::ShellCard {
                id: item_id,
                card: ShellCardState::running(exec_id, command.clone(), cwd.clone(), now),
            });
            ws.activity = SessionActivity::InlineShellRunning {
                exec_id,
                command: command.clone(),
                item_id,
                started_at: now,
            };
            effects.push(StateEffect::SpawnInlineShell {
                session_id: session_id.clone(),
                exec_id,
                command,
                cwd,
            });
            store.sessions.remember_session(session_id);
        }
    }
}

pub(super) fn try_drain_next_queued_turn(
    store: &mut AppStore,
    session_id: &SessionId,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if store.ui_view.sidebar.pending.contains(session_id) {
        return;
    }
    let next_turn = {
        let Some(ws) = store.sessions.session_states.get_mut(session_id) else {
            return;
        };
        if !ws.activity.is_idle() || ws.queue.paused {
            return;
        }
        ws.queue.pending.pop_front()
    };

    let Some(turn) = next_turn else {
        return;
    };

    if store.sessions.active_session_id.as_ref() != Some(session_id)
        && model_warning(store, &turn).is_none()
    {
        let label = store
            .sessions
            .session_states
            .get(session_id)
            .and_then(|ws| ws.meta.title.as_deref())
            .unwrap_or_else(|| session_id.as_str());
        push_toast(
            store,
            ToastLevel::Info,
            UiText::with_args("background-queue-start", [("session", label)]),
            now,
            effects,
        );
    }

    dispatch_turn_on_session(store, session_id, turn, now, effects);
}
