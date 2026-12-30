//! Strongly typed domain input events emitted by `input` and consumed by `state`.

use vela_protocol::SessionId;

use super::ids::TimelineItemId;

/// Unified semantic event emitted by the `input` subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// Activate a visible timeline link resolved against its session directory.
    OpenPath(super::selection::PathLink),
    /// Pointer selection or clipboard shortcut.
    Selection(super::selection::SelectionEvent),
    /// Terminal lifecycle / viewport event.
    System(SystemEvent),
    /// Global shortcut or lifecycle intent.
    Global(GlobalEvent),
    /// Modal overlay interaction.
    Overlay(OverlayEvent),
    /// Human approval decision.
    Approval(ApprovalEvent),
    /// Inline completion menu navigation/acceptance.
    Completion(CompletionEvent),
    /// Paused-queue confirmation action.
    Queue(QueueEvent),
    /// Session sidebar navigation/selection.
    Sidebar(SidebarEvent),
    /// Main timeline scrolling/card filesystem.
    Timeline(TimelineEvent),
    /// Composer text editing and submission.
    Composer(ComposerEvent),
}

/// Terminal-level system events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    /// Terminal viewport resized.
    Resize {
        /// New terminal width in columns.
        cols: u16,
        /// New terminal height in rows.
        rows: u16,
    },
    /// Terminal gained focus.
    FocusGained,
    /// Terminal lost focus.
    FocusLost,
}

/// Global workspace actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalEvent {
    /// Graceful quit requested (`Ctrl+C` while idle).
    Quit,
    /// Interrupt the currently running task (`Ctrl+C` while busy, or `Esc` during approval).
    InterruptTask,
    /// Fallback cancel/dismiss intent (`Esc` outside higher-priority scopes).
    CancelOrDismiss,
    /// Toggle left session sidebar (`Ctrl+B`).
    ToggleSidebar,
    /// Open centered command palette (`Ctrl+K`).
    OpenCommandPalette,
    /// Cycle local `PolicyMode` (`Shift+Tab` / `Alt+m`).
    CyclePolicyMode,
    /// Force a full terminal clear and redraw (`Ctrl+L`).
    RedrawScreen,
}

/// Centered modal overlay actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayEvent {
    /// Close the active overlay.
    Close,
    /// Scroll overlay contents by signed line delta.
    ScrollLines(i16),
    /// Page up inside the overlay.
    PageUp,
    /// Page down inside the overlay.
    PageDown,
    /// Move selection to the previous item in a picker overlay.
    SelectPrev,
    /// Move selection to the next item in a picker overlay.
    SelectNext,
    /// Confirm the highlighted item.
    Confirm,
    /// Toggle selecting all visible items in a multi-select overlay.
    SelectAll,
    /// Open the thinking-effort settings of the highlighted model.
    OpenModelEffort,
    /// Append a filter character in a picker overlay.
    FilterChar(char),
    /// Delete the last filter character in a picker overlay.
    FilterBackspace,
    /// Pasted text for a search or form field, redacted in debug output.
    Paste(vela_protocol::SecretString),
    /// Move to the next or previous form field.
    Tab {
        /// Whether to move backwards.
        backward: bool,
    },
    /// Move the form cursor or navigate the focused menu left or right.
    Cursor {
        /// Whether to move left.
        left: bool,
    },
    /// Move the form cursor to the start or end.
    Edge {
        /// Whether to move to the start.
        start: bool,
    },
    /// Delete the character at the form cursor.
    Delete,
    /// Clear the focused form field.
    ClearField,
    /// Clicked session confirmation option.
    SessionChoice(SessionId, SessionChoice),
    /// Clicked an option in the empty-trash confirmation.
    EmptyTrashChoice(SessionChoice),
}

/// Page displayed in the session sidebar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SidebarTab {
    /// Sessions in the current workspace.
    #[default]
    Sessions,
    /// Trashed sessions in the current workspace.
    Trash,
}

/// An action on a session or the recycle bin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChoice {
    /// Move a session to the recycle bin.
    Trash,
    /// Restore a deleted session.
    Restore,
    /// Open the permanent-delete confirmation.
    RequestPurge,
    /// Confirm permanent deletion.
    Purge,
    /// Confirm discarding a session with no saved history.
    Discard,
    /// Confirm emptying the displayed recycle bin.
    EmptyTrash,
    /// Dismiss the confirmation.
    Cancel,
}

/// Approval actions when `ApprovalContext::Pending` or `EditingNote` is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalEvent {
    /// Allow tool execution once (`y`).
    AllowOnce,
    /// Deny tool execution (`n`).
    Deny,
    /// Allow for the remainder of the session (`a`).
    AllowForSession,
    /// Inspect full approval diff/details (`d`).
    InspectDetail,
    /// Move focus to the previous approval action (`Left` / `Shift+Tab`).
    SelectPrev,
    /// Move focus to the next approval action (`Right` / `Tab`).
    SelectNext,
    /// Confirm the currently focused approval action (`Enter`).
    ConfirmSelected,
    /// Enter inline deny-with-reason input mode (`r`).
    BeginDenyNote,
    /// Insert one character into the inline deny-reason buffer.
    NoteChar(char),
    /// Delete the character before the cursor in the inline deny-reason buffer.
    NoteBackspace,
    /// Delete the character at the cursor in the inline deny-reason buffer.
    NoteDelete,
    /// Move the cursor left or right inside the inline deny-reason buffer.
    NoteCursor {
        /// `true` moves left, `false` moves right.
        left: bool,
    },
    /// Move the cursor to the start or end of the inline deny-reason buffer.
    NoteEdge {
        /// `true` moves to start, `false` moves to end.
        start: bool,
    },
    /// Submit the deny-with-reason decision (`Enter` in note mode).
    SubmitDenyNote,
    /// Cancel inline deny-reason input and return to action selection (`Esc` in note mode).
    CancelDenyNote,
}

/// Inline completion bar actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionEvent {
    /// Move selection up.
    SelectPrev,
    /// Move selection down.
    SelectNext,
    /// Scroll the completion list by signed line delta (mouse wheel).
    ScrollLines(i16),
    /// Accept the highlighted completion item.
    Accept,
    /// Click-select and accept the completion candidate at absolute index.
    AcceptIndex(usize),
    /// Dismiss the completion bar without clearing composer text.
    Dismiss,
}

/// Paused turn queue confirmation actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueEvent {
    /// Resume executing queued turns (`Enter`).
    ResumePaused,
    /// Clear all paused turns (`x`).
    ClearPaused,
}

/// Session sidebar navigation and selection actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEvent {
    /// Select previous visible session/item.
    SelectPrev,
    /// Select next visible session/item.
    SelectNext,
    /// Open/activate the highlighted session.
    OpenSelected,
    /// Close the sidebar.
    Close,
    /// Return keyboard focus to the composer.
    FocusComposer,
    /// Scroll sidebar by signed line delta.
    ScrollLines(i16),
    /// Select and open a specific session by ID (from mouse click).
    SelectById(SessionId),
    /// Select a row in the recycle bin without opening it.
    SelectTrashedById(SessionId),
    /// Toggle between sessions and the recycle bin.
    ToggleTab,
    /// Open a specific sidebar tab.
    SelectTab(SidebarTab),
    /// Open the confirmation for emptying the recycle bin.
    RequestEmptyTrash,
    /// Move the selected session to trash, or open the purge confirmation in trash.
    DeleteSelected,
    /// Restore the selected session from trash.
    RestoreSelected,
    /// Start a new session, equivalent to `/new` without a title.
    NewSession,
}

/// Main timeline navigation and card actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineEvent {
    /// Scroll timeline by signed line delta.
    ScrollLines(i16),
    /// Scroll up one page.
    PageUp,
    /// Scroll down one page.
    PageDown,
    /// Toggle or files the currently focused card.
    ToggleOrInspectSelected,
    /// Return keyboard focus to the composer.
    FocusComposer,
    /// Toggle collapse/expand on a specific card (single click).
    ToggleCard(TimelineItemId),
    /// Toggle an inline card while anchoring its position in the viewport.
    ToggleCardAt(TimelineItemId, u16),
}

/// One clipboard item, resolved before the draft is modified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardItem {
    /// Path to reference through the normal file tools.
    File(String),
    /// Image bytes captured at paste time.
    Image(vela_protocol::ImageInput),
}

/// Composer text editing and submission actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerEvent {
    /// Insert a single printable character at the cursor.
    InsertChar(char),
    /// Insert a newline character at the cursor.
    InsertNewline,
    /// Read local clipboard contents for the focused composer.
    PasteClipboard,
    /// Insert resolved attachments together at the cursor.
    Attach(Vec<ClipboardItem>),
    /// Insert sanitized bracketed-paste text.
    Paste(String),
    /// Delete character before cursor.
    Backspace,
    /// Delete character at cursor.
    Delete,
    /// Delete word before cursor.
    DeleteWordBack,
    /// Discard the entire draft without adding it to input history.
    Clear,
    /// Move cursor left by one grapheme/char.
    MoveLeft,
    /// Move cursor right by one grapheme/char.
    MoveRight,
    /// Move cursor up one line (or recall history).
    MoveUp,
    /// Move cursor down one line (or advance history).
    MoveDown,
    /// Move cursor left by one word.
    MoveWordLeft,
    /// Move cursor right by one word.
    MoveWordRight,
    /// Move cursor to start of line.
    MoveLineStart,
    /// Move cursor to end of line.
    MoveLineEnd,
    /// Scroll the draft by wrapped rows without moving the editing cursor.
    ScrollLines(i16),
    /// Focus the draft and put the insertion point at a rendered grapheme boundary.
    PlaceCursor {
        /// UTF-8 offset in the editable draft.
        byte: usize,
        /// First visible wrapped row when the user clicked a scrollable draft.
        first_row: Option<usize>,
    },
    /// Request Tab completion for an inline shell command (or toggle shell stdin mode).
    CompleteShell,
    /// Send EOF (`Ctrl+D`) to a running inline shell's PTY stdin.
    SendShellEof,
    /// Submit composer contents.
    Submit,
    /// Focus the composer (e.g., via mouse click).
    FocusComposer,
}
