//! Built-in default keybindings and action identifiers for all 8 scopes.

/// Scope identifiers matching `[input.keymap.<scope>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeymapScope {
    /// Global shortcuts.
    Global,
    /// Composer text input.
    Composer,
    /// Inline `/` and `@` completion popup.
    Completion,
    /// Single-key tool approval prompt.
    Approval,
    /// Paused turn queue confirmation.
    QueuePaused,
    /// Centered modal overlays.
    Overlay,
    /// Left session sidebar.
    Sidebar,
    /// Main conversation timeline.
    Timeline,
}

impl KeymapScope {
    /// Returns the configuration section name for diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Composer => "composer",
            Self::Completion => "completion",
            Self::Approval => "approval",
            Self::QueuePaused => "queue_paused",
            Self::Overlay => "overlay",
            Self::Sidebar => "sidebar",
            Self::Timeline => "timeline",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalAction {
    InterruptOrQuit,
    CancelOrDismiss,
    ToggleSidebar,
    OpenCommandPalette,
    CyclePolicyMode,
    RedrawScreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerAction {
    Paste,
    Clear,
    Submit,
    Newline,
    DeleteWordBack,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionAction {
    SelectPrev,
    SelectNext,
    Accept,
    Dismiss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalAction {
    AllowOnce,
    Deny,
    AllowForSession,
    DenyWithNote,
    InspectDetail,
    SelectPrev,
    SelectNext,
    Confirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueuePausedAction {
    Resume,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayCommonAction {
    Close,
    PageUp,
    PageDown,
    Confirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayPickerAction {
    SelectPrev,
    SelectNext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayViewerAction {
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidebarAction {
    SelectPrev,
    SelectNext,
    OpenSession,
    Close,
    FocusComposer,
    ToggleTab,
    DeleteSelected,
    RestoreSelected,
    EmptyTrash,
    NewSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineAction {
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    ToggleOrInspect,
    FocusComposer,
}

pub(crate) const DEFAULT_GLOBAL_INTERRUPT_OR_QUIT: &[&str] = &["ctrl+c"];
pub(crate) const DEFAULT_GLOBAL_CANCEL_OR_DISMISS: &[&str] = &["esc"];
pub(crate) const DEFAULT_GLOBAL_TOGGLE_SIDEBAR: &[&str] = &["ctrl+b"];
pub(crate) const DEFAULT_GLOBAL_OPEN_COMMAND_PALETTE: &[&str] = &["ctrl+k"];
pub(crate) const DEFAULT_GLOBAL_CYCLE_POLICY_MODE: &[&str] = &["shift+tab", "alt+m"];
pub(crate) const DEFAULT_GLOBAL_REDRAW_SCREEN: &[&str] = &["ctrl+l"];

#[cfg(windows)]
pub(crate) const DEFAULT_COMPOSER_PASTE: &[&str] = &["ctrl+v", "alt+v"];
#[cfg(not(windows))]
pub(crate) const DEFAULT_COMPOSER_PASTE: &[&str] = &["ctrl+v"];
pub(crate) const DEFAULT_COMPOSER_CLEAR: &[&str] = &["ctrl+u"];
pub(crate) const DEFAULT_COMPOSER_SUBMIT: &[&str] = &["enter"];
pub(crate) const DEFAULT_COMPOSER_NEWLINE: &[&str] = &["shift+enter", "alt+enter", "ctrl+j"];
pub(crate) const DEFAULT_COMPOSER_DELETE_WORD_BACK: &[&str] = &["ctrl+w", "alt+backspace"];
pub(crate) const DEFAULT_COMPOSER_MOVE_WORD_LEFT: &[&str] = &["ctrl+left", "alt+b"];
pub(crate) const DEFAULT_COMPOSER_MOVE_WORD_RIGHT: &[&str] = &["ctrl+right", "alt+f"];
pub(crate) const DEFAULT_COMPOSER_MOVE_LINE_START: &[&str] = &["home", "ctrl+a"];
pub(crate) const DEFAULT_COMPOSER_MOVE_LINE_END: &[&str] = &["end", "ctrl+e"];

pub(crate) const DEFAULT_COMPLETION_SELECT_PREV: &[&str] = &["up", "ctrl+p"];
pub(crate) const DEFAULT_COMPLETION_SELECT_NEXT: &[&str] = &["down", "ctrl+n"];
pub(crate) const DEFAULT_COMPLETION_ACCEPT: &[&str] = &["tab", "enter"];
pub(crate) const DEFAULT_COMPLETION_DISMISS: &[&str] = &["esc"];

pub(crate) const DEFAULT_APPROVAL_ALLOW_ONCE: &[&str] = &["y"];
pub(crate) const DEFAULT_APPROVAL_DENY: &[&str] = &["n"];
pub(crate) const DEFAULT_APPROVAL_ALLOW_FOR_SESSION: &[&str] = &["a"];
pub(crate) const DEFAULT_APPROVAL_DENY_WITH_NOTE: &[&str] = &["r"];
pub(crate) const DEFAULT_APPROVAL_INSPECT_DETAIL: &[&str] = &["d"];
pub(crate) const DEFAULT_APPROVAL_SELECT_PREV: &[&str] = &["left", "shift+tab", "h"];
pub(crate) const DEFAULT_APPROVAL_SELECT_NEXT: &[&str] = &["right", "tab", "l"];
pub(crate) const DEFAULT_APPROVAL_CONFIRM: &[&str] = &["enter"];

pub(crate) const DEFAULT_QUEUE_RESUME: &[&str] = &["enter"];
pub(crate) const DEFAULT_QUEUE_CLEAR: &[&str] = &["x"];

pub(crate) const DEFAULT_OVERLAY_CLOSE: &[&str] = &["esc"];
pub(crate) const DEFAULT_OVERLAY_SELECT_PREV: &[&str] = &["up", "ctrl+p"];
pub(crate) const DEFAULT_OVERLAY_SELECT_NEXT: &[&str] = &["down", "ctrl+n"];
pub(crate) const DEFAULT_OVERLAY_SCROLL_UP: &[&str] = &["up", "k"];
pub(crate) const DEFAULT_OVERLAY_SCROLL_DOWN: &[&str] = &["down", "j"];
pub(crate) const DEFAULT_OVERLAY_PAGE_UP: &[&str] = &["pageup", "ctrl+u"];
pub(crate) const DEFAULT_OVERLAY_PAGE_DOWN: &[&str] = &["pagedown", "ctrl+d"];
pub(crate) const DEFAULT_OVERLAY_CONFIRM: &[&str] = &["enter"];

pub(crate) const DEFAULT_SIDEBAR_SELECT_PREV: &[&str] = &["up", "k"];
pub(crate) const DEFAULT_SIDEBAR_SELECT_NEXT: &[&str] = &["down", "j"];
pub(crate) const DEFAULT_SIDEBAR_OPEN_SESSION: &[&str] = &["enter", "right"];
pub(crate) const DEFAULT_SIDEBAR_CLOSE: &[&str] = &["left", "esc"];
pub(crate) const DEFAULT_SIDEBAR_FOCUS_COMPOSER: &[&str] = &["tab"];
pub(crate) const DEFAULT_SIDEBAR_TOGGLE_TAB: &[&str] = &["t"];
pub(crate) const DEFAULT_SIDEBAR_DELETE_SELECTED: &[&str] = &["delete"];
pub(crate) const DEFAULT_SIDEBAR_RESTORE_SELECTED: &[&str] = &["r"];
pub(crate) const DEFAULT_SIDEBAR_EMPTY_TRASH: &[&str] = &["shift+delete"];
pub(crate) const DEFAULT_SIDEBAR_NEW_SESSION: &[&str] = &["n"];

pub(crate) const DEFAULT_TIMELINE_SCROLL_UP: &[&str] = &["up", "k"];
pub(crate) const DEFAULT_TIMELINE_SCROLL_DOWN: &[&str] = &["down", "j"];
pub(crate) const DEFAULT_TIMELINE_PAGE_UP: &[&str] = &["pageup", "ctrl+u"];
pub(crate) const DEFAULT_TIMELINE_PAGE_DOWN: &[&str] = &["pagedown", "ctrl+d"];
pub(crate) const DEFAULT_TIMELINE_TOGGLE_OR_INSPECT: &[&str] = &["enter", "space"];
pub(crate) const DEFAULT_TIMELINE_FOCUS_COMPOSER: &[&str] = &["esc", "tab"];
