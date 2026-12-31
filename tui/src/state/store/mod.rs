//! Authoritative in-memory state store (`AppStore`) and orthogonal slices.

pub mod composer;
pub mod config;
pub mod extensions;
pub(crate) mod model_menu;
pub mod repo;
pub mod sessions;
pub mod ui_view;

use std::path::{Path, PathBuf};

use vela_protocol::contracts::session::SessionMeta;

use crate::config::TuiConfig;
use crate::contracts::{
    ActivityContext, ApprovalContext, CompletionKind, HitMap, InputContext, OverlayKind,
};

pub use composer::{
    CompletionItem, CompletionState, CompletionTrigger, ComposerMode, ComposerSlice,
    FILE_INDEX_TTL, InputHistory, LARGE_PASTE_CHAR_THRESHOLD, MAX_COMPLETION_VISIBLE, TextBuffer,
    WorkingDirectoryFileIndex,
};
pub use config::{ConfigSlice, LocalModelOverride, SelectedModel};
pub use repo::{RepoStatus, RepoStatusSlice};
pub use sessions::{
    ActiveRunMetrics, ActiveStreamBuffer, AgentPhase, CHILD_ACTIVITY_LIMIT, ChildActiveTool,
    ChildActivity, ChildActivityDetail, ChildActivityOutcome, ChildFileOperation, ChildOutcome,
    ChildPhase, ChildProgress, ContextUsage, DividerNotice, InFlightToolCall, LlmRunStats,
    NoticeLevel, QueuedTurn, ResumeTarget, RunCompletionMetrics, SessionActivity,
    SessionRegistrySlice, SessionState, SessionSyncStatus, ShellCardState, ShellCardStatus,
    ShellOutputLine, ShellStreamKind, TimelineItem, ToolCardStatus, TurnQueueState,
};
pub use ui_view::{
    ActiveOverlay, ApprovalChoice, ApprovalPromptState, DetailSource, PickerState, SceneState,
    ScrollState, SessionRowBadge, SidebarRow, SidebarViewState, ToastLevel, ToastNotification,
    UiViewSlice, ViewportSize, format_approval_scope,
};

/// Single-threaded authoritative state store owned by the main `app` loop.
///
/// Only `state::handler` mutates `AppStore` (incrementing `revision`); `ui` and `input`
/// consume `&AppStore` and [`AppStore::to_input_context`] read-only.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppStore {
    revision: u64,
    /// Merged TUI configuration, preset directory, configured profiles and models, and local overrides.
    pub config: ConfigSlice,
    /// Session directory, isolated session state, timelines, and FIFO queues.
    pub sessions: SessionRegistrySlice,
    /// Multiline composer buffer, stashed approval draft, completion bar, and history.
    pub composer: ComposerSlice,
    /// Scene transitions, focus, sidebar, timeline scroll, modal overlays, and toast.
    pub ui_view: UiViewSlice,
    /// Cached `git` branch/work-tree status for the footer badge.
    pub repo: RepoStatusSlice,
}

impl AppStore {
    /// Creates an [`AppStore`] initialized with `tui_config` on the welcome screen.
    #[must_use]
    pub fn with_tui_config(tui_config: TuiConfig) -> Self {
        Self {
            revision: 0,
            config: ConfigSlice::with_tui_config(tui_config),
            sessions: SessionRegistrySlice::default(),
            composer: ComposerSlice::default(),
            ui_view: UiViewSlice::default(),
            repo: RepoStatusSlice::default(),
        }
    }

    /// Creates an [`AppStore`] initialized with `tui_config` and an explicit `working_directory`.
    #[must_use]
    pub fn with_working_directory(tui_config: TuiConfig, working_directory: PathBuf) -> Self {
        Self {
            revision: 0,
            config: ConfigSlice::with_tui_config(tui_config),
            sessions: SessionRegistrySlice::with_working_directory(working_directory),
            composer: ComposerSlice::default(),
            ui_view: UiViewSlice::default(),
            repo: RepoStatusSlice::default(),
        }
    }

    /// Returns the cached git status for the effective working directory, if any.
    #[must_use]
    pub fn repo_status(&self) -> Option<&RepoStatus> {
        self.repo.status_for(self.effective_working_directory())
    }

    /// Returns the directory selected by `!cd`, or the current session, draft, or launch directory.
    #[must_use]
    pub fn effective_working_directory(&self) -> &Path {
        if let Some(root) = &self.sessions.working_directory_override {
            root
        } else if let Some(ws) = self.sessions.active_session_state() {
            &ws.meta.working_directory
        } else if let Some(draft) = &self.sessions.draft {
            &draft.working_directory
        } else {
            &self.sessions.default_working_directory
        }
    }

    /// Iterates over sessions belonging to the current working directory.
    pub(crate) fn working_directory_sessions(&self) -> impl Iterator<Item = &SessionMeta> {
        let root = self.effective_working_directory();
        self.sessions
            .summaries
            .iter()
            .filter(move |meta| same_working_directory(&meta.working_directory, root))
    }

    /// Returns the monotonically increasing state mutation counter.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Increments the monotonic state revision after a meaningful state mutation.
    pub(crate) fn bump_revision(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    /// Returns `true` when composer input is actively redirected to a running inline shell's stdin.
    #[must_use]
    pub fn is_shell_stdin_active(&self) -> bool {
        let Some(exec_id) = self.ui_view.shell_stdin_exec else {
            return false;
        };
        self.ui_view.shell_password_prompt.is_none()
            && self.sessions.active_session_state().is_some_and(|ws| {
                matches!(
                    ws.activity,
                    SessionActivity::InlineShellRunning { exec_id: cur, .. } if cur == exec_id
                )
            })
    }

    /// Projects current store state and the previous frame's [`HitMap`] into [`InputContext`].
    #[must_use]
    pub fn to_input_context<'a>(&self, hit_map: &'a HitMap) -> InputContext<'a> {
        let active_session_state = self.sessions.active_session_state();
        let approval =
            active_session_state.map_or(ApprovalContext::None, |ws| match &ws.activity {
                SessionActivity::WaitingApproval { approval, .. }
                    if self.ui_view.approval_prompt.is_editing_note_for(approval) =>
                {
                    ApprovalContext::EditingNote {
                        has_scopes: !approval.suggested_scopes.is_empty(),
                    }
                }
                _ => ws.activity.to_approval_context(),
            });
        let activity = active_session_state.map_or(
            ActivityContext::Idle {
                queue_paused: false,
            },
            SessionState::to_activity_context,
        );

        InputContext {
            has_selection: self.ui_view.selection.is_some(),
            scene: self.ui_view.scene.to_scene_mode(),
            sidebar_open: self.ui_view.sidebar.open,
            focus: self.ui_view.focus,
            active_overlay: self
                .ui_view
                .overlay
                .as_ref()
                .map_or(OverlayKind::None, ActiveOverlay::kind),
            approval,
            activity,
            completion: self
                .composer
                .completion
                .as_ref()
                .map(|popup| match popup.trigger {
                    CompletionTrigger::Skill { .. } => CompletionKind::Skill,
                    CompletionTrigger::Slash => CompletionKind::Slash,
                    CompletionTrigger::AtFile { .. } => CompletionKind::File,
                    CompletionTrigger::OpenFile { .. } => CompletionKind::OpenFile,
                    CompletionTrigger::Shell { .. } => CompletionKind::Shell,
                }),
            composer_empty: self.composer.buffer.is_empty(),
            shell_stdin_active: self.is_shell_stdin_active(),
            hit_map,
        }
    }
}

pub(crate) fn same_working_directory(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut right = right.components();
        left.components().all(|left| {
            right
                .next()
                .is_some_and(|right| left.as_os_str().eq_ignore_ascii_case(right.as_os_str()))
        }) && right.next().is_none()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{FocusArea, SceneMode};
    use crate::state::ExecId;
    use std::path::PathBuf;
    use std::time::{Instant, SystemTime};
    use vela_protocol::contracts::policy::PendingApprovalItem;
    use vela_protocol::contracts::session::SessionMeta;
    use vela_protocol::{ApprovalId, ApprovalScope, RunId, SessionId, ToolCallId, ToolRiskLevel};

    fn dummy_session_meta(session_id: SessionId) -> SessionMeta {
        SessionMeta {
            busy_elsewhere: false,
            session_id: session_id.clone(),
            title: Some("test".to_owned()),
            folder_id: None,
            root_session_id: session_id,
            parent_session_id: None,
            parent_run_id: None,
            working_directory: PathBuf::from("."),
            default_profile_id: None,
            next_seq: 1,
            created_at: SystemTime::UNIX_EPOCH,
            updated_at: SystemTime::UNIX_EPOCH,
            deleted_at: None,
            trash_batch_id: None,
        }
    }

    #[test]
    fn projects_input_context_across_welcome_approval_and_queue_pause() {
        let hit_map = HitMap::new();
        let mut store = AppStore::with_tui_config(TuiConfig::default());

        let welcome_ctx = store.to_input_context(&hit_map);
        assert_eq!(welcome_ctx.scene, SceneMode::Welcome);
        assert_eq!(welcome_ctx.focus, FocusArea::Composer);
        assert_eq!(welcome_ctx.active_overlay, OverlayKind::None);
        assert!(!welcome_ctx.is_busy());
        assert!(!welcome_ctx.is_approval_pending());
        assert!(welcome_ctx.composer_empty);

        let Ok(sess_id) = SessionId::new("sess-1") else {
            return;
        };
        let meta = dummy_session_meta(sess_id.clone());
        let mut ws = SessionState::from_meta(meta);
        let Ok(run_id) = RunId::new("run-1") else {
            return;
        };
        let Ok(approval_id) = ApprovalId::new("appr-1") else {
            return;
        };
        let Ok(tool_call_id) = ToolCallId::new("call-1") else {
            return;
        };
        ws.activity = SessionActivity::WaitingApproval {
            run_id: run_id.clone(),
            step_index: None,
            approval: PendingApprovalItem {
                approval_id,
                session_id: sess_id.clone(),
                run_id,
                tool_call_id,
                tool_name: "edit".to_owned(),
                risk_level: ToolRiskLevel::Mutating,
                reason: "edit file".to_owned(),
                args_summary: "a.rs".to_owned(),
                suggested_scopes: vec![ApprovalScope::Tool {
                    tool_name: "edit".to_owned(),
                }],
            },
        };
        ws.queue.paused = true;
        store.sessions.active_session_id = Some(sess_id.clone());
        store.sessions.session_states.insert(sess_id, ws);
        store.ui_view.scene = SceneState::Workspace;
        store.composer.buffer.insert_char('x');

        let busy_ctx = store.to_input_context(&hit_map);
        assert_eq!(busy_ctx.scene, SceneMode::Workspace);
        assert!(busy_ctx.is_busy());
        assert!(busy_ctx.is_queue_paused());
        assert!(busy_ctx.is_approval_pending());
        assert!(busy_ctx.approval_has_scopes());
        assert!(!busy_ctx.composer_empty);
    }

    #[test]
    fn shell_card_retains_bounded_lines_and_tracks_evictions() {
        let mut card = ShellCardState::running(
            ExecId::new(1),
            "cargo test".to_owned(),
            PathBuf::from("."),
            Instant::now(),
        );
        card.push_line(ShellStreamKind::Stdout, "line-1".to_owned(), 2);
        card.push_line(ShellStreamKind::Stdout, "line-2".to_owned(), 2);
        card.push_line(ShellStreamKind::Stderr, "line-3".to_owned(), 2);

        assert_eq!(card.lines.len(), 2);
        assert_eq!(card.evicted_lines, 1);
        assert_eq!(card.lines[0].text, "line-2");
        assert_eq!(card.lines[1].text, "line-3");
        assert_eq!(card.lines[1].stream, ShellStreamKind::Stderr);
    }
}
