//! View control, scene transitions, sidebar, scroll, modal overlays, and toast slice.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::contracts::session::SessionMeta;
use vela_protocol::{ApprovalId, ApprovalScope, SessionId};

use crate::contracts::{
    FocusArea, OverlayKind, SceneMode, ScrollExtents, SessionChoice, SidebarTab, TimelineItemId,
};
use crate::state::commands::CommandId;
use crate::state::events::ExecId;

use super::AppStore;
use super::composer::TextBuffer;
use super::sessions::SessionActivity;

/// Default lifetime for top-left toast notifications (`2.5s`).
pub const DEFAULT_TOAST_DURATION: Duration = Duration::from_millis(2500);

/// Mutually exclusive screen scene state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SceneState {
    /// Pixel-starfield welcome screen shown on startup or after `/new`.
    #[default]
    Welcome,
    /// 250~350ms fade-out transition from welcome screen into workspace.
    Transitioning {
        /// Monotonic start timestamp driving the `tachyonfx` dissolve curve.
        started_at: Instant,
    },
    /// Main conversation workspace.
    Workspace,
}

impl SceneState {
    /// Projects this scene state into [`SceneMode`] for `input` routing.
    #[must_use]
    pub const fn to_scene_mode(self) -> SceneMode {
        match self {
            Self::Welcome => SceneMode::Welcome,
            Self::Transitioning { .. } | Self::Workspace => SceneMode::Workspace,
        }
    }
}

/// Leading status badge painted on a sidebar session row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRowBadge {
    /// Idle session.
    Plain,
    /// Session with a run or `!cmd` in flight.
    Busy,
    /// A peer owns this session and its approvals.
    OtherInstance,
    /// Session blocked on a pending approval.
    WaitingApproval,
}

/// A session listed in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRow {
    /// Session opened by this row.
    pub session_id: SessionId,
    /// Display label (title, falling back to the session ID).
    pub label: String,
    /// Leading status badge.
    pub badge: SessionRowBadge,
    /// Whether the sidebar cursor sits on this row.
    pub highlighted: bool,
    /// Last update time, shown for repeated titles.
    pub updated_at: Option<SystemTime>,
}

/// Left session sidebar view state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarViewState {
    /// Whether the left sidebar is expanded (`Ctrl+B` / `/session`).
    pub open: bool,
    /// Highlighted row index in the current workspace's session list.
    pub selected_index: usize,
    /// Vertical scroll offset in rows.
    pub scroll_offset: usize,
    /// Viewport height in rows reported by the last rendered frame (`0` = not measured yet).
    pub visible_rows: usize,
    /// The current sidebar tab.
    pub tab: SidebarTab,
    /// Recycle bin list and navigation state.
    pub(crate) trash: TrashSidebar,
    /// Sessions with a mutation waiting for a Core reply.
    pub(crate) pending: HashSet<SessionId>,
    /// The reading pane was cleared when its session moved to trash.
    pub(crate) awaiting_selection: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct TrashSidebar {
    pub(crate) entries: Vec<SessionMeta>,
    pub(crate) selected_index: usize,
    pub(crate) scroll_offset: usize,
    pub(crate) request_id: u64,
    pub(crate) status: TrashListStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TrashListStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed,
}

impl SidebarViewState {
    pub(crate) fn can_empty_trash(&self) -> bool {
        self.open
            && self.tab == SidebarTab::Trash
            && self.trash.status == TrashListStatus::Ready
            && !self.trash.entries.is_empty()
            && (self.pending.is_empty()
                || self
                    .trash
                    .entries
                    .iter()
                    .all(|entry| !self.pending.contains(&entry.session_id)))
    }

    pub(crate) fn scroll_offset_mut(&mut self) -> &mut usize {
        match self.tab {
            SidebarTab::Sessions => &mut self.scroll_offset,
            SidebarTab::Trash => &mut self.trash.scroll_offset,
        }
    }

    pub(crate) fn selected_session<'a>(&'a self, store: &'a AppStore) -> Option<&'a SessionMeta> {
        match self.tab {
            SidebarTab::Sessions => store.working_directory_sessions().nth(self.selected_index),
            SidebarTab::Trash => self.trash.entries.get(self.trash.selected_index),
        }
    }

    /// Returns the current workspace's session rows in registry order.
    #[must_use]
    pub fn rows(&self, store: &AppStore) -> Vec<SidebarRow> {
        let mut title_counts = HashMap::new();
        for title in store
            .working_directory_sessions()
            .filter_map(|meta| meta.title.as_deref())
        {
            *title_counts.entry(title).or_insert(0_usize) += 1;
        }
        store
            .working_directory_sessions()
            .enumerate()
            .map(|(index, meta)| {
                let ws = store.sessions.session_states.get(&meta.session_id);
                let badge = if ws
                    .is_some_and(|w| matches!(w.activity, SessionActivity::WaitingApproval { .. }))
                {
                    SessionRowBadge::WaitingApproval
                } else if ws.is_some_and(|w| w.activity.is_busy()) {
                    SessionRowBadge::Busy
                } else if meta.busy_elsewhere {
                    SessionRowBadge::OtherInstance
                } else {
                    SessionRowBadge::Plain
                };
                SidebarRow {
                    label: meta
                        .title
                        .clone()
                        .unwrap_or_else(|| meta.session_id.as_str().to_owned()),
                    highlighted: index == self.selected_index,
                    session_id: meta.session_id.clone(),
                    badge,
                    updated_at: meta
                        .title
                        .as_deref()
                        .and_then(|title| title_counts.get(title))
                        .filter(|&&count| count > 1)
                        .map(|_| meta.updated_at),
                }
            })
            .collect()
    }

    /// Returns the cursor row in the current workspace's session list.
    #[must_use]
    pub fn selected_row(&self, store: &AppStore) -> Option<usize> {
        store
            .working_directory_sessions()
            .nth(self.selected_index)
            .map(|_| self.selected_index)
    }

    /// Scrolls the minimal amount that keeps `row` inside the viewport.
    ///
    /// Does nothing until a frame has reported [`Self::visible_rows`]; the final upper clamp
    /// stays with `reconcile_scroll_extents`, which owns the real content length.
    pub fn scroll_to_row(&mut self, row: Option<usize>) {
        let Some(row) = row else {
            return;
        };
        if self.visible_rows == 0 {
            return;
        }
        let visible_rows = self.visible_rows;
        let offset = self.scroll_offset_mut();
        if row < *offset {
            *offset = row;
        } else if row >= offset.saturating_add(visible_rows) {
            *offset = row.saturating_add(1).saturating_sub(visible_rows);
        }
    }
}

/// Vertical scroll state for the main timeline viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollState {
    /// Timeline scroll offset measured from the bottom.
    pub offset: usize,
    /// Whether the timeline automatically sticks to the newest bottom line.
    pub pinned_to_bottom: bool,
}

/// The top of a manually scrolled viewport. During streaming the answer can
/// move when its preceding thinking preview folds into an archived card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineReading {
    pub first_line: usize,
    pub answer_row: Option<(TimelineItemId, usize)>,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self {
            offset: 0,
            pinned_to_bottom: true,
        }
    }
}

/// Shared filter/selection state for [`ActiveOverlay::CommandPalette`] and [`ActiveOverlay::ModelPicker`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PickerState {
    /// Live filter text typed inside the modal.
    pub query: String,
    /// Highlighted item index within the filtered results.
    pub selected: usize,
}

/// Origin descriptor for [`ActiveOverlay::DetailPreview`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailSource {
    /// Previewing a pending approval's full details (`[d]`).
    PendingApproval {
        /// Tool name awaiting approval.
        tool_name: String,
    },
}

/// Single mutually exclusive centered modal overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveOverlay {
    /// Searchable skill and MCP catalog.
    Extensions {
        /// Active section.
        section: super::extensions::Section,
        /// Search text and selection.
        picker: PickerState,
    },
    /// Global `Ctrl+K` command palette backed by `CommandRegistry`.
    CommandPalette {
        /// Filter and highlight cursor state.
        picker: PickerState,
        /// Filtered command IDs matching `picker.query`.
        matched_commands: Vec<CommandId>,
    },
    /// `/model` picker backed by `ConfigSlice::models` / `profiles`.
    ModelPicker {
        /// Filter and highlight cursor state.
        picker: PickerState,
    },
    /// Picker for the user-global permission mode.
    PolicyPicker {
        /// Index of the highlighted permission mode.
        selected: usize,
    },
    /// Nested pages of the `/model` management overlay.
    ModelManager(Box<super::model_menu::ModelMenu>),
    /// Session or recycle-bin confirmation.
    SessionActions(SessionDialog),
    /// Scrollable detail/diff/output preview modal.
    DetailPreview {
        /// Header title.
        title: crate::i18n::UiText,
        /// Originating entity kind.
        source: DetailSource,
        /// Full preview body lines.
        content: crate::i18n::UiText,
        /// Vertical scroll offset in lines.
        scroll_offset: usize,
    },
    /// Scrollable `/help` command and keybinding reference modal.
    Help {
        /// Vertical scroll offset in lines.
        scroll_offset: usize,
    },
}

impl ActiveOverlay {
    /// Projects this active overlay into [`OverlayKind`] for `input` routing.
    #[must_use]
    pub const fn kind(&self) -> OverlayKind {
        match self {
            Self::CommandPalette { .. } | Self::Extensions { .. } => OverlayKind::CommandPalette,
            Self::ModelPicker { .. } => OverlayKind::ModelPicker,
            Self::PolicyPicker { .. } => OverlayKind::PolicyPicker,
            Self::ModelManager(_) => OverlayKind::ModelManager,
            Self::SessionActions(_) => OverlayKind::SessionActions,
            Self::DetailPreview {
                source: DetailSource::PendingApproval { .. },
                ..
            } => OverlayKind::ApprovalDetail,
            Self::Help { .. } => OverlayKind::Help,
        }
    }
}

/// Action dialog bound to the entities present when the dialog opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDialog {
    pub(crate) target: SessionDialogTarget,
    pub(crate) selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionDialogTarget {
    Single {
        session_id: SessionId,
        mode: SessionDialogMode,
    },
    EmptyTrash {
        sessions: Vec<SessionId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionDialogMode {
    Purge,
    Discard,
}

impl SessionDialog {
    pub(crate) fn choices(&self) -> &'static [SessionChoice] {
        match &self.target {
            SessionDialogTarget::EmptyTrash { .. } => {
                &[SessionChoice::Cancel, SessionChoice::EmptyTrash]
            }
            SessionDialogTarget::Single {
                mode: SessionDialogMode::Purge,
                ..
            } => &[SessionChoice::Cancel, SessionChoice::Purge],
            SessionDialogTarget::Single {
                mode: SessionDialogMode::Discard,
                ..
            } => &[SessionChoice::Cancel, SessionChoice::Discard],
        }
    }
}

/// Severity level for top-left [`ToastNotification`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    /// Informational feedback (e.g. background session queue started, config reloaded).
    Info,
    /// Non-fatal warning (e.g. keymap diagnostic, unknown slash command).
    Warn,
    /// Recoverable error (e.g. `VelaCallError`, invalid `tui.toml` reload).
    Error,
}

/// Short-lived notification rendered in the top-left corner of the main viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastNotification {
    /// Visual severity.
    pub level: ToastLevel,
    /// Single-line concise diagnostic message.
    pub message: crate::i18n::UiText,
    /// Expiration timestamp (default `now + 2.5s`).
    pub expires_at: Instant,
}

impl ToastNotification {
    /// Creates a toast notification expiring after `DEFAULT_TOAST_DURATION`.
    #[must_use]
    pub fn new(level: ToastLevel, message: impl Into<crate::i18n::UiText>, now: Instant) -> Self {
        Self {
            level,
            message: message.into(),
            expires_at: now + DEFAULT_TOAST_DURATION,
        }
    }

    /// Returns `true` if `now` is at or past [`Self::expires_at`].
    #[must_use]
    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

/// Last observed terminal viewport size in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewportSize {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

/// Selectable actions in the workspace approval bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// Allow tool execution once (`y`).
    AllowOnce,
    /// Allow for the remainder of the session (`a`).
    AllowForSession,
    /// Deny tool execution immediately (`n`).
    Deny,
    /// Enter inline denial-reason input (`r`).
    DenyWithNote,
    /// Open full approval payload/diff preview (`d`).
    InspectDetail,
}

/// Interactive focus and inline denial-reason state for the active approval bar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApprovalPromptState {
    /// Approval item ID that owns `selected` and `editing_note`.
    pub approval_id: Option<ApprovalId>,
    /// Highlighted option index within [`Self::choices`].
    pub selected: usize,
    /// Whether the action row is currently editing an optional denial reason.
    pub editing_note: bool,
    /// Editable denial reason text buffer.
    pub note_buffer: TextBuffer,
}

impl ApprovalPromptState {
    const CHOICES_WITH_SCOPE: &[ApprovalChoice] = &[
        ApprovalChoice::AllowOnce,
        ApprovalChoice::AllowForSession,
        ApprovalChoice::Deny,
        ApprovalChoice::DenyWithNote,
        ApprovalChoice::InspectDetail,
    ];
    const CHOICES_WITHOUT_SCOPE: &[ApprovalChoice] = &[
        ApprovalChoice::AllowOnce,
        ApprovalChoice::Deny,
        ApprovalChoice::DenyWithNote,
        ApprovalChoice::InspectDetail,
    ];

    /// Returns the ordered selectable choices for an approval item.
    #[must_use]
    pub const fn choices(has_scopes: bool) -> &'static [ApprovalChoice] {
        if has_scopes {
            Self::CHOICES_WITH_SCOPE
        } else {
            Self::CHOICES_WITHOUT_SCOPE
        }
    }

    /// Resolves the focused choice index for `approval`, falling back cleanly if unsynced.
    #[must_use]
    pub fn resolved_selected(&self, approval: &PendingApprovalItem) -> usize {
        let has_scopes = !approval.suggested_scopes.is_empty();
        let len = Self::choices(has_scopes).len();
        if self.approval_id.as_ref() == Some(&approval.approval_id) {
            self.selected.min(len.saturating_sub(1))
        } else {
            0 // AllowOnce is first in both choice lists.
        }
    }

    /// Returns `true` when inline denial-reason editing is active for `approval`.
    #[must_use]
    pub fn is_editing_note_for(&self, approval: &PendingApprovalItem) -> bool {
        self.editing_note && self.approval_id.as_ref() == Some(&approval.approval_id)
    }

    /// Synchronizes focus and note state to the active pending approval item (or clears it).
    pub fn sync_for(&mut self, approval: Option<&PendingApprovalItem>) {
        let Some(item) = approval else {
            self.clear();
            return;
        };
        if self.approval_id.as_ref() != Some(&item.approval_id) {
            self.clear();
            self.approval_id = Some(item.approval_id.clone());
        }
    }

    /// Clears all approval prompt UI state.
    pub fn clear(&mut self) {
        self.approval_id = None;
        self.selected = 0;
        self.editing_note = false;
        self.note_buffer.clear();
    }
}

/// Formats an [`ApprovalScope`] into a concise human-readable grant summary.
#[must_use]
pub fn format_approval_scope(scope: &ApprovalScope) -> String {
    match scope {
        ApprovalScope::CommandPrefix { tokens } => {
            let cmd = tokens.join(" ");
            if cmd.is_empty() {
                "shell".to_owned()
            } else {
                format!("{cmd}*")
            }
        }
        ApprovalScope::PathPrefix {
            tool_name,
            root_path,
        } => {
            let leaf = root_path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map_or_else(|| root_path.to_string_lossy().into_owned(), str::to_owned);
            format!("{tool_name} in {leaf}/")
        }
        ApprovalScope::Tool { tool_name } => tool_name.clone(),
    }
}

/// View control, focus, scroll, overlay, and toast slice (`Store.ui_view`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiViewSlice {
    /// Temporary selection in the reading column or composer.
    pub selection: Option<Box<crate::contracts::selection::TextSelection>>,
    /// Current screen scene or welcome-to-workspace transition.
    pub scene: SceneState,
    /// Active keyboard focus area when no modal/approval lock is active.
    pub focus: FocusArea,
    /// Left session sidebar state.
    pub sidebar: SidebarViewState,
    /// Main timeline vertical scroll and bottom-pin state.
    pub timeline_scroll: ScrollState,
    pub(crate) timeline_reading: Option<TimelineReading>,
    /// First visible wrapped draft row during manual scrolling. `None` follows the cursor.
    pub composer_scroll: Option<usize>,
    /// Keep the clicked row in place while editing a scrolled draft.
    pub(crate) composer_edit_start: Option<usize>,
    /// Expanded or collapsed card whose position the next timeline layout should anchor.
    pub(crate) timeline_card_anchor: Option<(TimelineItemId, u16)>,
    /// Active centered modal overlay, if any.
    pub overlay: Option<ActiveOverlay>,
    /// Active top-left toast notification, if any.
    pub toast: Option<ToastNotification>,
    /// Last reported terminal viewport dimensions.
    pub viewport: ViewportSize,
    /// Whether the host terminal window currently has OS focus.
    pub terminal_focused: bool,
    /// Sudo prompt and mask length currently displayed in the composer.
    pub(crate) shell_password_prompt: Option<(String, usize)>,
    /// Running inline shell execution ID receiving composer stdin passthrough, if active.
    pub shell_stdin_exec: Option<ExecId>,
    /// Focus and inline denial-reason state for the workspace approval bar.
    pub approval_prompt: ApprovalPromptState,
}

impl UiViewSlice {
    pub(crate) fn follow_timeline(&mut self) {
        self.timeline_scroll = ScrollState::default();
        self.timeline_reading = None;
        self.timeline_card_anchor = None;
    }

    pub(crate) fn set_timeline_offset(&mut self, offset: usize, extents: ScrollExtents) {
        self.timeline_scroll = ScrollState {
            offset,
            pinned_to_bottom: offset == 0,
        };
        self.timeline_reading = extents.timeline.filter(|_| offset > 0).map(|max| {
            let first_line = max.saturating_sub(offset);
            let answer_row = extents
                .timeline_answer
                .and_then(|(id, start)| first_line.checked_sub(start).map(|row| (id, row)));
            TimelineReading {
                first_line,
                answer_row,
            }
        });
    }

    pub(crate) fn timeline_offset(&self, max: Option<usize>) -> usize {
        if self.timeline_scroll.pinned_to_bottom {
            return 0;
        }
        match (max, self.timeline_reading) {
            (Some(max), Some(reading)) => max.saturating_sub(reading.first_line),
            // Input can arrive before the first measured frame.
            _ => self.timeline_scroll.offset.min(max.unwrap_or(usize::MAX)),
        }
    }
}

impl Default for UiViewSlice {
    fn default() -> Self {
        Self {
            selection: None,
            scene: SceneState::Welcome,
            focus: FocusArea::Composer,
            sidebar: SidebarViewState::default(),
            timeline_scroll: ScrollState::default(),
            timeline_reading: None,
            composer_scroll: None,
            composer_edit_start: None,
            timeline_card_anchor: None,
            overlay: None,
            toast: None,
            viewport: ViewportSize::default(),
            terminal_focused: true,
            shell_password_prompt: None,
            shell_stdin_exec: None,
            approval_prompt: ApprovalPromptState::default(),
        }
    }
}
