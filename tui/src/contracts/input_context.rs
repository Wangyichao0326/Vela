//! Read-only state projection consumed by `input` during event translation.

use super::hit_map::HitMap;

/// Active screen scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneMode {
    /// Initial pixel-starfield welcome screen.
    Welcome,
    /// Main workspace (timeline + divider + composer).
    Workspace,
}

/// Focused area when no modal overlay or approval lock is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusArea {
    /// Composer input area (default).
    Composer,
    /// Left session sidebar.
    Sidebar,
    /// Main conversation timeline.
    Timeline,
}

/// Active centered modal overlay kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    /// No modal overlay is open.
    None,
    /// Filterable global command palette (`Ctrl+K`).
    CommandPalette,
    /// Filterable model/profile picker (`/model`).
    ModelPicker,
    /// Permission mode selector (`/policy`).
    PolicyPicker,
    /// Nested model management lists and forms.
    ModelManager,
    /// Read-only scrollable detail/diff/output preview.
    DetailPreview,
    /// Scrollable detail/diff preview for an active pending approval (allows quick decisions).
    ApprovalDetail,
    /// Read-only scrollable help reference (`/help`).
    Help,
    /// Session or recycle-bin confirmation.
    SessionActions,
}

impl OverlayKind {
    /// Returns `true` when any modal overlay is currently active.
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` when the overlay supports typing filter characters.
    #[must_use]
    pub const fn is_filterable(self) -> bool {
        matches!(
            self,
            Self::CommandPalette | Self::ModelPicker | Self::ModelManager
        )
    }
}

/// Approval lock projection for the active session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalContext {
    /// No pending approval gate.
    None,
    /// Waiting on approval action (`[y]`/`[n]`/`[a]`/`[r]`/`[d]` or arrows + `Enter`).
    Pending {
        /// Whether session-scoped approval (`[a]`) is available.
        has_scopes: bool,
    },
    /// Editing an optional inline denial reason inside the approval bar.
    EditingNote {
        /// Whether session-scoped approval (`[a]`) is available.
        has_scopes: bool,
    },
}

/// Active session execution and queue pause projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityContext {
    /// Session is idle.
    Idle {
        /// Whether a previously queued turn list is paused for confirmation.
        queue_paused: bool,
    },
    /// Session has an active agent run, approval wait, or inline shell.
    Busy {
        /// Whether queued turns are paused after interruption.
        queue_paused: bool,
    },
}

impl ActivityContext {
    /// Returns `true` when the active session is busy.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Busy { .. })
    }

    /// Returns `true` when the paused-queue confirmation state is active.
    #[must_use]
    pub const fn is_queue_paused(self) -> bool {
        match self {
            Self::Idle { queue_paused } | Self::Busy { queue_paused } => queue_paused,
        }
    }
}

/// Type of inline completion popup currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// Inline skill reference.
    Skill,
    /// Slash command completion.
    Slash,
    /// Workspace file reference completion (`@`).
    File,
    /// Open-file picker for a bare filename link in the timeline.
    OpenFile,
    /// Inline shell word completion.
    Shell,
}

/// Minimal read-only projection built from `&AppStore` and the previous frame's [`HitMap`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "read-only router projection: each flag gates an independent input scope and folding them into enums would complicate every test context literal"
)]
#[derive(Debug, Clone, Copy)]
pub struct InputContext<'a> {
    /// Whether copy and dismiss should consume the active selection.
    pub has_selection: bool,
    /// Active screen scene.
    pub scene: SceneMode,
    /// Whether the left session sidebar is currently open.
    pub sidebar_open: bool,
    /// Active keyboard focus area.
    pub focus: FocusArea,
    /// Active centered modal overlay.
    pub active_overlay: OverlayKind,
    /// Pending approval lock state.
    pub approval: ApprovalContext,
    /// Active session busy and queue-paused state.
    pub activity: ActivityContext,
    /// Active inline completion popup, if open.
    pub completion: Option<CompletionKind>,
    /// Whether the composer buffer is currently empty.
    pub composer_empty: bool,
    /// Whether composer input is currently redirected to a running shell's PTY stdin.
    pub shell_stdin_active: bool,
    /// Previous frame's hit-testing geometry snapshot.
    pub hit_map: &'a HitMap,
}

impl InputContext<'_> {
    /// Whether ordinary pasted text belongs in the draft.
    #[must_use]
    pub const fn accepts_composer_paste(&self) -> bool {
        matches!(self.focus, FocusArea::Composer)
            && !self.active_overlay.is_active()
            && !self.is_approval_pending()
    }

    /// Returns `true` when the active session is busy.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        self.activity.is_busy()
    }

    /// Returns `true` when the queue is paused awaiting confirmation.
    #[must_use]
    pub const fn is_queue_paused(&self) -> bool {
        self.activity.is_queue_paused()
    }

    /// Returns `true` when an approval prompt is locking input.
    #[must_use]
    pub const fn is_approval_pending(&self) -> bool {
        matches!(
            self.approval,
            ApprovalContext::Pending { .. } | ApprovalContext::EditingNote { .. }
        )
    }

    /// Returns `true` when the approval bar is actively editing an inline denial reason.
    #[must_use]
    pub const fn is_approval_editing_note(&self) -> bool {
        matches!(self.approval, ApprovalContext::EditingNote { .. })
    }

    /// Returns `true` when `[a]` (`AllowForSession`) is enabled for the pending approval.
    #[must_use]
    pub const fn approval_has_scopes(&self) -> bool {
        matches!(
            self.approval,
            ApprovalContext::Pending { has_scopes: true }
                | ApprovalContext::EditingNote { has_scopes: true }
        )
    }
}
